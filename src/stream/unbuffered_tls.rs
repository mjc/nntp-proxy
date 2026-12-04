//! Unbuffered `rustls` client stream backed by transient LIFO pooled read buffers.
//!
//! Standard `tokio_rustls::client::TlsStream` delegates to `rustls`'s internal
//! `DeframerVecBuffer`, which caps socket reads at 4–18 KiB and shrinks back to
//! 4 KiB whenever emptied. Using `UnbufferedClientConnection` directly lets the
//! hot pass-through path read up to 128 KiB of ciphertext in one `recvfrom`
//! syscall into a transiently borrowed LIFO `PooledBuffer`, decrypt all complete
//! TLS records without `DeframerVecBuffer` resize/shift overhead, and release
//! the pooled buffer before the next backend await.

use crate::pool::{BufferPool, PooledBuffer};
use rustls::ClientConfig;
use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::ServerName;
use rustls::unbuffered::{
    ConnectionState, EncodeError, EncryptError, InsufficientSizeError, UnbufferedStatus,
};
use std::collections::VecDeque;
use std::io::{self, IoSlice};
use std::ops::Range;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;

/// Maximum wire size of a single TLS record (`5 + 16384 + 2048`), matching
/// `rustls::internal::msgs::message::MAX_WIRE_SIZE`.
const MAX_TLS_WIRE_RECORD_BYTES: usize = 18_437;

/// Maximum ciphertext read batch for the pass-through hot path (256 KiB ≈ 15–16
/// full 16 KiB TLS records per `recvfrom`, keeping each batch inside a 512 KiB L2 cache).
const TLS_UNBUF_READ_CAP: usize = 256 * 1024;

/// Maximum handshake receive buffer (supports large certificate chains).
const MAX_HANDSHAKE_RX_BYTES: usize = 64 * 1024 + 4096;

/// Maximum plaintext bytes encrypted into one outgoing TLS record.
const MAX_TX_PLAINTEXT_RECORD: usize = 16 * 1024;

/// Retained outgoing buffer capacity after handshake completes.
const STEADY_TX_CAPACITY: usize = 2048;

#[derive(Debug)]
struct PlaintextChunk {
    bytes: Vec<u8>,
    pos: usize,
}

impl PlaintextChunk {
    const fn new(bytes: Vec<u8>) -> Self {
        Self { bytes, pos: 0 }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        &self.bytes[self.pos..]
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    #[inline]
    fn advance(&mut self, amt: usize) {
        self.pos = (self.pos + amt).min(self.bytes.len());
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.pos >= self.bytes.len()
    }
}

/// Ciphertext batch ready for synchronous `UnbufferedClientConnection` deframing.
pub(crate) enum WireBatch {
    /// Zero-allocation LIFO-pooled buffer (normal production path).
    Pooled {
        buf: PooledBuffer,
        pos: usize,
        end: usize,
    },
    /// Heap fallback used only when a test configures `buffer_pool_size` smaller
    /// than a single maximum-size TLS record (`18,437` bytes).
    SmallPoolScratch {
        bytes: Vec<u8>,
        pos: usize,
        end: usize,
    },
}

impl WireBatch {
    #[inline]
    pub(crate) fn remaining_mut(&mut self) -> &mut [u8] {
        match self {
            Self::Pooled { buf, pos, end } => &mut buf.as_mut_initialized_slice()[*pos..*end],
            Self::SmallPoolScratch { bytes, pos, end } => &mut bytes[*pos..*end],
        }
    }

    #[inline]
    pub(crate) const fn remaining_len(&self) -> usize {
        match self {
            Self::Pooled { pos, end, .. } | Self::SmallPoolScratch { pos, end, .. } => {
                end.saturating_sub(*pos)
            }
        }
    }

    #[inline]
    pub(crate) fn advance(&mut self, amt: usize) {
        match self {
            Self::Pooled { pos, end, .. } | Self::SmallPoolScratch { pos, end, .. } => {
                *pos = (*pos + amt).min(*end);
            }
        }
    }
}

/// Whether unread ciphertext stashed into `rx_partial` has already been
/// inspected by `rustls` or may still contain a complete TLS record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WireBatchRemainder {
    /// `rustls` did not finish inspecting these bytes (for example, after an
    /// early exit on response completion or fallback). They must be fed back to
    /// `process_tls_records` before waiting for TCP readability.
    MayContainCompleteRecord,
    /// `rustls` already inspected these bytes and needs more wire data from the
    /// socket before decrypting another TLS record.
    NeedsMoreSocketBytes,
}

/// Pure-Rust `rustls` client stream using `UnbufferedClientConnection`.
pub struct UnbufferedTlsStream {
    io: TcpStream,
    conn: UnbufferedClientConnection,
    /// Trailing ciphertext bytes (< `MAX_TLS_WIRE_RECORD_BYTES`), or scratch
    /// ciphertext storage for non-hot `AsyncRead` calls. Always empty whenever
    /// `rx_pooled_tail` is `Some`.
    rx_partial: Vec<u8>,
    rx_partial_pos: usize,
    rx_partial_remainder: WireBatchRemainder,
    /// Leftover ciphertext from a previous pass-through `PooledBuffer` batch
    /// when a response terminated mid-batch with >= 1 full record still unread.
    rx_pooled_tail: Option<(PooledBuffer, Range<usize>)>,
    /// Already-decrypted plaintext chunks waiting for consumption.
    rx_plaintext: VecDeque<PlaintextChunk>,
    /// Outgoing encrypted TLS bytes awaiting socket writes.
    tx_buf: Vec<u8>,
    tx_pos: usize,
    peer_closed: bool,
    sent_close_notify: bool,
}

impl std::fmt::Debug for UnbufferedTlsStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnbufferedTlsStream")
            .field("rx_partial_remaining", &self.rx_partial_remaining())
            .field("has_rx_pooled_tail", &self.rx_pooled_tail.is_some())
            .field("rx_plaintext_chunks", &self.rx_plaintext.len())
            .field("tx_pending", &self.tx_buf.len().saturating_sub(self.tx_pos))
            .field("peer_closed", &self.peer_closed)
            .finish_non_exhaustive()
    }
}

fn encode_into_vec(
    enc: &mut rustls::unbuffered::EncodeTlsData<'_, rustls::client::ClientConnectionData>,
    dst: &mut Vec<u8>,
) -> io::Result<()> {
    let base = dst.len();
    let initial_room = 4096;
    dst.resize(base + initial_room, 0);
    match enc.encode(&mut dst[base..]) {
        Ok(written) => {
            dst.truncate(base + written);
            Ok(())
        }
        Err(EncodeError::InsufficientSize(InsufficientSizeError { required_size })) => {
            dst.resize(base + required_size, 0);
            let written = enc
                .encode(&mut dst[base..])
                .map_err(|err| io::Error::other(format!("TLS encode failed: {err}")))?;
            dst.truncate(base + written);
            Ok(())
        }
        Err(err) => {
            dst.truncate(base);
            Err(io::Error::other(format!("TLS encode failed: {err}")))
        }
    }
}

fn encrypt_into_vec(
    wt: &mut rustls::unbuffered::WriteTraffic<'_, rustls::client::ClientConnectionData>,
    plaintext: &[u8],
    dst: &mut Vec<u8>,
) -> io::Result<()> {
    let base = dst.len();
    let initial_room = plaintext.len() + 64;
    dst.resize(base + initial_room, 0);
    match wt.encrypt(plaintext, &mut dst[base..]) {
        Ok(written) => {
            dst.truncate(base + written);
            Ok(())
        }
        Err(EncryptError::InsufficientSize(InsufficientSizeError { required_size })) => {
            dst.resize(base + required_size, 0);
            let written = wt
                .encrypt(plaintext, &mut dst[base..])
                .map_err(|err| io::Error::other(format!("TLS encrypt failed: {err}")))?;
            dst.truncate(base + written);
            Ok(())
        }
        Err(err) => {
            dst.truncate(base);
            Err(io::Error::other(format!("TLS encrypt failed: {err}")))
        }
    }
}

fn queue_close_notify_into_vec(
    wt: &mut rustls::unbuffered::WriteTraffic<'_, rustls::client::ClientConnectionData>,
    dst: &mut Vec<u8>,
) -> io::Result<()> {
    let base = dst.len();
    dst.resize(base + 128, 0);
    match wt.queue_close_notify(&mut dst[base..]) {
        Ok(written) => {
            dst.truncate(base + written);
            Ok(())
        }
        Err(EncryptError::InsufficientSize(InsufficientSizeError { required_size })) => {
            dst.resize(base + required_size, 0);
            let written = wt
                .queue_close_notify(&mut dst[base..])
                .map_err(|err| io::Error::other(format!("TLS close_notify failed: {err}")))?;
            dst.truncate(base + written);
            Ok(())
        }
        Err(err) => {
            dst.truncate(base);
            Err(io::Error::other(format!("TLS close_notify failed: {err}")))
        }
    }
}

fn try_drain_alert_records(conn: &mut UnbufferedClientConnection, tx_buf: &mut Vec<u8>) {
    for _ in 0..4 {
        let UnbufferedStatus { state, .. } = conn.process_tls_records(&mut []);
        match state {
            Ok(ConnectionState::EncodeTlsData(mut enc)) => {
                if encode_into_vec(&mut enc, tx_buf).is_err() {
                    break;
                }
            }
            Ok(ConnectionState::TransmitTlsData(tx)) => {
                tx.done();
                break;
            }
            _ => break,
        }
    }
}

impl UnbufferedTlsStream {
    /// Complete a TLS client handshake over `io` using `UnbufferedClientConnection`.
    ///
    /// # Errors
    /// Returns any `rustls` handshake or TCP I/O error.
    pub async fn connect(
        mut io: TcpStream,
        config: Arc<ClientConfig>,
        server_name: ServerName<'static>,
    ) -> io::Result<Self> {
        let mut conn = UnbufferedClientConnection::new(config, server_name)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;

        let mut rx_buf = vec![0u8; 16 * 1024];
        let mut rx_used = 0usize;
        let mut tx_buf = Vec::with_capacity(4096);
        let mut rx_plaintext = VecDeque::new();

        loop {
            let UnbufferedStatus { mut discard, state } =
                conn.process_tls_records(&mut rx_buf[..rx_used]);

            let mut need_read = false;
            let mut handshake_done = false;

            match state {
                Ok(ConnectionState::EncodeTlsData(mut enc)) => {
                    encode_into_vec(&mut enc, &mut tx_buf)?;
                }
                Ok(ConnectionState::TransmitTlsData(tx)) => {
                    if !tx_buf.is_empty() {
                        io.write_all(&tx_buf).await?;
                        tx_buf.clear();
                    }
                    tx.done();
                }
                Ok(ConnectionState::BlockedHandshake) => {
                    need_read = true;
                }
                Ok(ConnectionState::ReadTraffic(mut rt)) => {
                    while let Some(rec) = rt.next_record() {
                        let rec =
                            rec.map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                        discard += rec.discard;
                        if !rec.payload.is_empty() {
                            rx_plaintext.push_back(PlaintextChunk::new(rec.payload.to_vec()));
                        }
                    }
                }
                Ok(ConnectionState::WriteTraffic(_)) => {
                    handshake_done = true;
                }
                Ok(ConnectionState::PeerClosed | ConnectionState::Closed) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "tls handshake eof",
                    ));
                }
                Ok(ConnectionState::ReadEarlyData(_)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected server early-data state on client connection",
                    ));
                }
                Ok(_) => {
                    need_read = true;
                }
                Err(err) => {
                    try_drain_alert_records(&mut conn, &mut tx_buf);
                    if !tx_buf.is_empty() {
                        let _ = io.write_all(&tx_buf).await;
                    }
                    return Err(io::Error::new(io::ErrorKind::InvalidData, err));
                }
            }

            if discard > 0 {
                let discard = discard.min(rx_used);
                rx_buf.copy_within(discard..rx_used, 0);
                rx_used -= discard;
            }

            if handshake_done {
                let (rx_partial, rx_partial_remainder) = if rx_used > 0 {
                    (
                        rx_buf[..rx_used].to_vec(),
                        WireBatchRemainder::MayContainCompleteRecord,
                    )
                } else {
                    (Vec::new(), WireBatchRemainder::NeedsMoreSocketBytes)
                };
                tx_buf.clear();
                tx_buf.shrink_to(STEADY_TX_CAPACITY);
                return Ok(Self {
                    io,
                    conn,
                    rx_partial,
                    rx_partial_pos: 0,
                    rx_partial_remainder,
                    rx_pooled_tail: None,
                    rx_plaintext,
                    tx_buf,
                    tx_pos: 0,
                    peer_closed: false,
                    sent_close_notify: false,
                });
            }

            if need_read {
                if rx_used == rx_buf.len() {
                    if rx_buf.len() >= MAX_HANDSHAKE_RX_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "TLS handshake record exceeds maximum buffer size",
                        ));
                    }
                    let next_len = (rx_buf.len() * 2).min(MAX_HANDSHAKE_RX_BYTES);
                    rx_buf.resize(next_len, 0);
                }
                let n = io.read(&mut rx_buf[rx_used..]).await?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "tls handshake eof",
                    ));
                }
                rx_used += n;
            }
        }
    }

    /// Borrow the underlying TCP socket.
    #[inline]
    #[must_use]
    pub const fn get_ref(&self) -> &TcpStream {
        &self.io
    }

    #[inline]
    fn rx_partial_remaining(&self) -> usize {
        self.rx_partial.len().saturating_sub(self.rx_partial_pos)
    }

    /// Returns `true` if any already-decrypted plaintext chunk is buffered.
    #[inline]
    #[must_use]
    pub fn has_buffered_plaintext(&self) -> bool {
        self.rx_plaintext.iter().any(|chunk| !chunk.is_empty())
    }

    /// Returns `true` if any unread decrypted plaintext or read-ahead ciphertext
    /// is buffered in userspace.
    #[inline]
    #[must_use]
    pub fn has_buffered_input(&self) -> bool {
        self.has_buffered_plaintext()
            || self.rx_partial_remaining() > 0
            || self.rx_pooled_tail.is_some()
    }

    #[inline]
    pub(crate) fn mark_peer_closed(&mut self) {
        self.peer_closed = true;
    }

    /// Borrow the leading already-decrypted plaintext slice, if any.
    #[inline]
    pub(crate) fn peek_plaintext(&mut self) -> Option<&[u8]> {
        while let Some(front) = self.rx_plaintext.front() {
            if front.is_empty() {
                self.rx_plaintext.pop_front();
            } else {
                break;
            }
        }
        self.rx_plaintext.front().map(PlaintextChunk::as_slice)
    }

    /// Advance past `amt` bytes in the leading plaintext chunk.
    #[inline]
    pub(crate) fn consume_plaintext(&mut self, amt: usize) {
        if let Some(front) = self.rx_plaintext.front_mut() {
            front.advance(amt);
            if front.is_empty() {
                self.rx_plaintext.pop_front();
            }
        }
    }

    /// Queue leftover plaintext bytes from a split/packed record ahead of any
    /// later unread ciphertext.
    pub(crate) fn push_plaintext_back(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.rx_plaintext
                .push_back(PlaintextChunk::new(bytes.to_vec()));
        }
    }

    /// Split mutable borrows of the `rustls` state machine and outgoing ciphertext
    /// buffer so callers can handle `EncodeTlsData` without overlapping borrows.
    #[inline]
    pub(crate) fn conn_and_tx_mut(&mut self) -> (&mut UnbufferedClientConnection, &mut Vec<u8>) {
        (&mut self.conn, &mut self.tx_buf)
    }

    /// Encode a TLS control/handshake record into `dst`.
    pub(crate) fn encode_control_into(
        enc: &mut rustls::unbuffered::EncodeTlsData<'_, rustls::client::ClientConnectionData>,
        dst: &mut Vec<u8>,
    ) -> io::Result<()> {
        encode_into_vec(enc, dst)
    }

    /// Flush all queued outgoing TLS bytes asynchronously to TCP.
    pub(crate) async fn flush_tx(&mut self) -> io::Result<()> {
        if self.tx_pos < self.tx_buf.len() {
            self.io.write_all(&self.tx_buf[self.tx_pos..]).await?;
            self.tx_buf.clear();
            self.tx_pos = 0;
        }
        Ok(())
    }

    /// Best-effort alert flush after a TLS protocol error.
    pub(crate) async fn send_pending_alert(&mut self) {
        try_drain_alert_records(&mut self.conn, &mut self.tx_buf);
        if self.tx_pos < self.tx_buf.len() {
            let _ = self.io.write_all(&self.tx_buf[self.tx_pos..]).await;
            self.tx_buf.clear();
            self.tx_pos = 0;
        }
    }

    /// Stash unread ciphertext remaining in a [`WireBatch`].
    ///
    /// Small remainders (< `MAX_TLS_WIRE_RECORD_BYTES`) or already-inspected
    /// partial records are stored in `rx_partial` so the LIFO `PooledBuffer`
    /// returns immediately to `BufferPool`. Larger uninspected pipelined tails
    /// (>= 1 full record) retain the `PooledBuffer` without copying so the next
    /// response consumes it directly.
    pub(crate) fn stash_wire_batch(&mut self, batch: WireBatch, remainder: WireBatchRemainder) {
        let remaining = batch.remaining_len();
        if remaining == 0 {
            self.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
            return;
        }
        debug_assert!(self.rx_partial_remaining() == 0);
        debug_assert!(self.rx_pooled_tail.is_none());

        match batch {
            WireBatch::Pooled { buf, pos, end } => {
                if remaining >= MAX_TLS_WIRE_RECORD_BYTES
                    && remainder == WireBatchRemainder::MayContainCompleteRecord
                {
                    self.rx_pooled_tail = Some((buf, pos..end));
                    self.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
                } else {
                    self.rx_partial.clear();
                    self.rx_partial_pos = 0;
                    self.rx_partial.extend_from_slice(&buf[pos..end]);
                    self.rx_partial_remainder = remainder;
                }
            }
            WireBatch::SmallPoolScratch {
                mut bytes,
                pos,
                end,
            } => {
                bytes.truncate(end);
                self.rx_partial = bytes;
                self.rx_partial_pos = pos;
                self.rx_partial_remainder = remainder;
            }
        }
    }

    /// Acquire the next ciphertext batch for pass-through TLS decryption.
    ///
    /// Yields any uninspected buffered ciphertext immediately without waiting on
    /// socket readability, so pipelined short TLS records (such as `430`) packed
    /// behind an earlier response never deadlock waiting for more TCP bytes.
    /// When socket I/O is needed, waits for `io.readable().await` **before**
    /// acquiring a LIFO `PooledBuffer`, so no pooled buffer is retained across
    /// backend network RTT awaits. Returns `Ok(None)` on TCP EOF.
    pub(crate) async fn next_wire_batch(
        &mut self,
        pool: &BufferPool,
    ) -> io::Result<Option<WireBatch>> {
        if let Some((buf, range)) = self.rx_pooled_tail.take() {
            return Ok(Some(WireBatch::Pooled {
                buf,
                pos: range.start,
                end: range.end,
            }));
        }

        if self.rx_partial_remaining() > 0
            && self.rx_partial_remainder == WireBatchRemainder::MayContainCompleteRecord
        {
            let bytes = std::mem::take(&mut self.rx_partial);
            let pos = self.rx_partial_pos;
            let end = bytes.len();
            self.rx_partial_pos = 0;
            self.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
            return Ok(Some(WireBatch::SmallPoolScratch { bytes, pos, end }));
        }

        if self.peer_closed {
            return Ok(None);
        }

        let use_pool = pool.buffer_size_bytes() >= MAX_TLS_WIRE_RECORD_BYTES;

        loop {
            self.io.readable().await?;

            let partial_len = self.rx_partial_remaining();
            if use_pool {
                let mut buf = pool.acquire();
                let prefix = &self.rx_partial[self.rx_partial_pos..];
                match buf.try_read_tcp_after_prefix(&self.io, prefix, TLS_UNBUF_READ_CAP) {
                    Ok(0) => {
                        self.peer_closed = true;
                        self.rx_partial.clear();
                        self.rx_partial_pos = 0;
                        self.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
                        return Ok(None);
                    }
                    Ok(n) => {
                        self.rx_partial.clear();
                        self.rx_partial_pos = 0;
                        self.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
                        return Ok(Some(WireBatch::Pooled {
                            buf,
                            pos: 0,
                            end: partial_len + n,
                        }));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        // Drop `buf` back to LIFO pool before awaiting readable() again.
                        continue;
                    }
                    Err(err) => return Err(err),
                }
            } else {
                let mut bytes = Vec::with_capacity(MAX_TLS_WIRE_RECORD_BYTES * 2);
                if partial_len > 0 {
                    bytes.extend_from_slice(&self.rx_partial[self.rx_partial_pos..]);
                }
                let target_cap = (partial_len + MAX_TLS_WIRE_RECORD_BYTES).max(32 * 1024);
                bytes.resize(target_cap, 0);
                match self.io.try_read(&mut bytes[partial_len..]) {
                    Ok(0) => {
                        self.peer_closed = true;
                        self.rx_partial.clear();
                        self.rx_partial_pos = 0;
                        self.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
                        return Ok(None);
                    }
                    Ok(n) => {
                        self.rx_partial.clear();
                        self.rx_partial_pos = 0;
                        self.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
                        let total = partial_len + n;
                        bytes.truncate(total);
                        return Ok(Some(WireBatch::SmallPoolScratch {
                            bytes,
                            pos: 0,
                            end: total,
                        }));
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(err) => return Err(err),
                }
            }
        }
    }

    fn poll_flush_tx(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.tx_pos < self.tx_buf.len() {
            match Pin::new(&mut self.io).poll_write(cx, &self.tx_buf[self.tx_pos..]) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to flush outgoing TLS records",
                    )));
                }
                Poll::Ready(Ok(n)) => {
                    self.tx_pos += n;
                }
            }
        }
        self.tx_buf.clear();
        self.tx_pos = 0;
        Poll::Ready(Ok(()))
    }

    fn compact_rx_partial(&mut self) {
        if self.rx_partial_pos == 0 {
            return;
        }
        let rem = self.rx_partial_remaining();
        if rem == 0 {
            self.rx_partial.clear();
        } else {
            self.rx_partial.copy_within(self.rx_partial_pos.., 0);
            self.rx_partial.truncate(rem);
        }
        self.rx_partial_pos = 0;
    }

    fn materialize_pooled_tail_into_partial(&mut self) {
        if let Some((buf, range)) = self.rx_pooled_tail.take() {
            self.compact_rx_partial();
            self.rx_partial.extend_from_slice(&buf[range]);
            self.rx_partial_remainder = WireBatchRemainder::MayContainCompleteRecord;
        }
    }

    fn copy_plaintext_into(&mut self, out: &mut ReadBuf<'_>) -> usize {
        let mut copied = 0usize;
        while out.remaining() > 0 {
            let Some(front) = self.rx_plaintext.front_mut() else {
                break;
            };
            let take = front.remaining().min(out.remaining());
            if take > 0 {
                out.put_slice(&front.as_slice()[..take]);
                front.advance(take);
                copied += take;
            }
            if front.is_empty() {
                self.rx_plaintext.pop_front();
            }
        }
        copied
    }
}

impl AsyncRead for UnbufferedTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.copy_plaintext_into(out) > 0 {
            return Poll::Ready(Ok(()));
        }
        if this.peer_closed {
            return Poll::Ready(Ok(()));
        }

        // Move any leftover pass-through pooled ciphertext into `rx_partial`
        // before running the generic `AsyncRead` path (used for setup, fallback,
        // compression, and stateful sessions).
        this.materialize_pooled_tail_into_partial();

        loop {
            // Drain any pending control writes (e.g., KeyUpdate response) first.
            if this.tx_pos < this.tx_buf.len() {
                match this.poll_flush_tx(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Ready(Ok(())) => {}
                }
            }

            let mut need_socket_read = false;
            let mut need_tx_flush = false;
            let mut got_plaintext = false;

            if this.rx_partial_pos < this.rx_partial.len() {
                let UnbufferedStatus { mut discard, state } = this
                    .conn
                    .process_tls_records(&mut this.rx_partial[this.rx_partial_pos..]);

                match state {
                    Ok(ConnectionState::ReadTraffic(mut rt)) => {
                        while let Some(rec) = rt.next_record() {
                            let rec = match rec {
                                Ok(rec) => rec,
                                Err(err) => {
                                    return Poll::Ready(Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        err,
                                    )));
                                }
                            };
                            discard += rec.discard;
                            if !rec.payload.is_empty() {
                                this.rx_plaintext
                                    .push_back(PlaintextChunk::new(rec.payload.to_vec()));
                                got_plaintext = true;
                            }
                        }
                    }
                    Ok(ConnectionState::EncodeTlsData(mut enc)) => {
                        if let Err(err) = encode_into_vec(&mut enc, &mut this.tx_buf) {
                            return Poll::Ready(Err(err));
                        }
                    }
                    Ok(ConnectionState::TransmitTlsData(tx)) => {
                        tx.done();
                        need_tx_flush = true;
                    }
                    Ok(ConnectionState::PeerClosed | ConnectionState::Closed) => {
                        this.peer_closed = true;
                        this.rx_partial.clear();
                        this.rx_partial_pos = 0;
                        this.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
                        return Poll::Ready(Ok(()));
                    }
                    Ok(ConnectionState::WriteTraffic(_)) => {
                        this.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
                        need_socket_read = true;
                    }
                    Ok(ConnectionState::BlockedHandshake | ConnectionState::ReadEarlyData(_)) => {
                        this.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
                        need_socket_read = true;
                    }
                    Ok(_) => {
                        this.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
                        need_socket_read = true;
                    }
                    Err(err) => {
                        try_drain_alert_records(&mut this.conn, &mut this.tx_buf);
                        let _ = this.poll_flush_tx(cx);
                        return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, err)));
                    }
                }

                if discard > 0 {
                    this.rx_partial_pos =
                        (this.rx_partial_pos + discard).min(this.rx_partial.len());
                    if this.rx_partial_pos == this.rx_partial.len() {
                        this.rx_partial.clear();
                        this.rx_partial_pos = 0;
                        this.rx_partial_remainder = WireBatchRemainder::NeedsMoreSocketBytes;
                    }
                }
            } else {
                need_socket_read = true;
            }

            if need_tx_flush {
                match this.poll_flush_tx(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Ready(Ok(())) => {}
                }
            }

            if got_plaintext && this.copy_plaintext_into(out) > 0 {
                return Poll::Ready(Ok(()));
            }

            if need_socket_read {
                this.compact_rx_partial();
                let current = this.rx_partial.len();
                let target_len = (current + MAX_TLS_WIRE_RECORD_BYTES)
                    .max(out.remaining().min(TLS_UNBUF_READ_CAP) + 2048);
                if this.rx_partial.len() < target_len {
                    this.rx_partial.resize(target_len, 0);
                }
                let mut read_buf = ReadBuf::new(&mut this.rx_partial[current..]);
                match Pin::new(&mut this.io).poll_read(cx, &mut read_buf) {
                    Poll::Pending => {
                        this.rx_partial.truncate(current);
                        return Poll::Pending;
                    }
                    Poll::Ready(Err(err)) => {
                        this.rx_partial.truncate(current);
                        return Poll::Ready(Err(err));
                    }
                    Poll::Ready(Ok(())) => {
                        let n = read_buf.filled().len();
                        this.rx_partial.truncate(current + n);
                        if n == 0 {
                            if this.peer_closed {
                                return Poll::Ready(Ok(()));
                            }
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "unexpected EOF on TLS backend stream without close_notify",
                            )));
                        }
                        this.rx_partial_remainder = WireBatchRemainder::MayContainCompleteRecord;
                    }
                }
            }
        }
    }
}

impl AsyncWrite for UnbufferedTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        let this = self.get_mut();

        loop {
            if this.tx_pos < this.tx_buf.len() {
                match this.poll_flush_tx(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                    Poll::Ready(Ok(())) => {}
                }
            }

            let UnbufferedStatus { state, .. } = this.conn.process_tls_records(&mut []);
            match state {
                Ok(ConnectionState::WriteTraffic(mut wt)) => {
                    let chunk = &buf[..buf.len().min(MAX_TX_PLAINTEXT_RECORD)];
                    if let Err(err) = encrypt_into_vec(&mut wt, chunk, &mut this.tx_buf) {
                        return Poll::Ready(Err(err));
                    }
                    // Best-effort immediate write; any partial/Pending remainder
                    // stays queued in `tx_buf` for `poll_flush` or the next write.
                    match this.poll_flush_tx(cx) {
                        Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                        Poll::Ready(Ok(())) | Poll::Pending => {
                            return Poll::Ready(Ok(chunk.len()));
                        }
                    }
                }
                Ok(ConnectionState::EncodeTlsData(mut enc)) => {
                    if let Err(err) = encode_into_vec(&mut enc, &mut this.tx_buf) {
                        return Poll::Ready(Err(err));
                    }
                }
                Ok(ConnectionState::TransmitTlsData(tx)) => {
                    tx.done();
                }
                Ok(ConnectionState::ReadTraffic(mut rt)) => {
                    while let Some(rec) = rt.next_record() {
                        let rec = match rec {
                            Ok(rec) => rec,
                            Err(err) => {
                                return Poll::Ready(Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    err,
                                )));
                            }
                        };
                        if !rec.payload.is_empty() {
                            this.rx_plaintext
                                .push_back(PlaintextChunk::new(rec.payload.to_vec()));
                        }
                    }
                }
                Ok(ConnectionState::PeerClosed | ConnectionState::Closed) => {
                    this.peer_closed = true;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "cannot write to closed TLS connection",
                    )));
                }
                Ok(ConnectionState::BlockedHandshake | ConnectionState::ReadEarlyData(_)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "TLS connection is not ready for application writes",
                    )));
                }
                Ok(_) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unsupported TLS connection state during write",
                    )));
                }
                Err(err) => {
                    return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, err)));
                }
            }
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let Some(first) = bufs.iter().find(|slice| !slice.is_empty()) else {
            return Poll::Ready(Ok(0));
        };
        self.poll_write(cx, first)
    }

    fn is_write_vectored(&self) -> bool {
        false
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_flush_tx(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {}
        }
        Pin::new(&mut this.io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.poll_flush_tx(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {}
        }

        if !this.sent_close_notify {
            let UnbufferedStatus { state, .. } = this.conn.process_tls_records(&mut []);
            if let Ok(ConnectionState::WriteTraffic(mut wt)) = state {
                let _ = queue_close_notify_into_vec(&mut wt, &mut this.tx_buf);
            }
            this.sent_close_notify = true;
            match this.poll_flush_tx(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) => {}
            }
        }

        Pin::new(&mut this.io).poll_shutdown(cx)
    }
}
