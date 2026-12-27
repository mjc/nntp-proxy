//! Stream abstraction for supporting multiple connection types
//!
//! This module provides abstractions for handling different stream types (TCP, TLS, etc.)
//! in a unified way. This is preparation for adding SSL/TLS support to backend connections.

use crate::compression::DecompressStream;
use crate::constants::buffer::MAX_PENDING_BACKEND_BYTES;
use crate::tls::{RecordTrackedTcp, TlsStream};
use std::collections::VecDeque;
use std::io::{self, IoSlice};
use std::ops::Range;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

/// Floor for per-read TLS cap under high connection concurrency so concurrent
/// workers stay resident in L2/L3 cache instead of thrashing.
const TLS_MIN_READ_BYTES: usize = 64 * 1024;
/// Ceiling for per-read TLS cap when a single TLS connection owns the cache.
const TLS_MAX_READ_BYTES: usize = 1024 * 1024;
/// Total per-process TLS read working-set budget split across active leases.
const TLS_READ_CACHE_BUDGET_BYTES: usize = 1024 * 1024;

/// Number of currently checked-out uncompressed TLS backend leases.
///
/// Updated only on lease checkout/drop so `poll_read` performs a read-only
/// relaxed load without cache-line ping-pong during steady-state streaming.
static ACTIVE_TLS_LEASES: AtomicUsize = AtomicUsize::new(0);

/// RAII lease token tracking an active uncompressed TLS backend checkout.
#[derive(Debug)]
pub(crate) struct ActiveTlsLease {
    _private: (),
}

impl ActiveTlsLease {
    /// Acquire a lease token if `stream` is an uncompressed TLS stream.
    #[inline]
    pub(crate) fn acquire_if_tls(stream: &ConnectionStream) -> Option<Self> {
        if matches!(stream.transport, ConnectionTransport::Tls(_)) {
            ACTIVE_TLS_LEASES.fetch_add(1, Ordering::Relaxed);
            Some(Self { _private: () })
        } else {
            None
        }
    }
}

impl Drop for ActiveTlsLease {
    #[inline]
    fn drop(&mut self) {
        ACTIVE_TLS_LEASES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Choose the per-`poll_read` TLS byte cap for `active` concurrent TLS leases.
///
/// Splits [`TLS_READ_CACHE_BUDGET_BYTES`] evenly across active leases, rounded
/// down to a [`TLS_MIN_READ_BYTES`] multiple and clamped to
/// `[TLS_MIN_READ_BYTES, TLS_MAX_READ_BYTES]`:
/// - `1` lease → `1024 KiB` (minimizes syscalls for single-stream TLS)
/// - `2` leases → `512 KiB`
/// - `4` leases → `256 KiB`
/// - `6..=8` leases → `128 KiB`
/// - `>= 9` leases → `64 KiB` (prevents L2/L3 thrashing at 16–32+ connections)
#[inline]
pub(crate) const fn tls_read_cap_for_active_leases(active: usize) -> usize {
    let active = if active == 0 { 1 } else { active };
    let per_lease = TLS_READ_CACHE_BUDGET_BYTES / active;
    let aligned = (per_lease / TLS_MIN_READ_BYTES) * TLS_MIN_READ_BYTES;
    if aligned < TLS_MIN_READ_BYTES {
        TLS_MIN_READ_BYTES
    } else if aligned > TLS_MAX_READ_BYTES {
        TLS_MAX_READ_BYTES
    } else {
        aligned
    }
}

#[inline]
fn current_tls_read_cap() -> usize {
    tls_read_cap_for_active_leases(ACTIVE_TLS_LEASES.load(Ordering::Relaxed))
}

#[inline]
fn tls_has_buffered_input(tls: &mut TlsStream<RecordTrackedTcp>) -> bool {
    let (io, conn) = tls.get_mut();
    io.has_incomplete_record()
        || conn.process_new_packets().map_or(true, |state| {
            state.plaintext_bytes_to_read() > 0 || state.peer_has_closed()
        })
}

fn poll_read_capped<S: AsyncRead>(
    stream: Pin<&mut S>,
    cx: &mut Context<'_>,
    buf: &mut ReadBuf<'_>,
    max_bytes: usize,
) -> Poll<io::Result<()>> {
    if buf.remaining() <= max_bytes {
        return stream.poll_read(cx, buf);
    }

    let mut limited = buf.take(max_bytes);
    let orig_addr = limited.initialized().as_ptr().addr();
    let max_len = limited.capacity();
    let poll = stream.poll_read(cx, &mut limited);
    let filled = limited.filled().len();
    let init = limited.initialized().len();
    assert!(
        limited.initialized().as_ptr().addr() == orig_addr && init <= max_len && filled <= init,
        "AsyncRead::poll_read replaced or overflowed the capped ReadBuf backing slice"
    );
    // SAFETY: `ReadBuf::take` wraps `buf.unfilled_mut()[..max]`, starting at
    // `buf.filled().len()`. `ReadBuf::assume_init(n)` is relative to `self.filled`
    // (taking `max(self.initialized, self.filled + n)`), and the assert above
    // guarantees `limited` still points to `orig_addr` with `filled <= init <= max_len`.
    unsafe {
        buf.assume_init(init);
    }
    buf.advance(filled);
    poll
}

#[derive(Clone, Copy)]
enum PendingByteOrder {
    Front,
    Back,
}

#[derive(Debug)]
enum PendingBackendInput {
    Copied {
        bytes: Box<[u8]>,
        pos: usize,
    },
    Pooled {
        buffer: crate::pool::PooledBuffer,
        start: u32,
        end: u32,
        pos: u32,
    },
}

impl PendingBackendInput {
    fn copied(bytes: &[u8]) -> Self {
        crate::pool::buffer::record_pending_backend_byte_heap_fallback();
        Self::Copied {
            bytes: Box::from(bytes),
            pos: 0,
        }
    }

    const fn pooled(buffer: crate::pool::PooledBuffer, start: u32, end: u32) -> Self {
        Self::Pooled {
            buffer,
            start,
            end,
            pos: 0,
        }
    }

    fn remaining(&self) -> usize {
        match self {
            Self::Copied { bytes, pos } => bytes.len().saturating_sub(*pos),
            Self::Pooled {
                start, end, pos, ..
            } => (*end - *start).saturating_sub(*pos) as usize,
        }
    }

    fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    fn read_into(&mut self, buf: &mut ReadBuf<'_>) -> usize {
        match self {
            Self::Copied { bytes, pos } => {
                let available = &bytes[*pos..];
                let n = available.len().min(buf.remaining());
                buf.put_slice(&available[..n]);
                *pos += n;
                n
            }
            Self::Pooled {
                buffer,
                start,
                end,
                pos,
            } => {
                let read_start = *start as usize + *pos as usize;
                let available = &buffer.as_ref()[read_start..*end as usize];
                let n = available.len().min(buf.remaining());
                buf.put_slice(&available[..n]);
                *pos += n as u32;
                n
            }
        }
    }
}

#[derive(Debug, Default)]
struct PendingInputQueue {
    front: Option<PendingBackendInput>,
    // Keep the rare multi-segment overflow queue behind a single pointer so ConnectionStream stays compact.
    #[allow(clippy::box_collection)]
    overflow: Option<Box<VecDeque<PendingBackendInput>>>,
}

impl PendingInputQueue {
    const fn new() -> Self {
        Self {
            front: None,
            overflow: None,
        }
    }

    fn overflow_mut(&mut self) -> &mut VecDeque<PendingBackendInput> {
        let overflow = self.overflow.get_or_insert_with(|| {
            crate::pool::buffer::record_pending_backend_byte_heap_fallback();
            Box::new(VecDeque::with_capacity(4))
        });
        if overflow.len() == overflow.capacity() {
            crate::pool::buffer::record_pending_backend_byte_heap_fallback();
        }
        overflow
    }

    fn push_front(&mut self, segment: PendingBackendInput) {
        if let Some(displaced) = self.front.replace(segment) {
            self.overflow_mut().push_front(displaced);
        }
    }

    fn push_back(&mut self, segment: PendingBackendInput) {
        if self.front.is_none() {
            self.front = Some(segment);
        } else {
            self.overflow_mut().push_back(segment);
        }
    }

    const fn front(&self) -> Option<&PendingBackendInput> {
        self.front.as_ref()
    }

    const fn front_mut(&mut self) -> Option<&mut PendingBackendInput> {
        self.front.as_mut()
    }

    fn pop_front(&mut self) -> Option<PendingBackendInput> {
        let popped = self.front.take()?;
        self.front = self.overflow.as_mut().and_then(|queue| queue.pop_front());
        Some(popped)
    }

    fn has_non_empty(&self) -> bool {
        self.front
            .as_ref()
            .is_some_and(|segment| !segment.is_empty())
            || self
                .overflow
                .as_ref()
                .is_some_and(|queue| queue.iter().any(|segment| !segment.is_empty()))
    }

    fn total_remaining(&self) -> usize {
        self.front
            .as_ref()
            .map_or(0, PendingBackendInput::remaining)
            + self.overflow.as_ref().map_or(0, |queue| {
                queue.iter().map(PendingBackendInput::remaining).sum()
            })
    }

    fn clear(&mut self) {
        self.front = None;
        if let Some(overflow) = &mut self.overflow {
            overflow.clear();
        }
    }
}

/// Trait for async streams that can be used for NNTP connections
///
/// This trait is automatically implemented for any type that implements
/// `AsyncRead` + `AsyncWrite` + Unpin + Send, making it easy to support
/// different connection types (TCP, TLS, etc.).
pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}

// Blanket implementation for all types that meet the requirements
impl<T> AsyncStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

#[derive(Debug)]
enum ConnectionTransport {
    /// Plain TCP connection
    Plain(TcpStream),
    /// TLS-encrypted connection
    Tls(Box<TlsStream<RecordTrackedTcp>>),
    /// Compressed plain TCP connection (RFC 8054 / XFEATURE COMPRESS GZIP)
    CompressedPlain(Box<DecompressStream<TcpStream>>),
    /// Compressed TLS connection (RFC 8054 / XFEATURE COMPRESS GZIP)
    CompressedTls(Box<DecompressStream<TlsStream<RecordTrackedTcp>>>),
    #[cfg(test)]
    Test(TestStream),
}

#[cfg(test)]
struct TestStream(Box<dyn AsyncStream>);

#[cfg(test)]
impl std::fmt::Debug for TestStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TestStream(..)")
    }
}

/// Unified stream type that can represent different connection types.
///
/// The stream also owns pending backend input that was already consumed from
/// the socket but belongs to the next NNTP response.
#[derive(Debug)]
pub struct ConnectionStream {
    transport: ConnectionTransport,
    pending_input: PendingInputQueue,
}

fn ensure_pending_bytes_capacity(current: usize, additional: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        current + additional <= MAX_PENDING_BACKEND_BYTES,
        "Pending bytes exceeds {} bytes ({} bytes): probable protocol desync",
        MAX_PENDING_BACKEND_BYTES,
        current + additional
    );
    Ok(())
}

impl ConnectionStream {
    /// Create a new plain TCP connection stream
    pub fn plain(stream: TcpStream) -> Self {
        Self::new(ConnectionTransport::Plain(stream))
    }

    /// Create a new TLS-encrypted connection stream
    pub fn tls(stream: TlsStream<RecordTrackedTcp>) -> Self {
        Self::new(ConnectionTransport::Tls(Box::new(stream)))
    }

    /// Create a compressed plain TCP connection stream
    pub fn compressed_plain(stream: TcpStream) -> Self {
        Self::new(ConnectionTransport::CompressedPlain(Box::new(
            DecompressStream::new(stream),
        )))
    }

    /// Create a compressed TLS connection stream
    pub fn compressed_tls(stream: TlsStream<RecordTrackedTcp>) -> Self {
        Self::new(ConnectionTransport::CompressedTls(Box::new(
            DecompressStream::new(stream),
        )))
    }

    #[cfg(test)]
    pub(crate) fn for_test(stream: impl AsyncStream + 'static) -> Self {
        Self::new(ConnectionTransport::Test(TestStream(Box::new(stream))))
    }

    fn new(transport: ConnectionTransport) -> Self {
        Self {
            transport,
            pending_input: PendingInputQueue::new(),
        }
    }

    /// Wrap the current transport in a decompressor, preserving any pending bytes.
    ///
    /// Returns an error if compression is requested for a stream that is already compressed.
    /// This keeps the state transition explicit instead of panicking on an invalid call.
    pub(crate) fn into_compressed(self, level: u32) -> io::Result<Self> {
        let transport = match self.transport {
            ConnectionTransport::Plain(tcp) => ConnectionTransport::CompressedPlain(Box::new(
                DecompressStream::with_level(tcp, level),
            )),
            ConnectionTransport::Tls(tls) => ConnectionTransport::CompressedTls(Box::new(
                DecompressStream::with_level(*tls, level),
            )),
            ConnectionTransport::CompressedPlain(_) | ConnectionTransport::CompressedTls(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cannot enable compression on an already-compressed connection",
                ));
            }
            #[cfg(test)]
            ConnectionTransport::Test(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "cannot enable compression on a test connection",
                ));
            }
        };

        Ok(Self {
            transport,
            pending_input: self.pending_input,
        })
    }

    /// Returns the connection type as a string for logging/debugging
    #[must_use]
    pub const fn connection_type(&self) -> &'static str {
        match &self.transport {
            ConnectionTransport::Plain(_) => "TCP",
            ConnectionTransport::Tls(_) => "TLS",
            ConnectionTransport::CompressedPlain(_) => "TCP+COMPRESS",
            ConnectionTransport::CompressedTls(_) => "TLS+COMPRESS",
            #[cfg(test)]
            ConnectionTransport::Test(_) => "TEST",
        }
    }

    /// Returns true if this connection uses encryption (TLS/SSL)
    #[inline]
    #[must_use]
    pub const fn is_encrypted(&self) -> bool {
        matches!(
            &self.transport,
            ConnectionTransport::Tls(_) | ConnectionTransport::CompressedTls(_)
        )
    }

    /// Returns true if this connection is unencrypted (plain TCP)
    #[inline]
    #[must_use]
    pub const fn is_unencrypted(&self) -> bool {
        match &self.transport {
            ConnectionTransport::Plain(_) | ConnectionTransport::CompressedPlain(_) => true,
            #[cfg(test)]
            ConnectionTransport::Test(_) => true,
            _ => false,
        }
    }

    /// Returns true if this connection uses wire compression
    #[inline]
    #[must_use]
    pub const fn is_compressed(&self) -> bool {
        matches!(
            &self.transport,
            ConnectionTransport::CompressedPlain(_) | ConnectionTransport::CompressedTls(_)
        )
    }

    /// Get a reference to the underlying TCP stream (if plain, uncompressed TCP)
    ///
    /// Returns None for TLS or compressed streams.
    /// Useful for socket optimization that requires direct TCP access.
    #[must_use]
    pub const fn as_tcp_stream(&self) -> Option<&TcpStream> {
        match &self.transport {
            ConnectionTransport::Plain(tcp) => Some(tcp),
            _ => None,
        }
    }

    /// Get a mutable reference to the underlying TCP stream (if plain, uncompressed TCP)
    pub const fn as_tcp_stream_mut(&mut self) -> Option<&mut TcpStream> {
        match &mut self.transport {
            ConnectionTransport::Plain(tcp) => Some(tcp),
            _ => None,
        }
    }

    /// Get a reference to the TLS stream (if uncompressed TLS connection)
    #[must_use]
    pub fn as_tls_stream(&self) -> Option<&TlsStream<RecordTrackedTcp>> {
        match &self.transport {
            ConnectionTransport::Tls(tls) => Some(tls.as_ref()),
            _ => None,
        }
    }

    /// Get a mutable reference to the TLS stream (if uncompressed TLS connection)
    pub fn as_tls_stream_mut(&mut self) -> Option<&mut TlsStream<RecordTrackedTcp>> {
        match &mut self.transport {
            ConnectionTransport::Tls(tls) => Some(tls.as_mut()),
            _ => None,
        }
    }

    /// Returns true if the transport holds unread buffered bytes or has reached TLS EOF.
    #[must_use]
    pub fn has_tls_buffered_plaintext(&mut self) -> bool {
        self.has_buffered_transport_bytes()
    }

    /// Returns true if the underlying transport holds unread buffered bytes
    /// (including pending decoded bytes or a consumed TLS `close_notify`).
    #[inline]
    #[must_use]
    pub fn has_buffered_transport_bytes(&mut self) -> bool {
        match &mut self.transport {
            ConnectionTransport::Tls(tls) => tls_has_buffered_input(tls),
            ConnectionTransport::CompressedPlain(cs) => cs.has_pending_output(),
            ConnectionTransport::CompressedTls(cs) => {
                cs.has_pending_output() || tls_has_buffered_input(cs.get_mut())
            }
            ConnectionTransport::Plain(_) => false,
            #[cfg(test)]
            ConnectionTransport::Test(_) => false,
        }
    }

    /// Get the underlying TCP stream reference regardless of connection type
    ///
    /// For plain TCP, returns the stream directly.
    /// For TLS, returns the underlying TCP stream within the TLS wrapper.
    /// For compressed streams, returns the TCP stream from within the wrapper.
    #[must_use]
    pub fn underlying_tcp_stream(&self) -> &TcpStream {
        match &self.transport {
            ConnectionTransport::Plain(tcp) => tcp,
            ConnectionTransport::Tls(tls) => tls.get_ref().0.get_ref(),
            ConnectionTransport::CompressedPlain(cs) => cs.get_ref(),
            ConnectionTransport::CompressedTls(cs) => cs.get_ref().get_ref().0.get_ref(),
            #[cfg(test)]
            ConnectionTransport::Test(_) => panic!("test transport has no underlying TCP stream"),
        }
    }

    /// Queue bytes that were already read from the backend for the next response read.
    pub fn queue_pending_bytes(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.queue_pending_bytes_ordered(bytes, PendingByteOrder::Back)
    }

    /// Queue bytes ahead of any bytes already retained by this connection.
    pub fn queue_pending_bytes_first(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        self.queue_pending_bytes_ordered(bytes, PendingByteOrder::Front)
    }

    fn queue_pending_bytes_ordered(
        &mut self,
        bytes: &[u8],
        order: PendingByteOrder,
    ) -> anyhow::Result<()> {
        let Some(bytes) = (!bytes.is_empty()).then_some(bytes) else {
            return Ok(());
        };

        ensure_pending_bytes_capacity(self.pending_bytes_len(), bytes.len())?;

        let segment = PendingBackendInput::copied(bytes);
        match order {
            PendingByteOrder::Back => self.pending_input.push_back(segment),
            PendingByteOrder::Front => self.pending_input.push_front(segment),
        }
        Ok(())
    }

    /// Queue bytes already read into a pooled backend buffer ahead of any
    /// retained bytes. The byte range is opaque to this type; response framing
    /// decisions remain owned by the caller that installs the segment.
    pub(crate) fn queue_pooled_pending_bytes_first(
        &mut self,
        buffer: crate::pool::PooledBuffer,
        range: Range<usize>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            range.start <= range.end,
            "pending pooled range start exceeds end"
        );
        let len = range.len();
        if len == 0 {
            return Ok(());
        }
        anyhow::ensure!(
            range.end <= buffer.initialized(),
            "pending pooled range exceeds initialized buffer"
        );
        let start = u32::try_from(range.start)
            .map_err(|_| anyhow::anyhow!("pending pooled range start exceeds u32::MAX"))?;
        let end = u32::try_from(range.end)
            .map_err(|_| anyhow::anyhow!("pending pooled range end exceeds u32::MAX"))?;
        // A pipelined read may contain an arbitrarily large prefix of the next
        // response. Unlike copied pending bytes, this retains one already
        // pool-bounded allocation and does not grow memory with the range size.
        self.pending_input
            .push_front(PendingBackendInput::pooled(buffer, start, end));
        Ok(())
    }

    /// Move the leading pooled pending segment out for framer-owned reuse.
    pub(crate) fn take_leading_pooled_pending_input(
        &mut self,
    ) -> Option<(crate::pool::PooledBuffer, Range<usize>)> {
        if !matches!(
            self.pending_input.front(),
            Some(PendingBackendInput::Pooled { .. })
        ) {
            return None;
        }
        let PendingBackendInput::Pooled {
            buffer,
            start,
            end,
            pos,
        } = self
            .pending_input
            .pop_front()
            .expect("leading pending input was checked as pooled")
        else {
            unreachable!("leading pending input was checked as pooled")
        };
        debug_assert!(pos <= end - start);
        Some((buffer, (start as usize + pos as usize)..(end as usize)))
    }

    #[must_use]
    pub fn has_pending_bytes(&self) -> bool {
        self.pending_input.has_non_empty()
    }

    #[must_use]
    pub fn pending_bytes_len(&self) -> usize {
        self.pending_input.total_remaining()
    }

    pub fn clear_pending_bytes(&mut self) {
        self.pending_input.clear();
    }
}

impl AsyncRead for ConnectionStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if let Some(front) = self.pending_input.front_mut()
            && buf.remaining() > 0
        {
            front.read_into(buf);
            if front.is_empty() {
                self.pending_input.pop_front();
            }
            return Poll::Ready(Ok(()));
        }

        match &mut self.transport {
            ConnectionTransport::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            ConnectionTransport::Tls(stream) => {
                poll_read_capped(Pin::new(stream.as_mut()), cx, buf, current_tls_read_cap())
            }
            ConnectionTransport::CompressedPlain(stream) => {
                Pin::new(stream.as_mut()).poll_read(cx, buf)
            }
            ConnectionTransport::CompressedTls(stream) => {
                Pin::new(stream.as_mut()).poll_read(cx, buf)
            }
            #[cfg(test)]
            ConnectionTransport::Test(stream) => Pin::new(&mut *stream.0).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ConnectionStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.transport {
            ConnectionTransport::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            ConnectionTransport::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
            ConnectionTransport::CompressedPlain(stream) => {
                Pin::new(stream.as_mut()).poll_write(cx, buf)
            }
            ConnectionTransport::CompressedTls(stream) => {
                Pin::new(stream.as_mut()).poll_write(cx, buf)
            }
            #[cfg(test)]
            ConnectionTransport::Test(stream) => Pin::new(&mut *stream.0).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match &mut self.transport {
            ConnectionTransport::Plain(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            ConnectionTransport::Tls(stream) => {
                Pin::new(stream.as_mut()).poll_write_vectored(cx, bufs)
            }
            ConnectionTransport::CompressedPlain(stream) => {
                Pin::new(stream.as_mut()).poll_write_vectored(cx, bufs)
            }
            ConnectionTransport::CompressedTls(stream) => {
                Pin::new(stream.as_mut()).poll_write_vectored(cx, bufs)
            }
            #[cfg(test)]
            ConnectionTransport::Test(stream) => {
                Pin::new(&mut *stream.0).poll_write_vectored(cx, bufs)
            }
        }
    }

    fn is_write_vectored(&self) -> bool {
        match &self.transport {
            ConnectionTransport::Plain(stream) => stream.is_write_vectored(),
            ConnectionTransport::Tls(stream) => stream.is_write_vectored(),
            ConnectionTransport::CompressedPlain(stream) => stream.is_write_vectored(),
            ConnectionTransport::CompressedTls(stream) => stream.is_write_vectored(),
            #[cfg(test)]
            ConnectionTransport::Test(stream) => stream.0.is_write_vectored(),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.transport {
            ConnectionTransport::Plain(stream) => Pin::new(stream).poll_flush(cx),
            ConnectionTransport::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
            ConnectionTransport::CompressedPlain(stream) => {
                Pin::new(stream.as_mut()).poll_flush(cx)
            }
            ConnectionTransport::CompressedTls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
            #[cfg(test)]
            ConnectionTransport::Test(stream) => Pin::new(&mut *stream.0).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.transport {
            ConnectionTransport::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            ConnectionTransport::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
            ConnectionTransport::CompressedPlain(stream) => {
                Pin::new(stream.as_mut()).poll_shutdown(cx)
            }
            ConnectionTransport::CompressedTls(stream) => {
                Pin::new(stream.as_mut()).poll_shutdown(cx)
            }
            #[cfg(test)]
            ConnectionTransport::Test(stream) => Pin::new(&mut *stream.0).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::VecDeque;
    use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

    #[derive(Clone, Debug)]
    enum PendingQueueOp {
        CopyFront(Vec<u8>),
        CopyBack(Vec<u8>),
        PoolFront {
            prefix: Vec<u8>,
            bytes: Vec<u8>,
            suffix: Vec<u8>,
        },
        Read(usize),
        TakePooled,
        Clear,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum PendingSegmentKind {
        Copied,
        Pooled { range_start: usize },
    }

    #[derive(Debug)]
    struct PendingSegmentModel {
        bytes: Vec<u8>,
        pos: usize,
        kind: PendingSegmentKind,
    }

    impl PendingSegmentModel {
        fn remaining(&self) -> &[u8] {
            &self.bytes[self.pos..]
        }
    }

    fn pending_queue_operations() -> impl Strategy<Value = Vec<PendingQueueOp>> {
        let copied = prop::collection::vec(any::<u8>(), 0..20);
        let pooled = (
            prop::collection::vec(any::<u8>(), 1..5),
            prop::collection::vec(any::<u8>(), 0..20),
            prop::collection::vec(any::<u8>(), 0..5),
        );
        prop::collection::vec(
            prop_oneof![
                3 => copied.clone().prop_map(PendingQueueOp::CopyFront),
                3 => copied.prop_map(PendingQueueOp::CopyBack),
                3 => pooled.prop_map(|(prefix, bytes, suffix)| PendingQueueOp::PoolFront {
                    prefix,
                    bytes,
                    suffix,
                }),
                4 => (0usize..9).prop_map(PendingQueueOp::Read),
                2 => Just(PendingQueueOp::TakePooled),
                1 => Just(PendingQueueOp::Clear),
            ],
            0..80,
        )
    }

    fn model_queue_bytes(queue: &VecDeque<PendingSegmentModel>) -> usize {
        queue.iter().map(|segment| segment.remaining().len()).sum()
    }

    async fn exercise_pending_queue_model(operations: Vec<PendingQueueOp>) {
        let (server, _client) = tokio::io::duplex(1);
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(1024).unwrap(), 2);
        let mut conn = ConnectionStream::for_test(server);
        let mut model = VecDeque::<PendingSegmentModel>::new();
        let mut observed = Vec::new();

        // Keep more than the inline segment count queued together. The order
        // also places a copied segment ahead of a pooled one for the take check.
        let mut scripted = vec![
            PendingQueueOp::CopyBack(vec![0, 255]),
            PendingQueueOp::PoolFront {
                prefix: vec![0xaa, 0xbb],
                bytes: vec![1, 2, 3, 4],
                suffix: vec![0xcc],
            },
            PendingQueueOp::CopyBack(vec![8, 9]),
            PendingQueueOp::CopyFront(vec![10, 11, 12]),
            PendingQueueOp::PoolFront {
                prefix: vec![0x80],
                bytes: vec![13, 14, 15],
                suffix: vec![],
            },
            PendingQueueOp::Read(2),
            PendingQueueOp::TakePooled,
            PendingQueueOp::TakePooled,
            PendingQueueOp::Read(0),
            PendingQueueOp::Clear,
        ];
        scripted.extend(operations);

        for operation in scripted {
            match operation {
                PendingQueueOp::Clear => {
                    conn.clear_pending_bytes();
                    model.clear();
                }
                PendingQueueOp::CopyFront(bytes) => {
                    conn.queue_pending_bytes_first(&bytes).unwrap();
                    if !bytes.is_empty() {
                        model.push_front(PendingSegmentModel {
                            bytes,
                            pos: 0,
                            kind: PendingSegmentKind::Copied,
                        });
                    }
                }
                PendingQueueOp::CopyBack(bytes) => {
                    conn.queue_pending_bytes(&bytes).unwrap();
                    if !bytes.is_empty() {
                        model.push_back(PendingSegmentModel {
                            bytes,
                            pos: 0,
                            kind: PendingSegmentKind::Copied,
                        });
                    }
                }
                PendingQueueOp::PoolFront {
                    prefix,
                    bytes,
                    suffix,
                } => {
                    let mut backing = pool.acquire();
                    backing.extend_from_slice(&prefix);
                    let start = backing.initialized();
                    backing.extend_from_slice(&bytes);
                    let end = backing.initialized();
                    backing.extend_from_slice(&suffix);
                    conn.queue_pooled_pending_bytes_first(backing, start..end)
                        .unwrap();
                    if !bytes.is_empty() {
                        model.push_front(PendingSegmentModel {
                            bytes,
                            pos: 0,
                            kind: PendingSegmentKind::Pooled { range_start: start },
                        });
                    }
                }
                PendingQueueOp::Read(size) => {
                    if size == 0 {
                        let count = conn.read(&mut []).await.unwrap();
                        assert_eq!(count, 0);
                    } else if let Some(front) = model.front_mut() {
                        let mut actual = vec![0; size];
                        let count = conn.read(&mut actual).await.unwrap();
                        let expected_len = size.min(front.remaining().len());
                        assert_eq!(count, expected_len);
                        assert_eq!(&actual[..count], &front.remaining()[..count]);
                        observed.extend_from_slice(&actual[..count]);
                        front.pos += count;
                        if front.remaining().is_empty() {
                            model.pop_front();
                        }
                    }
                }
                PendingQueueOp::TakePooled => {
                    let pooled_front = matches!(
                        model.front().map(|segment| segment.kind),
                        Some(PendingSegmentKind::Pooled { .. })
                    );
                    let taken = conn.take_leading_pooled_pending_input();
                    assert_eq!(taken.is_some(), pooled_front);
                    if let Some((buffer, range)) = taken {
                        let segment = model.pop_front().expect("modeled pooled front");
                        let PendingSegmentKind::Pooled { range_start } = segment.kind else {
                            unreachable!("pooled front was checked above")
                        };
                        let expected_range =
                            range_start + segment.pos..range_start + segment.bytes.len();
                        assert_eq!(range, expected_range);
                        assert_eq!(&buffer[range.clone()], segment.remaining());
                        observed.extend_from_slice(&buffer[range]);
                    }
                }
            }

            assert_eq!(conn.pending_bytes_len(), model_queue_bytes(&model));
            assert_eq!(conn.has_pending_bytes(), !model.is_empty());
        }

        while let Some(front) = model.front() {
            if matches!(front.kind, PendingSegmentKind::Pooled { .. }) {
                let (buffer, range) = conn
                    .take_leading_pooled_pending_input()
                    .expect("modeled pooled segment should be takeable at front");
                let segment = model.pop_front().unwrap();
                assert_eq!(&buffer[range.clone()], segment.remaining());
                observed.extend_from_slice(&buffer[range]);
            } else {
                let mut actual = [0; 64];
                let count = conn.read(&mut actual).await.unwrap();
                let segment = model.front_mut().unwrap();
                let expected_len = actual.len().min(segment.remaining().len());
                assert_eq!(count, expected_len);
                assert_eq!(&actual[..count], &segment.remaining()[..count]);
                observed.extend_from_slice(&actual[..count]);
                segment.pos += count;
                if segment.remaining().is_empty() {
                    model.pop_front();
                }
            }
            assert_eq!(conn.pending_bytes_len(), model_queue_bytes(&model));
            assert_eq!(conn.has_pending_bytes(), !model.is_empty());
        }

        assert!(!conn.has_pending_bytes());
        assert_eq!(conn.pending_bytes_len(), 0);
        assert!(!observed.is_empty());
    }

    proptest! {
        #[test]
        fn pending_input_queue_matches_opaque_segment_model(
            operations in pending_queue_operations(),
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(exercise_pending_queue_model(operations));
        }
    }

    #[tokio::test]
    async fn test_connection_stream_plain_tcp() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });

        let (server_stream, _) = listener.accept().await.unwrap();
        let client_stream = client_handle.await.unwrap();

        let mut server_conn = ConnectionStream::plain(server_stream);
        let mut client_conn = ConnectionStream::plain(client_stream);

        client_conn.write_all(b"Hello").await.unwrap();

        let mut buf = [0u8; 5];
        server_conn.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"Hello");

        assert!(client_conn.is_unencrypted());
        assert!(!client_conn.is_encrypted());
        assert_eq!(client_conn.connection_type(), "TCP");
        assert!(client_conn.as_tcp_stream().is_some());
    }

    #[test]
    fn test_async_stream_trait() {
        fn assert_async_stream<T: AsyncStream>() {}
        assert_async_stream::<TcpStream>();
        assert_async_stream::<ConnectionStream>();
    }

    #[tokio::test]
    async fn test_plain_connection_stream_preserves_vectored_write_support() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (_server_stream, _) = listener.accept().await.unwrap();
        let client_stream = client_handle.await.unwrap();

        let conn = ConnectionStream::plain(client_stream);

        assert!(AsyncWrite::is_write_vectored(&conn));
    }

    #[tokio::test]
    async fn test_connection_stream_tcp_access() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client_stream = client_handle.await.unwrap();

        let mut conn_stream = ConnectionStream::plain(server_stream);

        assert!(conn_stream.is_unencrypted());
        assert!(conn_stream.as_tcp_stream().is_some());
        assert!(conn_stream.as_tls_stream().is_none());

        let _underlying = conn_stream.underlying_tcp_stream();

        let tcp_mut = conn_stream.as_tcp_stream_mut().unwrap();
        tcp_mut.set_nodelay(true).unwrap();
    }

    #[tokio::test]
    async fn test_plain_connection_type_checks() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let conn = ConnectionStream::plain(server_stream);

        assert_eq!(conn.connection_type(), "TCP");
        assert!(conn.is_unencrypted());
        assert!(!conn.is_encrypted());
        assert!(!conn.is_compressed());
    }

    #[tokio::test]
    async fn test_tcp_access_methods_work() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let conn = ConnectionStream::plain(server_stream);

        assert!(conn.as_tcp_stream().is_some());
        assert!(conn.as_tls_stream().is_none());
    }

    #[tokio::test]
    async fn test_mutable_tcp_access_methods_work() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let mut conn = ConnectionStream::plain(server_stream);

        assert!(conn.as_tcp_stream_mut().is_some());
        assert!(conn.as_tls_stream_mut().is_none());
        assert!(conn.as_tcp_stream().is_some());

        let _underlying = conn.underlying_tcp_stream();
    }

    #[tokio::test]
    async fn test_constructor_creates_plain_variant() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let plain_conn = ConnectionStream::plain(server_stream);

        assert_eq!(plain_conn.connection_type(), "TCP");
        assert!(plain_conn.is_unencrypted());
    }

    #[tokio::test]
    async fn test_pending_bytes_is_read_before_socket() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(b"socket").await.unwrap();
            client
        });

        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let mut conn = ConnectionStream::plain(server_stream);
        conn.queue_pending_bytes(b"left").unwrap();

        let mut buf = [0u8; 4];
        conn.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"left");

        let mut buf = [0u8; 6];
        conn.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"socket");
    }

    #[tokio::test]
    async fn test_pooled_pending_bytes_are_read_before_socket_without_copy_metric() {
        crate::pool::buffer::reset_hot_path_allocation_metrics();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(b"socket").await.unwrap();
            client
        });

        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(1024).unwrap(), 1);
        let mut pending = pool.acquire();
        pending.copy_from_slice(b"xxpooledyy");
        assert_eq!(pool.available_buffers(), 0);

        let mut conn = ConnectionStream::plain(server_stream);
        conn.queue_pooled_pending_bytes_first(pending, 2..8)
            .unwrap();
        assert_eq!(conn.pending_bytes_len(), 6);
        assert_eq!(
            pool.available_buffers(),
            0,
            "queued pending input should retain the pooled allocation"
        );

        let mut buf = [0u8; 6];
        conn.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"pooled");
        assert!(!conn.has_pending_bytes());
        assert_eq!(
            pool.available_buffers(),
            1,
            "fully consumed pending input should return the pooled allocation"
        );

        let metrics = crate::pool::buffer::hot_path_allocation_metrics_snapshot();
        assert_eq!(metrics.pending_backend_byte_heap_fallbacks, 0);

        let mut buf = [0u8; 6];
        conn.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"socket");
    }

    #[tokio::test]
    async fn taking_partly_consumed_pooled_input_returns_only_the_unread_range() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(1024).unwrap(), 1);
        let mut pending = pool.acquire();
        pending.copy_from_slice(b"xxpooledyy");
        let mut conn = ConnectionStream::plain(server_stream);
        conn.queue_pooled_pending_bytes_first(pending, 2..8)
            .unwrap();
        let mut consumed = [0; 2];
        conn.read_exact(&mut consumed).await.unwrap();

        let (pending, unread) = conn
            .take_leading_pooled_pending_input()
            .expect("partly consumed pooled input should remain queued");

        assert_eq!(&consumed, b"po");
        assert_eq!(&pending[unread], b"oled");
        assert!(!conn.has_pending_bytes());
    }

    #[tokio::test]
    async fn test_queue_pending_bytes_rejects_oversized_buffers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let mut conn = ConnectionStream::plain(server_stream);
        let large = vec![b'x'; MAX_PENDING_BACKEND_BYTES + 1];
        let err = conn.queue_pending_bytes(&large).unwrap_err();
        assert!(
            err.to_string()
                .contains(&MAX_PENDING_BACKEND_BYTES.to_string())
        );
        assert_eq!(conn.pending_bytes_len(), 0);
    }

    #[tokio::test]
    async fn pooled_pending_input_may_retain_more_than_the_copied_byte_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let retained_len = MAX_PENDING_BACKEND_BYTES + 1;
        let pool = crate::pool::BufferPool::new(
            crate::types::BufferSize::try_new(retained_len).unwrap(),
            1,
        );
        let mut pending = pool.acquire();
        pending.copy_from_slice(&vec![b'x'; retained_len]);
        let mut conn = ConnectionStream::plain(server_stream);

        conn.queue_pooled_pending_bytes_first(pending, 0..retained_len)
            .unwrap();

        assert_eq!(conn.pending_bytes_len(), retained_len);
    }

    #[allow(clippy::reversed_empty_ranges)]
    #[tokio::test]
    async fn test_queue_pooled_pending_bytes_rejects_backwards_range() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(1024).unwrap(), 1);
        let mut pending = pool.acquire();
        pending.copy_from_slice(b"pooled");

        let mut conn = ConnectionStream::plain(server_stream);
        let err = conn
            .queue_pooled_pending_bytes_first(pending, 5..2)
            .unwrap_err();
        assert!(err.to_string().contains("range start exceeds end"));
        assert_eq!(conn.pending_bytes_len(), 0);
    }

    #[tokio::test]
    async fn test_queue_pending_bytes_ignores_empty_buffers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let mut conn = ConnectionStream::plain(server_stream);
        conn.queue_pending_bytes(b"").unwrap();
        assert!(!conn.has_pending_bytes());
        assert_eq!(conn.pending_bytes_len(), 0);
    }

    #[tokio::test]
    async fn test_into_compressed_preserves_pending_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(b"socket").await.unwrap();
            client
        });

        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let mut conn = ConnectionStream::plain(server_stream);
        conn.queue_pending_bytes(b"left").unwrap();

        let mut conn = conn.into_compressed(1).unwrap();
        assert!(conn.is_compressed());
        assert_eq!(conn.pending_bytes_len(), 4);

        let mut buf = [0u8; 4];
        conn.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"left");
    }

    #[tokio::test]
    async fn test_into_compressed_rejects_already_compressed_stream() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let conn = ConnectionStream::compressed_plain(server_stream);
        let err = conn.into_compressed(1).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            err.to_string(),
            "cannot enable compression on an already-compressed connection"
        );
    }

    #[tokio::test]
    async fn test_plain_connection_debug_format() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle = tokio::spawn(async move { TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let conn = ConnectionStream::plain(server_stream);
        // Test Debug implementation
        let debug_str = format!("{conn:?}");
        assert!(
            debug_str.contains("Plain"),
            "Debug output should indicate Plain TCP"
        );
    }

    #[tokio::test]
    async fn first_pooled_pending_handoff_stays_inline_without_heap_fallback() {
        crate::pool::buffer::reset_hot_path_allocation_metrics();
        let (server, _client) = tokio::io::duplex(16);
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(1024).unwrap(), 1);
        let mut pending = pool.acquire();
        pending.copy_from_slice(b"220 first\r\n223 second\r\n");

        let mut conn = ConnectionStream::for_test(server);
        conn.queue_pooled_pending_bytes_first(pending, 11..23)
            .unwrap();

        assert!(
            conn.pending_input.overflow.is_none(),
            "first pooled handoff should stay in inline front slot without allocating overflow queue"
        );
        assert_eq!(conn.pending_bytes_len(), 12);

        let metrics = crate::pool::buffer::hot_path_allocation_metrics_snapshot();
        assert_eq!(metrics.pending_backend_byte_heap_fallbacks, 0);

        let (taken, range) = conn
            .take_leading_pooled_pending_input()
            .expect("inline pooled segment should be takeable");
        assert_eq!(&taken[range], b"223 second\r\n");
        assert!(conn.pending_input.overflow.is_none());
        assert!(!conn.has_pending_bytes());
        drop(taken);
        assert_eq!(pool.available_buffers(), 1);

        let metrics = crate::pool::buffer::hot_path_allocation_metrics_snapshot();
        assert_eq!(metrics.pending_backend_byte_heap_fallbacks, 0);
    }

    #[tokio::test]
    async fn overflow_pending_input_records_fallback_and_preserves_order() {
        crate::pool::buffer::reset_hot_path_allocation_metrics();
        let (server, _client) = tokio::io::duplex(16);
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(1024).unwrap(), 3);
        let mut conn = ConnectionStream::for_test(server);

        let mut seg1 = pool.acquire();
        seg1.copy_from_slice(b"B");
        conn.queue_pooled_pending_bytes_first(seg1, 0..1).unwrap();
        assert!(conn.pending_input.overflow.is_none());
        assert_eq!(
            crate::pool::buffer::hot_path_allocation_metrics_snapshot()
                .pending_backend_byte_heap_fallbacks,
            0
        );

        let mut seg2 = pool.acquire();
        seg2.copy_from_slice(b"A");
        conn.queue_pooled_pending_bytes_first(seg2, 0..1).unwrap();
        assert!(conn.pending_input.overflow.is_some());
        assert_eq!(
            crate::pool::buffer::hot_path_allocation_metrics_snapshot()
                .pending_backend_byte_heap_fallbacks,
            1
        );

        // Queue copied bytes at the back and another copied segment at the front.
        conn.queue_pending_bytes(b"C").unwrap();
        conn.queue_pending_bytes_first(b"0").unwrap();
        let mut seg0 = pool.acquire();
        seg0.copy_from_slice(b"!");
        conn.queue_pooled_pending_bytes_first(seg0, 0..1).unwrap();

        // Expected order: "!" (pooled), "0" (copied), "A" (pooled), "B" (pooled), "C" (copied).
        let (taken, range) = conn
            .take_leading_pooled_pending_input()
            .expect("leading pooled segment");
        assert_eq!(&taken[range], b"!");
        assert!(
            conn.take_leading_pooled_pending_input().is_none(),
            "copied segment '0' should now be at front"
        );

        let mut one = [0u8; 1];
        conn.read_exact(&mut one).await.unwrap();
        assert_eq!(&one, b"0");

        let (taken, range) = conn
            .take_leading_pooled_pending_input()
            .expect("segment A should be promoted to front");
        assert_eq!(&taken[range], b"A");

        let (taken, range) = conn
            .take_leading_pooled_pending_input()
            .expect("segment B should be promoted to front");
        assert_eq!(&taken[range], b"B");

        conn.read_exact(&mut one).await.unwrap();
        assert_eq!(&one, b"C");
        assert!(!conn.has_pending_bytes());
    }

    #[test]
    fn connection_stream_size_stays_compact() {
        let size = std::mem::size_of::<ConnectionStream>();
        assert!(
            size <= 144,
            "ConnectionStream grew to {size} bytes; keep pending input compact"
        );
    }

    #[test]
    fn poll_read_capped_limits_read_and_preserves_existing_prefix() {
        struct FillStream {
            remaining: usize,
            byte: u8,
            seen_remaining: Vec<usize>,
        }

        impl AsyncRead for FillStream {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                self.seen_remaining.push(buf.remaining());
                let n = self.remaining.min(buf.remaining());
                let byte = self.byte;
                let dest = buf.initialize_unfilled_to(n);
                dest.fill(byte);
                buf.advance(n);
                self.remaining -= n;
                Poll::Ready(Ok(()))
            }
        }

        let waker = std::task::Waker::noop();
        let mut cx = Context::from_waker(waker);

        let mut backing = [std::mem::MaybeUninit::uninit(); TLS_MIN_READ_BYTES + 1024];
        let mut buf = ReadBuf::uninit(&mut backing);
        buf.put_slice(b"prefix:");
        let prefix_len = buf.filled().len();

        let mut stream = FillStream {
            remaining: TLS_MIN_READ_BYTES + 500,
            byte: b'x',
            seen_remaining: Vec::new(),
        };

        let poll = poll_read_capped(Pin::new(&mut stream), &mut cx, &mut buf, TLS_MIN_READ_BYTES);
        assert!(matches!(poll, Poll::Ready(Ok(()))));
        assert_eq!(stream.seen_remaining, vec![TLS_MIN_READ_BYTES]);
        assert_eq!(buf.filled().len(), prefix_len + TLS_MIN_READ_BYTES);
        assert_eq!(buf.initialized().len(), prefix_len + TLS_MIN_READ_BYTES);
        assert_eq!(&buf.filled()[..prefix_len], b"prefix:");
        assert!(buf.filled()[prefix_len..].iter().all(|&b| b == b'x'));

        // Remaining space is now <= TLS_MIN_READ_BYTES, so the next call passes through directly.
        let expected_rem = buf.remaining();
        let poll = poll_read_capped(Pin::new(&mut stream), &mut cx, &mut buf, TLS_MIN_READ_BYTES);
        assert!(matches!(poll, Poll::Ready(Ok(()))));
        assert_eq!(
            stream.seen_remaining,
            vec![TLS_MIN_READ_BYTES, expected_rem]
        );
        assert_eq!(buf.filled().len(), prefix_len + TLS_MIN_READ_BYTES + 500);
    }

    #[test]
    fn tls_read_cap_adapts_across_active_lease_counts() {
        assert_eq!(tls_read_cap_for_active_leases(0), 1024 * 1024);
        assert_eq!(tls_read_cap_for_active_leases(1), 1024 * 1024);
        assert_eq!(tls_read_cap_for_active_leases(2), 512 * 1024);
        assert_eq!(tls_read_cap_for_active_leases(3), 320 * 1024);
        assert_eq!(tls_read_cap_for_active_leases(4), 256 * 1024);
        assert_eq!(tls_read_cap_for_active_leases(8), 128 * 1024);
        assert_eq!(tls_read_cap_for_active_leases(9), 64 * 1024);
        assert_eq!(tls_read_cap_for_active_leases(16), 64 * 1024);
        assert_eq!(tls_read_cap_for_active_leases(32), 64 * 1024);
        assert_eq!(tls_read_cap_for_active_leases(1024), 64 * 1024);
    }

    #[tokio::test]
    async fn active_tls_lease_tracks_tls_and_ignores_plain_streams() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let client = TcpStream::connect(addr).await.unwrap();
        let _server = accept.await.unwrap();

        let plain = ConnectionStream::plain(client);
        assert!(ActiveTlsLease::acquire_if_tls(&plain).is_none());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = crate::session::multiline_framing::test_tls_acceptor();
        let manager = crate::tls::TlsManager::new(
            crate::tls::TlsConfig::builder()
                .enabled(true)
                .verify_cert(false)
                .build(),
        )
        .unwrap();
        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let _tls = acceptor.accept(tcp).await.unwrap();
        });
        let client_tcp = TcpStream::connect(addr).await.unwrap();
        let client_tls = manager
            .handshake(client_tcp, "localhost", "test")
            .await
            .unwrap();
        let tls_stream = ConnectionStream::tls(client_tls);

        let before = ACTIVE_TLS_LEASES.load(Ordering::Relaxed);
        let lease = ActiveTlsLease::acquire_if_tls(&tls_stream);
        assert!(lease.is_some());
        assert!(ACTIVE_TLS_LEASES.load(Ordering::Relaxed) > before);
        drop(lease);
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn compressed_tls_probes_preserve_each_decoded_byte_and_detect_shutdown() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = crate::session::multiline_framing::test_tls_acceptor();
        let manager = crate::tls::TlsManager::new(
            crate::tls::TlsConfig::builder()
                .enabled(true)
                .verify_cert(false)
                .build(),
        )
        .unwrap();
        let server = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            let mut sender = crate::compression::DecompressStream::new(tls);
            sender.write_all(b"abcdefgh").await.unwrap();
            sender.flush().await.unwrap();
            sender
        };
        let client = async {
            let tcp = TcpStream::connect(addr).await.unwrap();
            ConnectionStream::compressed_tls(
                manager.handshake(tcp, "localhost", "test").await.unwrap(),
            )
        };
        let (mut sender, mut conn) = tokio::join!(server, client);
        for (index, byte) in b"abcdefgh".iter().enumerate() {
            assert_eq!(conn.read_u8().await.unwrap(), *byte);
            for _ in 0..2 {
                assert_eq!(conn.has_buffered_transport_bytes(), index != 7);
            }
        }
        sender.get_mut().shutdown().await.unwrap();
        assert_eq!(conn.read(&mut [0]).await.unwrap(), 0);
        assert!(conn.has_buffered_transport_bytes());
    }

    #[tokio::test]
    async fn tls_has_buffered_plaintext_reports_consumed_close_notify() {
        let acceptor = crate::session::multiline_framing::test_tls_acceptor();
        let manager = crate::tls::TlsManager::new(
            crate::tls::TlsConfig::builder()
                .enabled(true)
                .verify_cert(false)
                .build(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            tls.write_all(b"223 0 <eof@example>\r\n").await.unwrap();
            tls.shutdown().await.unwrap();
            // Keep the underlying TCP socket alive so only TLS close_notify signals EOF.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        });

        let tcp = TcpStream::connect(addr).await.unwrap();
        let tls = manager.handshake(tcp, "localhost", "test").await.unwrap();
        let mut conn = ConnectionStream::tls(tls);
        let mut buf = [0u8; 64];
        let n = conn.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"223 0 <eof@example>\r\n");
        let _ = conn.read(&mut buf).await.unwrap();
        assert!(
            conn.has_tls_buffered_plaintext(),
            "consumed TLS close_notify must mark connection non-reusable"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tls_has_buffered_plaintext_reports_fragmented_ciphertext_record() {
        struct CaptureWriter {
            inner: TcpStream,
            capturing: bool,
            captured: Vec<u8>,
        }

        impl AsyncRead for CaptureWriter {
            fn poll_read(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
            }
        }

        impl AsyncWrite for CaptureWriter {
            fn poll_write(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                let this = self.get_mut();
                if this.capturing {
                    this.captured.extend_from_slice(buf);
                    return Poll::Ready(Ok(buf.len()));
                }
                Pin::new(&mut this.inner).poll_write(cx, buf)
            }

            fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                let this = self.get_mut();
                if this.capturing {
                    return Poll::Ready(Ok(()));
                }
                Pin::new(&mut this.inner).poll_flush(cx)
            }

            fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
            }
        }

        let acceptor = crate::session::multiline_framing::test_tls_acceptor();
        let manager = crate::tls::TlsManager::new(
            crate::tls::TlsConfig::builder()
                .enabled(true)
                .verify_cert(false)
                .build(),
        )
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (ready_read_tx, ready_read_rx) = tokio::sync::oneshot::channel::<()>();
        let (fragment_sent_tx, fragment_sent_rx) = tokio::sync::oneshot::channel::<()>();
        let (send_rest_tx, send_rest_rx) = tokio::sync::oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor
                .accept(CaptureWriter {
                    inner: tcp,
                    capturing: false,
                    captured: Vec::new(),
                })
                .await
                .unwrap();

            // Flush any post-handshake records before capturing Record 1 and Record 2.
            tls.write_all(b"200 Ready\r\n").await.unwrap();
            tls.flush().await.unwrap();
            ready_read_rx.await.unwrap();

            tls.get_mut().0.capturing = true;
            tls.write_all(b"223 0 <first@example>\r\n").await.unwrap();
            tls.flush().await.unwrap();
            let record1 = std::mem::take(&mut tls.get_mut().0.captured);

            tls.write_all(b"223 0 <second@example>\r\n").await.unwrap();
            tls.flush().await.unwrap();
            let record2 = std::mem::take(&mut tls.get_mut().0.captured);
            tls.get_mut().0.capturing = false;

            assert!(record2.len() > 10);
            let mut first_write = record1;
            first_write.extend_from_slice(&record2[..10]);
            tls.get_mut().0.inner.write_all(&first_write).await.unwrap();
            tls.get_mut().0.inner.flush().await.unwrap();
            let _ = fragment_sent_tx.send(());

            send_rest_rx.await.unwrap();
            tls.get_mut()
                .0
                .inner
                .write_all(&record2[10..])
                .await
                .unwrap();
            tls.get_mut().0.inner.flush().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });

        let tcp = TcpStream::connect(addr).await.unwrap();
        let tls = manager.handshake(tcp, "localhost", "test").await.unwrap();
        let mut conn = ConnectionStream::tls(tls);
        let mut buf = [0u8; 64];

        let n = conn.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"200 Ready\r\n");
        assert!(!conn.has_tls_buffered_plaintext());
        let _ = ready_read_tx.send(());

        fragment_sent_rx.await.unwrap();
        let n = conn.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"223 0 <first@example>\r\n");
        assert!(
            conn.has_tls_buffered_plaintext(),
            "incomplete ciphertext retained in rustls deframer must mark connection non-reusable"
        );

        let _ = send_rest_tx.send(());
        let n = conn.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"223 0 <second@example>\r\n");
        assert!(
            !conn.has_tls_buffered_plaintext(),
            "completing the fragmented TLS record must restore clean record boundary"
        );

        server.await.unwrap();
    }
}
