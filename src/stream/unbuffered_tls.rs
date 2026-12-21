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

fn try_drain_alert_records(
    conn: &mut UnbufferedClientConnection,
    mut incoming: &mut [u8],
    tx_buf: &mut Vec<u8>,
) {
    // Only handshake errors have buffered `hs_deframer` ranges that rustls
    // expects to remain present; post-handshake callers must pass an empty
    // slice so rustls drains queued alerts without re-parsing the corrupt
    // record and hitting `debug_assert!(!self.sent_fatal_alert)`.
    let pass_incoming = conn.is_handshaking();
    for _ in 0..4 {
        let (discard, should_continue) = {
            let input: &mut [u8] = if pass_incoming {
                &mut *incoming
            } else {
                &mut []
            };
            let UnbufferedStatus { discard, state } = conn.process_tls_records(input);
            let should_continue = match state {
                Ok(ConnectionState::EncodeTlsData(mut enc)) => {
                    encode_into_vec(&mut enc, tx_buf).is_ok()
                }
                Ok(ConnectionState::TransmitTlsData(tx)) => {
                    tx.done();
                    false
                }
                _ => false,
            };
            (discard, should_continue)
        };
        if pass_incoming {
            let discard = discard.min(incoming.len());
            incoming = &mut incoming[discard..];
        }
        if !should_continue {
            break;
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
                    let discard = discard.min(rx_used);
                    try_drain_alert_records(&mut conn, &mut rx_buf[discard..rx_used], &mut tx_buf);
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
    ///
    /// `remaining_incoming` must be the unconsumed slice left in the buffer
    /// after advancing past the failing `UnbufferedStatus::discard` so rustls's
    /// handshake deframer retains valid byte spans while draining queued alerts.
    pub(crate) async fn send_pending_alert(&mut self) {
        try_drain_alert_records(&mut self.conn, &mut [], &mut self.tx_buf);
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
                        try_drain_alert_records(&mut this.conn, &mut [], &mut this.tx_buf);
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

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsAcceptor;

    const TEST_CERT_DER: &[u8] = &[
        0x30, 0x82, 0x01, 0x7f, 0x30, 0x82, 0x01, 0x25, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14,
        0x3b, 0x93, 0xbd, 0xe9, 0x0e, 0x0a, 0x66, 0x8c, 0x89, 0xa5, 0x12, 0x33, 0x8b, 0x13, 0x6b,
        0xb8, 0xc0, 0x2f, 0x71, 0xdf, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04,
        0x03, 0x02, 0x30, 0x14, 0x31, 0x12, 0x30, 0x10, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x09,
        0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x30, 0x20, 0x17, 0x0d, 0x32, 0x36,
        0x31, 0x32, 0x30, 0x34, 0x30, 0x31, 0x31, 0x37, 0x30, 0x34, 0x5a, 0x18, 0x0f, 0x32, 0x31,
        0x32, 0x36, 0x31, 0x31, 0x31, 0x30, 0x30, 0x31, 0x31, 0x37, 0x30, 0x34, 0x5a, 0x30, 0x14,
        0x31, 0x12, 0x30, 0x10, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x09, 0x6c, 0x6f, 0x63, 0x61,
        0x6c, 0x68, 0x6f, 0x73, 0x74, 0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce,
        0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42,
        0x00, 0x04, 0x06, 0x1f, 0x2b, 0xbb, 0xaa, 0xda, 0x90, 0x76, 0x00, 0xe9, 0x04, 0xe8, 0x0a,
        0xbf, 0x24, 0x65, 0xac, 0x7f, 0xef, 0x80, 0x19, 0x8e, 0x14, 0x0e, 0xe4, 0x47, 0x6e, 0x0d,
        0x9e, 0x72, 0x41, 0xb6, 0x1a, 0xc6, 0x90, 0x7c, 0x09, 0x10, 0x43, 0x72, 0x04, 0x74, 0xc5,
        0xde, 0xe0, 0x6e, 0x3e, 0xda, 0x08, 0x53, 0x8e, 0xa1, 0xc6, 0x0d, 0xeb, 0x10, 0x3b, 0x74,
        0x8d, 0x18, 0x94, 0xf4, 0xcd, 0xe6, 0xa3, 0x53, 0x30, 0x51, 0x30, 0x1d, 0x06, 0x03, 0x55,
        0x1d, 0x0e, 0x04, 0x16, 0x04, 0x14, 0x4a, 0xf5, 0xbe, 0x2b, 0x10, 0xcc, 0x5d, 0x17, 0x76,
        0xc0, 0x0b, 0xa6, 0x9c, 0xf2, 0x25, 0x5e, 0x4b, 0x40, 0x85, 0x26, 0x30, 0x1f, 0x06, 0x03,
        0x55, 0x1d, 0x23, 0x04, 0x18, 0x30, 0x16, 0x80, 0x14, 0x4a, 0xf5, 0xbe, 0x2b, 0x10, 0xcc,
        0x5d, 0x17, 0x76, 0xc0, 0x0b, 0xa6, 0x9c, 0xf2, 0x25, 0x5e, 0x4b, 0x40, 0x85, 0x26, 0x30,
        0x0f, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x05, 0x30, 0x03, 0x01, 0x01,
        0xff, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x48,
        0x00, 0x30, 0x45, 0x02, 0x20, 0x7a, 0xab, 0xdb, 0x2d, 0x83, 0x23, 0x15, 0x19, 0x0e, 0x10,
        0xbe, 0xf9, 0x1f, 0x66, 0x5d, 0x89, 0xac, 0xa7, 0x63, 0x6b, 0xb5, 0x96, 0x10, 0x2e, 0xd5,
        0x85, 0xb1, 0x15, 0xe8, 0xe4, 0xaa, 0x22, 0x02, 0x21, 0x00, 0x92, 0xf3, 0xb4, 0x92, 0x8c,
        0xd3, 0xdf, 0xa9, 0x87, 0xae, 0x78, 0x6f, 0xc5, 0x99, 0x14, 0x61, 0xb7, 0xc2, 0x7d, 0x83,
        0xbf, 0xe4, 0x75, 0x10, 0xab, 0xd5, 0x14, 0x22, 0xb9, 0xad, 0x00, 0x89,
    ];

    const TEST_KEY_DER: &[u8] = &[
        0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d,
        0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d, 0x30,
        0x6b, 0x02, 0x01, 0x01, 0x04, 0x20, 0xce, 0x64, 0x49, 0xe0, 0xe4, 0xdc, 0xba, 0xe4, 0xcd,
        0xe8, 0xed, 0xb4, 0x7e, 0x13, 0x69, 0x3c, 0xcf, 0xab, 0x50, 0x2b, 0x43, 0xd0, 0x6e, 0x52,
        0x7f, 0x3b, 0xcb, 0x07, 0xf0, 0x48, 0x54, 0xb9, 0xa1, 0x44, 0x03, 0x42, 0x00, 0x04, 0x06,
        0x1f, 0x2b, 0xbb, 0xaa, 0xda, 0x90, 0x76, 0x00, 0xe9, 0x04, 0xe8, 0x0a, 0xbf, 0x24, 0x65,
        0xac, 0x7f, 0xef, 0x80, 0x19, 0x8e, 0x14, 0x0e, 0xe4, 0x47, 0x6e, 0x0d, 0x9e, 0x72, 0x41,
        0xb6, 0x1a, 0xc6, 0x90, 0x7c, 0x09, 0x10, 0x43, 0x72, 0x04, 0x74, 0xc5, 0xde, 0xe0, 0x6e,
        0x3e, 0xda, 0x08, 0x53, 0x8e, 0xa1, 0xc6, 0x0d, 0xeb, 0x10, 0x3b, 0x74, 0x8d, 0x18, 0x94,
        0xf4, 0xcd, 0xe6,
    ];

    fn test_tls_configs() -> (
        TlsAcceptor,
        crate::tls::TlsManager,
        Arc<rustls::ClientConfig>,
    ) {
        let provider = crate::tls::TlsManager::optimized_ring_provider();
        let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .expect("server tls versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(TEST_CERT_DER)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(TEST_KEY_DER)),
            )
            .expect("server config");

        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from(TEST_CERT_DER))
            .expect("add test root");
        let strict_client_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("client tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();

        let insecure_manager = crate::tls::TlsManager::new(
            crate::tls::TlsConfig::builder()
                .enabled(true)
                .verify_cert(false)
                .build(),
        )
        .expect("insecure test tls manager");

        (
            TlsAcceptor::from(Arc::new(server_cfg)),
            insecure_manager,
            Arc::new(strict_client_cfg),
        )
    }

    #[tokio::test]
    async fn connect_rejects_untrusted_certificate_without_panicking() {
        let (acceptor, _manager, strict_client_cfg) = test_tls_configs();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let _ = acceptor.accept(tcp).await;
        });

        let tcp = TcpStream::connect(addr).await.unwrap();
        let domain = ServerName::try_from("localhost").unwrap().to_owned();
        let err = UnbufferedTlsStream::connect(tcp, strict_client_cfg, domain)
            .await
            .expect_err("cert without SAN must fail handshake cleanly");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        server_task.await.unwrap();
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        #[test]
        fn prop_plaintext_chunk_and_wire_batch_advance_preserve_exact_bytes(
            data in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..=512),
            steps in proptest::collection::vec(0usize..=128usize, 1..=20),
        ) {
            let mut chunk = PlaintextChunk::new(data.clone());
            let mut batch = WireBatch::SmallPoolScratch {
                bytes: data.clone(),
                pos: 0,
                end: data.len(),
            };
            let mut offset = 0usize;

            for step in steps {
                proptest::prop_assert_eq!(chunk.as_slice(), &data[offset..]);
                proptest::prop_assert_eq!(chunk.remaining(), data.len() - offset);
                proptest::prop_assert_eq!(chunk.is_empty(), offset == data.len());
                proptest::prop_assert_eq!(batch.remaining_len(), data.len() - offset);
                proptest::prop_assert_eq!(batch.remaining_mut(), &data[offset..]);

                chunk.advance(step);
                batch.advance(step);
                offset = (offset + step).min(data.len());
            }

            proptest::prop_assert_eq!(chunk.as_slice(), &data[offset..]);
            proptest::prop_assert_eq!(batch.remaining_mut(), &data[offset..]);
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(16))]

        #[test]
        fn prop_unbuffered_tls_stream_conserves_arbitrary_bidirectional_bytes(
            client_payload in proptest::collection::vec(proptest::prelude::any::<u8>(), 1..=24_576),
            server_payload in proptest::collection::vec(proptest::prelude::any::<u8>(), 1..=24_576),
            write_chunk in 17usize..=4096usize,
            read_chunk in 13usize..=4096usize,
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let (acceptor, tls_manager, _strict_cfg) = test_tls_configs();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();

                let expected_from_client = client_payload.clone();
                let server_reply = server_payload.clone();
                let server_task = tokio::spawn(async move {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let mut tls = acceptor.accept(tcp).await.unwrap();

                    let mut received = vec![0u8; expected_from_client.len()];
                    tls.read_exact(&mut received).await.unwrap();
                    assert_eq!(received, expected_from_client);

                    for chunk in server_reply.chunks(write_chunk) {
                        tls.write_all(chunk).await.unwrap();
                    }
                    tls.flush().await.unwrap();
                    tls.shutdown().await.unwrap();
                });

                let tcp = TcpStream::connect(addr).await.unwrap();
                let mut stream = tls_manager
                    .handshake(tcp, "localhost", "prop-tls-backend")
                    .await
                    .unwrap();

                for chunk in client_payload.chunks(write_chunk) {
                    stream.write_all(chunk).await.unwrap();
                }
                stream.flush().await.unwrap();

                let mut received = Vec::with_capacity(server_payload.len());
                let mut buf = vec![0u8; read_chunk];
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    received.extend_from_slice(&buf[..n]);
                }

                assert_eq!(received, server_payload);
                assert!(!stream.has_buffered_input());
                server_task.await.unwrap();
            });
        }
    }
}
