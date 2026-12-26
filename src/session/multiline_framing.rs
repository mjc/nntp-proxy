//! Multiline framing and ordered backend response delivery.
//!
//! Single-line boundaries belong to the protocol line framer. Callers
//! provide the request context plus bytes read from the backend, and receive
//! typed operations such as write, capture, observe, or ordered client writes.
//! If a response is incomplete, the same framer state is fed the next backend
//! buffer until it can produce a typed complete or incomplete response chunk.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::LazyLock;

use crate::protocol::single_line::{
    SingleLineFramer, StatusLineScan, parse_tracked_status, scan_status_line,
    scan_status_line_from, status_line_len,
};
use anyhow::Context;
use smallvec::SmallVec;
use tokio::io::{AsyncWrite, AsyncWriteExt};

const TERMINATOR: &[u8; 5] = b"\r\n.\r\n";
const DOT_TERMINATOR: &[u8; 3] = b".\r\n";
const TERMINATOR_TAIL_SIZE: usize = 4;
const MAX_CAPTURED_MULTILINE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

static TERMINATOR_FINDER: LazyLock<memchr::memmem::Finder<'static>> =
    LazyLock::new(|| memchr::memmem::Finder::new(TERMINATOR));

#[must_use]
pub(crate) fn cached_response_completion() -> std::io::IoSlice<'static> {
    std::io::IoSlice::new(DOT_TERMINATOR)
}

#[cfg(test)]
pub(crate) fn empty_multiline_response_fixture(status: u16) -> Vec<u8> {
    let mut response = format!("{status} 0 <test@example.com>\r\n").into_bytes();
    response.extend(DOT_TERMINATOR.iter().copied());
    response
}

#[cfg(test)]
pub(crate) fn interrupted_body_fixture() -> Vec<u8> {
    b"222 0 <first@example.com>\r\n..stuffed\r\n.\r".to_vec()
}

#[cfg(test)]
pub(crate) async fn assert_interrupted_delivery(
    reader: &mut tokio::net::TcpStream,
    written: usize,
) {
    use tokio::io::AsyncReadExt;
    let mut delivered = vec![0; written];
    reader.read_exact(&mut delivered).await.unwrap();
    assert_eq!(delivered, interrupted_body_fixture()[..written]);
}

#[cfg(test)]
pub(crate) fn framing_pipeline_fixture(case: usize, body_len: usize) -> (Vec<u8>, Vec<u8>) {
    let (request, status): (&[u8], &[u8]) = match case {
        0 => (
            b"ARTICLE <test@example.com>\r\n",
            b"220 0 <test@example.com>\r\n",
        ),
        1 => (
            b"BODY <test@example.com>\r\n",
            b"222 0 <test@example.com>\r\n",
        ),
        2 => (
            b"HEAD <test@example.com>\r\n",
            b"221 0 <test@example.com>\r\n",
        ),
        3 => {
            return (
                b"GROUP example\r\n".to_vec(),
                b"211 1 1 1 example\r\n".to_vec(),
            );
        }
        4 => {
            let count = (body_len / 4).max(1);
            let mut response = format!("211 {count} 1 {count} example\r\n").into_bytes();
            for number in 1..=count {
                response.extend_from_slice(format!("{number}\r\n").as_bytes());
            }
            response.extend_from_slice(b".\r\n");
            return (b"LISTGROUP example\r\n".to_vec(), response);
        }
        _ => panic!("unknown pipeline fixture"),
    };
    let mut response = status.to_vec();
    if case == 0 || case == 2 {
        response.extend_from_slice(b"Message-ID: <test@example.com>\r\n");
    }
    if case == 0 {
        response.extend_from_slice(b"\r\n");
    }
    if case == 2 && body_len > 0 {
        response.extend_from_slice(b"Subject: test\r\n");
    }
    for start in (0..body_len).step_by(128) {
        if case == 2 {
            response.push(b' ');
        }
        response.extend(std::iter::repeat_n(b'x', (body_len - start).min(128)));
        response.extend_from_slice(b"\r\n");
    }
    response.extend_from_slice(b".\r\n");
    (request.to_vec(), response)
}

pub(crate) const CAPABILITIES_WITHOUT_AUTHINFO_BASE_RESPONSE: &[u8] =
    b"101 Capability list:\r\nVERSION 2\r\nREADER\r\nLIST ACTIVE NEWSGROUPS\r\n.\r\n";

pub(crate) const CAPABILITIES_WITHOUT_AUTHINFO_OVER_RESPONSE: &[u8] =
    b"101 Capability list:\r\nVERSION 2\r\nREADER\r\nLIST ACTIVE NEWSGROUPS OVERVIEW.FMT\r\nOVER\r\n.\r\n";

pub(crate) const CAPABILITIES_WITHOUT_AUTHINFO_HDR_RESPONSE: &[u8] =
    b"101 Capability list:\r\nVERSION 2\r\nREADER\r\nLIST ACTIVE NEWSGROUPS HEADERS\r\nHDR\r\n.\r\n";

pub(crate) const CAPABILITIES_WITHOUT_AUTHINFO_RESPONSE: &[u8] =
    b"101 Capability list:\r\nVERSION 2\r\nREADER\r\nLIST ACTIVE NEWSGROUPS OVERVIEW.FMT HEADERS\r\nOVER\r\nHDR\r\n.\r\n";

pub(crate) const CAPABILITIES_WITH_AUTHINFO_BASE_RESPONSE: &[u8] =
    b"101 Capability list:\r\nVERSION 2\r\nREADER\r\nLIST ACTIVE NEWSGROUPS\r\nAUTHINFO USER\r\n.\r\n";

pub(crate) const CAPABILITIES_WITH_AUTHINFO_OVER_RESPONSE: &[u8] =
    b"101 Capability list:\r\nVERSION 2\r\nREADER\r\nLIST ACTIVE NEWSGROUPS OVERVIEW.FMT\r\nAUTHINFO USER\r\nOVER\r\n.\r\n";

pub(crate) const CAPABILITIES_WITH_AUTHINFO_HDR_RESPONSE: &[u8] =
    b"101 Capability list:\r\nVERSION 2\r\nREADER\r\nLIST ACTIVE NEWSGROUPS HEADERS\r\nAUTHINFO USER\r\nHDR\r\n.\r\n";

pub(crate) const CAPABILITIES_WITH_AUTHINFO_RESPONSE: &[u8] =
    b"101 Capability list:\r\nVERSION 2\r\nREADER\r\nLIST ACTIVE NEWSGROUPS OVERVIEW.FMT HEADERS\r\nAUTHINFO USER\r\nOVER\r\nHDR\r\n.\r\n";

pub(crate) const PER_COMMAND_CAPABILITIES_WITHOUT_AUTHINFO_RESPONSE: &[u8] =
    b"101 Capability list:\r\nVERSION 2\r\n.\r\n";

pub(crate) const PER_COMMAND_CAPABILITIES_WITH_AUTHINFO_RESPONSE: &[u8] =
    b"101 Capability list:\r\nVERSION 2\r\nAUTHINFO USER\r\n.\r\n";

const MAX_BACKEND_CAPABILITIES_REPLY_BYTES: usize = 64 * 1024;

use super::backend::ExtensionCaps;

/// Send `CAPABILITIES` on an idle backend stream and classify the reply.
///
/// Only definitive responses (`101` capability lists and permanent
/// `500`/`501`/`503` rejections) are cached on `provider`. Transient replies
/// such as `200`, `4xx`, or `502` leave the cache unset and conservatively
/// return [`ExtensionCaps::NONE`] for the current response.
pub(crate) async fn probe_backend_extension_caps_on_stream_with_metrics<BR, BW>(
    backend_read: &mut BR,
    backend_write: &mut BW,
    pool: &crate::pool::BufferPool,
    provider: Option<&crate::pool::DeadpoolConnectionProvider>,
    metrics: Option<(&crate::metrics::MetricsCollector, crate::types::BackendId)>,
) -> anyhow::Result<ExtensionCaps>
where
    BR: tokio::io::AsyncRead + Unpin,
    BW: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;

    const PROBE_CMD: &[u8] = b"CAPABILITIES\r\n";

    let write_deadline = tokio::time::Instant::now() + crate::constants::timeout::BACKEND_READ;
    let write_result = tokio::time::timeout_at(write_deadline, async {
        match crate::session::response_transfer::write_all_counting(backend_write, PROBE_CMD).await
        {
            Ok(written) => match backend_write.flush().await {
                Ok(()) => Ok(written),
                Err(err) => Err((written, anyhow::Error::from(err))),
            },
            Err((written, err)) => Err((written, anyhow::Error::from(err))),
        }
    })
    .await;
    let bytes_sent = match write_result {
        Ok(Ok(written)) => written as u64,
        Ok(Err((written, err))) => {
            if let Some((collector, backend_id)) = metrics
                && written > 0
            {
                collector.record_backend_transfer_bytes(backend_id, written as u64, 0);
            }
            if let Some(provider) = provider {
                provider.record_extension_caps_transient_failure();
            }
            return Err(err);
        }
        Err(_) => {
            if let Some(provider) = provider {
                provider.record_extension_caps_transient_failure();
            }
            return Err(
                anyhow::Error::new(crate::session::multiline_framing::StatusLineTimeout {
                    buffered_bytes: 0,
                    timeout: crate::constants::timeout::BACKEND_READ,
                })
                .context("backend timed out writing CAPABILITIES probe"),
            );
        }
    };

    if let Some((collector, backend_id)) = metrics {
        collector.record_command(backend_id);
    }

    let mut bytes_read = 0u64;
    let outcome = crate::session::multiline_framing::read_backend_capabilities_reply_counting(
        backend_read,
        pool,
        &mut bytes_read,
    )
    .await;
    if let Some((collector, backend_id)) = metrics {
        collector.record_backend_transfer_bytes(backend_id, bytes_sent, bytes_read);
    }
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(err) => {
            if let Some(provider) = provider {
                provider.record_extension_caps_transient_failure();
            }
            return Err(err);
        }
    };

    match outcome {
        BackendCapabilitiesProbeOutcome::Definitive { over, hdr } => {
            let caps = ExtensionCaps { over, hdr };
            if let Some(provider) = provider {
                provider.cache_extension_caps(caps);
            }
            Ok(caps)
        }
        BackendCapabilitiesProbeOutcome::Transient => {
            if let Some(provider) = provider {
                provider.record_extension_caps_transient_failure();
            }
            Ok(ExtensionCaps::NONE)
        }
    }
}

/// Outcome of probing an upstream backend with `CAPABILITIES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BackendCapabilitiesProbeOutcome {
    /// Backend returned a definitive `101` capability list or permanent `500`/`501`/`503`.
    Definitive { over: bool, hdr: bool },
    /// Backend returned a complete non-definitive single-line reply (e.g. `200`, `4xx`, `502`).
    /// Stream remains synchronized, but the outcome must not be permanently cached.
    Transient,
}

/// Parse `OVER` / `HDR` capability labels (case-insensitive) from a complete
/// `101` NNTP `CAPABILITIES` response.
#[must_use]
pub(crate) fn parse_backend_capabilities_extensions(response: &[u8]) -> Option<(bool, bool)> {
    if crate::protocol::StatusCode::parse(response) != Some(crate::protocol::StatusCode::new(101)) {
        return None;
    }
    let body_start = status_line_len(response)?;
    let mut rest = complete_multiline_payload_body(&response[body_start..])?;
    let mut over = false;
    let mut hdr = false;
    while !rest.is_empty() {
        let line_end = status_line_len(rest)?;
        let line = crate::protocol::single_line::line_content(&rest[..line_end])?;
        rest = &rest[line_end..];
        let label = line.split(u8::is_ascii_whitespace).next()?;
        over |= label.eq_ignore_ascii_case(b"OVER");
        hdr |= label.eq_ignore_ascii_case(b"HDR");
    }
    Some((over, hdr))
}

fn classify_capabilities_status_line(
    status: crate::protocol::StatusCode,
    status_line_end: usize,
    total_len: usize,
) -> anyhow::Result<BackendCapabilitiesProbeOutcome> {
    if status_line_end != total_len {
        anyhow::bail!("unexpected trailing bytes after non-101 CAPABILITIES reply");
    }
    match status.as_u16() {
        _ if status.is_session_fatal() => Err(anyhow::Error::new(
            crate::session::session_error::SessionFatalStatusError { status },
        )
        .context("CAPABILITIES probe rejected")),
        500 | 501 | 503 => Ok(BackendCapabilitiesProbeOutcome::Definitive {
            over: false,
            hdr: false,
        }),
        _ => Ok(BackendCapabilitiesProbeOutcome::Transient),
    }
}

/// Read a complete response to an already-sent upstream `CAPABILITIES` command
/// using the module's multiline framer and status parser.
///
/// Single-read replies borrow directly from the pooled read buffer with zero
/// heap allocation; `acc` is allocated only if the reply spans multiple reads.
#[cfg(test)]
pub(crate) async fn read_backend_capabilities_reply<BR>(
    backend_read: &mut BR,
    pool: &crate::pool::BufferPool,
) -> anyhow::Result<BackendCapabilitiesProbeOutcome>
where
    BR: tokio::io::AsyncRead + Unpin,
{
    let mut bytes_read = 0u64;
    read_backend_capabilities_reply_counting(backend_read, pool, &mut bytes_read).await
}

pub(crate) async fn read_backend_capabilities_reply_counting<BR>(
    backend_read: &mut BR,
    pool: &crate::pool::BufferPool,
    bytes_read: &mut u64,
) -> anyhow::Result<BackendCapabilitiesProbeOutcome>
where
    BR: tokio::io::AsyncRead + Unpin,
{
    let deadline = tokio::time::Instant::now() + crate::constants::timeout::BACKEND_READ;
    let mut read_buf = pool.acquire();
    let mut acc: Vec<u8> = Vec::new();
    let mut framer: Option<MultilineFramer> = None;

    let read = read_backend(
        backend_read,
        BackendInput::Packet(&mut read_buf),
        |chunk, _| {
            let n = chunk.len();
            *bytes_read = bytes_read.saturating_add(n as u64);
            if acc.len().saturating_add(n) > MAX_BACKEND_CAPABILITIES_REPLY_BYTES {
                anyhow::bail!(
                    "backend CAPABILITIES reply exceeded {MAX_BACKEND_CAPABILITIES_REPLY_BYTES} bytes"
                );
            }

            let scanned = acc.len();
            let buf = if acc.is_empty() {
                chunk
            } else {
                acc.extend_from_slice(chunk);
                acc.as_slice()
            };

            let progress = if let Some(active) = &mut framer {
                active.split_chunk(chunk, PackedPendingBytesPolicy::Reject)
            } else {
                match scan_status_line_from(buf, scanned) {
                    StatusLineScan::Invalid => anyhow::bail!("invalid CAPABILITIES status line"),
                    StatusLineScan::Incomplete => Ok(ChunkProgress::Incomplete),
                    StatusLineScan::Complete(end) => {
                        let status = crate::protocol::StatusCode::parse(buf).ok_or_else(|| {
                            anyhow::anyhow!("invalid status code in backend CAPABILITIES reply")
                        })?;
                        if status.as_u16() != crate::protocol::codes::CAPABILITY_LIST {
                            return classify_capabilities_status_line(status, end, buf.len())
                                .map(Some);
                        }
                        framer
                            .insert(MultilineFramer::default())
                            .split_chunk(buf, PackedPendingBytesPolicy::Reject)
                    }
                }
            };
            match progress {
                Ok(ChunkProgress::Complete(_)) => {
                    let (over, hdr) = parse_backend_capabilities_extensions(buf)
                        .ok_or_else(|| anyhow::anyhow!("malformed 101 CAPABILITIES body"))?;
                    return Ok(Some(BackendCapabilitiesProbeOutcome::Definitive {
                        over,
                        hdr,
                    }));
                }
                Ok(ChunkProgress::Incomplete) => {
                    if acc.is_empty() {
                        acc.reserve(chunk.len().max(1024));
                        acc.extend_from_slice(chunk);
                    }
                }
                Err(err) => anyhow::bail!("invalid trailing bytes in CAPABILITIES reply: {err:?}"),
            }
            Ok(None)
        },
    );
    await_with_deadline(deadline, read)
        .await
        .map_err(|_| {
            anyhow::Error::new(StatusLineTimeout {
                buffered_bytes: acc.len(),
                timeout: crate::constants::timeout::BACKEND_READ,
            })
            .context("backend timed out replying to CAPABILITIES probe")
        })??
        .context("backend closed connection during CAPABILITIES probe")
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BodyTransferTiming {
    upstream_body_read_wait: std::time::Duration,
    client_write_wait: std::time::Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BodyReadProgress {
    active_read_wait_in_window: std::time::Duration,
    bytes_in_window: u64,
}

/// Poll `fut` once immediately before arming a `tokio::time::Sleep` timer so
/// reads backed by already-buffered socket bytes avoid timer-wheel churn while
/// preserving exact deadline semantics whenever the I/O parks.
async fn await_with_deadline<F: std::future::Future>(
    deadline: tokio::time::Instant,
    fut: F,
) -> Result<F::Output, tokio::time::error::Elapsed> {
    tokio::pin!(fut);
    if let std::task::Poll::Ready(output) = futures::poll!(&mut fut) {
        return Ok(output);
    }
    tokio::time::timeout_at(deadline, fut).await
}

impl BodyReadProgress {
    fn stalled_error(message: String) -> crate::session::response_transfer::ResponseTransferError {
        crate::session::response_transfer::ResponseTransferError::Io(anyhow::Error::from(
            std::io::Error::new(std::io::ErrorKind::TimedOut, message),
        ))
    }

    async fn read_with_timeout<F, T, E>(
        &mut self,
        #[cfg(test)] timing: &mut BodyTransferTiming,
        fut: F,
        backend_id: crate::types::BackendId,
        bytes_received: u64,
    ) -> Result<T, crate::session::response_transfer::ResponseTransferError>
    where
        F: std::future::Future<Output = Result<T, E>>,
        anyhow::Error: From<E>,
    {
        tokio::pin!(fut);
        // Fast path: when bytes are already buffered in userspace or the socket
        // receive queue, complete without reading the clock or arming a timer.
        if let std::task::Poll::Ready(ready) = futures::poll!(&mut fut) {
            return ready.map_err(|error| {
                crate::session::response_transfer::ResponseTransferError::Io(
                    anyhow::Error::from(error).context("Failed to read remaining response body"),
                )
            });
        }

        let window = crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW;
        let remaining = window.saturating_sub(self.active_read_wait_in_window);
        let started = tokio::time::Instant::now();
        let timed = tokio::time::timeout_at(started + remaining, fut).await;
        let elapsed = started.elapsed();
        #[cfg(test)]
        {
            timing.upstream_body_read_wait += elapsed;
        }
        self.active_read_wait_in_window += elapsed;

        match timed {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(
                crate::session::response_transfer::ResponseTransferError::Io(
                    anyhow::Error::from(error).context("Failed to read remaining response body"),
                ),
            ),
            Err(_) => {
                tracing::debug!(
                    backend = backend_id.as_index(),
                    bytes_received,
                    window_bytes = self.bytes_in_window,
                    ?window,
                    "Backend stalled during buffered body read"
                );
                Err(Self::stalled_error(format!(
                    "Backend stalled reading response body after {window:?} ({} bytes in window)",
                    self.bytes_in_window
                )))
            }
        }
    }

    fn record_chunk_progress(
        &mut self,
        read_bytes: usize,
        completed: bool,
        backend_id: crate::types::BackendId,
        bytes_received: u64,
    ) -> Result<(), crate::session::response_transfer::ResponseTransferError> {
        self.bytes_in_window += read_bytes as u64;
        if self.bytes_in_window >= crate::constants::timeout::BACKEND_BODY_MIN_PROGRESS_BYTES {
            self.active_read_wait_in_window = std::time::Duration::ZERO;
            self.bytes_in_window = 0;
            return Ok(());
        }
        let window = crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW;
        if !completed && self.active_read_wait_in_window >= window {
            tracing::debug!(
                backend = backend_id.as_index(),
                bytes_received,
                window_bytes = self.bytes_in_window,
                ?window,
                "Backend trickled below minimum body-read progress threshold"
            );
            return Err(Self::stalled_error(format!(
                "Backend trickled {} bytes in {window:?} (minimum {} bytes)",
                self.bytes_in_window,
                crate::constants::timeout::BACKEND_BODY_MIN_PROGRESS_BYTES,
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ResponseWriteStats {
    chunk_count: usize,
    bytes_written: usize,
    tiny_chunks: usize,
    tiny_chunk_bytes: usize,
    small_chunks: usize,
    small_chunk_bytes: usize,
    #[cfg(test)]
    timing: BodyTransferTiming,
}

impl ResponseWriteStats {
    fn add_chunk(&mut self, bytes: usize) {
        let (tiny_chunks, tiny_chunk_bytes, small_chunks, small_chunk_bytes) =
            crate::pool::buffer::classify_response_write_chunk(bytes);
        self.chunk_count += 1;
        self.bytes_written += bytes;
        self.tiny_chunks += tiny_chunks;
        self.tiny_chunk_bytes += tiny_chunk_bytes;
        self.small_chunks += small_chunks;
        self.small_chunk_bytes += small_chunk_bytes;
    }

    fn record(self) {
        crate::pool::buffer::record_response_write_metrics_internal(
            self.chunk_count,
            self.bytes_written,
            self.tiny_chunks,
            self.tiny_chunk_bytes,
            self.small_chunks,
            self.small_chunk_bytes,
        );
    }

    const fn bytes_written_u64(self) -> u64 {
        self.bytes_written as u64
    }
}

impl std::ops::AddAssign for ResponseWriteStats {
    fn add_assign(&mut self, rhs: Self) {
        self.chunk_count += rhs.chunk_count;
        self.bytes_written += rhs.bytes_written;
        self.tiny_chunks += rhs.tiny_chunks;
        self.tiny_chunk_bytes += rhs.tiny_chunk_bytes;
        self.small_chunks += rhs.small_chunks;
        self.small_chunk_bytes += rhs.small_chunk_bytes;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackedPendingBytesPolicy {
    Reject,
    Allow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CompleteMultilinePayloadSplit {
    body: Range<usize>,
    terminator: Range<usize>,
}

impl CompleteMultilinePayloadSplit {
    #[must_use]
    const fn new(body: Range<usize>, terminator: Range<usize>) -> Self {
        Self { body, terminator }
    }

    #[must_use]
    fn body(&self) -> Range<usize> {
        self.body.clone()
    }

    #[must_use]
    #[cfg(test)]
    fn terminator(&self) -> Range<usize> {
        self.terminator.clone()
    }
}

/// Complete response window in the current backend buffer.
///
/// The ranges remain private to this module so callers cannot make their own
/// response-boundary decisions after framing.
#[derive(Debug, PartialEq, Eq)]
struct CompleteResponseWindow {
    response: Range<usize>,
    next_response_input: Range<usize>,
}

impl CompleteResponseWindow {
    async fn write_from<W>(
        &mut self,
        writer: &mut W,
        io_buffer: &mut crate::pool::PooledBuffer,
        conn: &mut crate::stream::ConnectionStream,
        pool: &crate::pool::BufferPool,
        progress: &mut crate::session::response_transfer::TransferProgress,
    ) -> Result<ResponseWriteStats, crate::session::response_transfer::ResponseTransferError>
    where
        W: AsyncWrite + Unpin,
    {
        let chunk = &io_buffer[self.response.clone()];
        let result = crate::session::response_transfer::write_all_counting(writer, chunk).await;
        let written = match &result {
            Ok(written) | Err((written, _)) => *written,
        };
        progress.add_client_written(written as u64);
        let cleanup = self.finish(io_buffer, conn, pool, None);
        if let Err((_, error)) = result {
            return Err(
                crate::session::response_transfer::ResponseTransferError::from_client_write_after_cleanup(
                    error, cleanup,
                ),
            );
        }
        cleanup?;
        let mut stats = ResponseWriteStats::default();
        stats.add_chunk(written);
        Ok(stats)
    }

    fn push_isolated_buffer_to(
        &self,
        response: &mut crate::pool::ChunkedResponse,
        pool: &crate::pool::BufferPool,
        buffer: &mut crate::pool::PooledBuffer,
    ) {
        push_response_slice_or_move_buffer(self.response.clone(), buffer, response, pool);
    }

    /// The next reply owns a shared read buffer, even on a failed client
    /// write. Only an explicit capture needs a copy of the current reply.
    fn finish(
        &mut self,
        buffer: &mut crate::pool::PooledBuffer,
        conn: &mut crate::stream::ConnectionStream,
        pool: &crate::pool::BufferPool,
        capture: Option<&mut crate::pool::ChunkedResponse>,
    ) -> Result<(), crate::session::response_transfer::ResponseTransferError> {
        if self.next_response_input.is_empty() {
            if let Some(response) = capture {
                self.push_isolated_buffer_to(response, pool, buffer);
            }
            return Ok(());
        }
        if let Some(response) = capture {
            response.extend_from_slice(pool, &buffer[self.response.clone()]);
        }
        let input = std::mem::replace(buffer, pool.acquire());
        conn.queue_pooled_pending_bytes_first(input, std::mem::take(&mut self.next_response_input))
            .map_err(crate::session::response_transfer::ResponseTransferError::Io)
    }
}

/// The pool accepts this private-constructor proof for reads and completion.
/// No public operation returns it or passes it to a caller-supplied callback.
pub(crate) struct FramerAccess(());

pub(crate) trait StatefulBackendRead: tokio::io::AsyncRead + Unpin {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&tokio::net::TcpStream> {
        None
    }
}

impl StatefulBackendRead for tokio::net::tcp::ReadHalf<'_> {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&tokio::net::TcpStream> {
        Some(self.as_ref())
    }
}

impl StatefulBackendRead for tokio::net::tcp::OwnedReadHalf {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&tokio::net::TcpStream> {
        Some(self.as_ref())
    }
}

impl StatefulBackendRead for tokio::net::TcpStream {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&tokio::net::TcpStream> {
        Some(self)
    }
}

impl<T: tokio::io::AsyncRead> StatefulBackendRead for tokio::io::ReadHalf<T> {}

#[cfg(test)]
impl<T: StatefulBackendRead> StatefulBackendRead for &mut T {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&tokio::net::TcpStream> {
        (**self).as_plain_tcp()
    }
}

/// Split before crossing into the session loop. Keep both TCP halves opaque:
/// even a write half could otherwise expose the entire socket via AsRef.
pub(crate) enum BurstTransport<'a, Plain, Buffered> {
    Plain(StatefulReader<tokio::net::tcp::ReadHalf<'a>>, Plain),
    Buffered(
        StatefulReader<tokio::io::ReadHalf<&'a mut crate::stream::ConnectionStream>>,
        Buffered,
    ),
}

pub(crate) fn split_backend(
    session: &mut crate::pool::StatefulConnectionSession,
) -> BurstTransport<'_, impl AsyncWrite + Unpin, impl AsyncWrite + Unpin> {
    let stream = session.framing_stream(FramerAccess(()));
    if !stream.has_pending_bytes() && stream.as_tcp_stream().is_some() {
        let (reader, writer) = stream.as_tcp_stream_mut().unwrap().split();
        BurstTransport::Plain(StatefulReader(reader), writer)
    } else {
        let (reader, writer) = tokio::io::split(stream);
        BurstTransport::Buffered(StatefulReader(reader), writer)
    }
}

pub(crate) struct StatefulReader<R>(R);
pub(crate) struct StatefulPacket(crate::pool::PooledBuffer);

pub(crate) struct StatefulDelivery {
    pub(crate) backend_chunks: SmallVec<[(u64, bool); 4]>,
    pub(crate) local_reply_bytes: u64,
    pub(crate) flushed_local_replies: usize,
}

pub(crate) struct StatefulDeliveryError {
    pub(crate) local_reply_bytes: u64,
    pub(crate) error: std::io::Error,
}

async fn deliver_ordered_backend_bytes(
    bytes: &[u8],
    state: &mut super::state::SessionLoopState,
    writer: &mut impl super::shared_client_writer::StatefulClientWrite,
) -> Result<StatefulDelivery, StatefulDeliveryError> {
    use tokio::io::AsyncWriteExt;

    let writes = state
        .backend_response_order(FramerAccess(()))
        .client_writes_for_backend_read(bytes);
    // Match reply-tally advancement synchronously (excluding unsolicited
    // bytes dropped by BackendResponseOrder) so failed client writes never
    // commit article counts with zero backend bytes received.
    let backend_bytes_read = writes.iter().fold(0u64, |acc, write| match write {
        OrderedClientWrite::Backend { bytes, .. } => acc.saturating_add(bytes.len() as u64),
        OrderedClientWrite::Local(_) => acc,
    });
    state.add_backend_bytes_read(super::response_transfer::BackendBytesRead::new(
        backend_bytes_read,
    ));
    let mut io_slices: SmallVec<[std::io::IoSlice<'_>; 32]> = writes
        .iter()
        .map(|write| std::io::IoSlice::new(write.as_ref()))
        .collect();
    let write_result = crate::io_util::write_all_vectored_counting(writer, &mut io_slices).await;
    drop(io_slices);
    match write_result {
        Ok(_) => {
            let mut backend_chunks = SmallVec::new();
            for write in &writes {
                if let OrderedClientWrite::Backend { bytes, completed } = *write {
                    let len = bytes.len() as u64;
                    state.add_client_backend_bytes(
                        super::response_transfer::ClientBytesWritten::new(len),
                    );
                    backend_chunks.push((len, completed));
                }
            }
            if let Err(error) = writer.flush().await {
                return Err(StatefulDeliveryError {
                    local_reply_bytes: 0,
                    error,
                });
            }
            let mut local_reply_bytes = 0u64;
            let mut flushed_local_replies = 0usize;
            for write in writes {
                if let OrderedClientWrite::Local(bytes) = write {
                    local_reply_bytes = local_reply_bytes.saturating_add(bytes.len() as u64);
                    flushed_local_replies += 1;
                }
            }
            Ok(StatefulDelivery {
                backend_chunks,
                local_reply_bytes,
                flushed_local_replies,
            })
        }
        Err((mut remaining, error)) => {
            let mut local_reply_bytes = 0u64;
            for write in writes {
                if remaining == 0 {
                    break;
                }
                match write {
                    OrderedClientWrite::Local(bytes) => {
                        let taken = remaining.min(bytes.len());
                        local_reply_bytes = local_reply_bytes.saturating_add(taken as u64);
                        remaining -= taken;
                    }
                    OrderedClientWrite::Backend { bytes, .. } => {
                        let taken = remaining.min(bytes.len());
                        state.add_client_backend_bytes(
                            super::response_transfer::ClientBytesWritten::new(taken as u64),
                        );
                        remaining -= taken;
                    }
                }
            }
            Err(StatefulDeliveryError {
                local_reply_bytes,
                error,
            })
        }
    }
}

impl StatefulPacket {
    pub(super) async fn deliver(
        self,
        state: &mut super::state::SessionLoopState,
        writer: &mut impl super::shared_client_writer::StatefulClientWrite,
    ) -> Result<StatefulDelivery, StatefulDeliveryError> {
        deliver_ordered_backend_bytes(&self.0, state, writer).await
    }
}

impl<R: StatefulBackendRead> StatefulReader<R> {
    #[cfg(test)]
    pub(crate) fn for_test(reader: R) -> Self {
        Self(reader)
    }

    pub(crate) async fn packet(
        &mut self,
        pool: &crate::pool::BufferPool,
    ) -> anyhow::Result<Option<StatefulPacket>> {
        let mut buffer = pool.acquire();
        let n = read_backend_packet(&mut self.0, &mut buffer).await?;
        Ok((n != 0).then_some(StatefulPacket(buffer)))
    }

    pub(crate) async fn probe(
        &mut self,
        writer: &mut (impl AsyncWrite + Unpin),
        pool: &crate::pool::BufferPool,
        provider: Option<&crate::pool::DeadpoolConnectionProvider>,
        metrics: Option<(&crate::metrics::MetricsCollector, crate::types::BackendId)>,
    ) -> anyhow::Result<super::backend::ExtensionCaps> {
        probe_backend_extension_caps_on_stream_with_metrics(
            &mut self.0,
            writer,
            pool,
            provider,
            metrics,
        )
        .await
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn can_splice(&self) -> bool {
        self.0.as_plain_tcp().is_some()
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn readable(&mut self) -> std::io::Result<()> {
        self.0
            .as_plain_tcp()
            .expect("plain backend selected")
            .readable()
            .await
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn splice_into(&self, pipe: &mut StatefulSplice) -> std::io::Result<usize> {
        pipe.pipe.try_splice_from_tcp(
            self.0.as_plain_tcp().expect("plain backend selected"),
            pipe.scan_buf.read_limit(),
        )
    }
}

/// Neither the pipe nor its scan buffer may escape to a separate reader.
#[cfg(target_os = "linux")]
pub(crate) struct StatefulSplice {
    pipe: crate::stream::SplicePipePair,
    scan_buf: crate::pool::PooledBuffer,
    buffered: bool,
}

#[cfg(target_os = "linux")]
pub(crate) enum StatefulSpliceDrainError {
    Read(std::io::Error),
    Write(StatefulDeliveryError),
}

#[cfg(target_os = "linux")]
impl StatefulSplice {
    pub(crate) fn acquire(pool: &crate::pool::BufferPool) -> Option<Self> {
        Some(Self {
            pipe: pool.acquire_splice_pipe()?,
            scan_buf: pool.acquire(),
            buffered: false,
        })
    }

    pub(crate) fn release(self, pool: &crate::pool::BufferPool) {
        pool.release_splice_pipe(self.pipe);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pipe.is_empty()
    }

    pub(crate) fn tee(&mut self) -> std::io::Result<(usize, SpliceScan<'_>)> {
        let n = self.scan_buf.tee_from_pipe(&mut self.pipe)?;
        Ok((n, SpliceScan(self)))
    }

    fn drain(&mut self) -> std::io::Result<usize> {
        self.scan_buf.read_from_splice_pipe(&mut self.pipe)
    }

    pub(super) async fn drain_and_deliver(
        &mut self,
        state: &mut super::state::SessionLoopState,
        writer: &mut impl super::shared_client_writer::StatefulClientWrite,
    ) -> Result<Option<(usize, StatefulDelivery)>, StatefulSpliceDrainError> {
        let got = self.drain().map_err(StatefulSpliceDrainError::Read)?;
        if got == 0 {
            return Ok(None);
        }
        match deliver_ordered_backend_bytes(&self.scan_buf, state, writer).await {
            Ok(delivery) => Ok(Some((got, delivery))),
            Err(error) => Err(StatefulSpliceDrainError::Write(error)),
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) struct SpliceScan<'a>(&'a mut StatefulSplice);

#[cfg(target_os = "linux")]
impl<'a> SpliceScan<'a> {
    pub(crate) fn ordered(self, state: &mut super::state::SessionLoopState) -> SplicedWrites<'a> {
        let StatefulSplice {
            pipe,
            scan_buf,
            buffered,
        } = self.0;
        let writes = state
            .backend_response_order(FramerAccess(()))
            .client_writes_for_backend_read(scan_buf)
            .into_iter();
        SplicedWrites {
            pipe,
            buffered,
            writes,
        }
    }
}

/// Only the ordered plan for this exact pipe can authorize a transfer.
/// The caller supplies neither a length nor an offset.
#[cfg(target_os = "linux")]
pub(crate) struct SplicedWrites<'a> {
    pipe: &'a mut crate::stream::SplicePipePair,
    buffered: &'a mut bool,
    writes: smallvec::IntoIter<[OrderedClientWrite<'a>; 4]>,
}

#[cfg(target_os = "linux")]
pub(crate) enum SpliceProgress {
    Local(usize),
    Backend {
        written: usize,
        completed: bool,
        buffered: bool,
    },
}

#[cfg(target_os = "linux")]
impl SplicedWrites<'_> {
    pub(super) async fn send_next(
        &mut self,
        writer: &mut impl super::shared_client_writer::StatefulClientWrite,
        pool: &crate::pool::BufferPool,
    ) -> Option<Result<SpliceProgress, (SpliceProgress, std::io::Error)>> {
        use super::response_transfer::write_all_counting;
        let (bytes, completed) = match self.writes.next()? {
            OrderedClientWrite::Local(bytes) => {
                return Some(
                    write_all_counting(writer, bytes)
                        .await
                        .map(SpliceProgress::Local)
                        .map_err(|(n, err)| (SpliceProgress::Local(n), err)),
                );
            }
            OrderedClientWrite::Backend { bytes, completed } => (bytes, completed),
        };
        let progress = |written, buffered| SpliceProgress::Backend {
            written,
            completed,
            buffered,
        };
        let pipe = &mut *self.pipe;
        let mut sent = 0;
        if !*self.buffered {
            let target = writer.as_plain_tcp().expect("plain TCP client selected");
            let before = pipe.buffered();
            match pipe.splice_to_tcp(target.0, bytes.len()).await {
                Ok(n) => return Some(Ok(progress(n, false))),
                Err(err) => {
                    sent = before.saturating_sub(pipe.buffered()).min(bytes.len());
                    if !crate::stream::is_splice_syscall_unsupported(&err) {
                        return Some(Err((progress(sent, false), err)));
                    }
                    pool.mark_splice_unsupported();
                    *self.buffered = true;
                }
            }
        }
        // A failed splice may already have sent a prefix. Write only the
        // unsent suffix and retire exactly those bytes from the pipe.
        let rest = &bytes[sent..];
        if let Err((n, err)) = write_all_counting(writer, rest).await {
            return Some(Err((progress(sent + n, true), err)));
        }
        let delivered = progress(bytes.len(), true);
        Some(match pipe.discard_from_p1(rest.len()) {
            Ok(()) => Ok(delivered),
            Err(err) => Err((delivered, err)),
        })
    }
}

pub(crate) async fn probe_extensions(
    conn: &mut crate::pool::ConnectionGuard,
    pool: &crate::pool::BufferPool,
    provider: &crate::pool::DeadpoolConnectionProvider,
    metrics: &crate::metrics::MetricsCollector,
    backend_id: crate::types::BackendId,
) -> anyhow::Result<super::backend::ExtensionCaps> {
    let caps = {
        let (mut reader, mut writer) = tokio::io::split(conn.framing_stream(FramerAccess(())));
        probe_backend_extension_caps_on_stream_with_metrics(
            &mut reader,
            &mut writer,
            pool,
            Some(provider),
            Some((metrics, backend_id)),
        )
        .await?
    };
    conn.finish_frame(FramerAccess(()));
    Ok(caps)
}

/// Pipeline scheduling may race input against more writes but cannot inspect
/// a partial status, drop unread bytes while keeping the connection, or bind
/// another connection to these bytes.
pub(crate) struct PipelineWindow {
    conn: crate::pool::ConnectionGuard,
    buffer: crate::pool::PooledBuffer,
}

impl PipelineWindow {
    pub(crate) fn queued(
        mut conn: crate::pool::ConnectionGuard,
        pool: &crate::pool::BufferPool,
    ) -> Self {
        let buffer =
            take_queued_input_or_acquire_empty(conn.framing_stream(FramerAccess(())), pool);
        Self { conn, buffer }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub(crate) fn writer(&mut self) -> impl AsyncWrite + Unpin + '_ {
        self.conn.writer()
    }

    pub(crate) async fn wait(&mut self) -> std::io::Result<usize> {
        if !self.is_empty() {
            return Ok(self.buffer.len());
        }
        read_backend_packet(self.conn.framing_stream(FramerAccess(())), &mut self.buffer).await
    }

    pub(crate) async fn classify<'p>(
        self,
        request: &crate::protocol::RequestContext,
        pool: &'p crate::pool::BufferPool,
        backend_id: crate::types::BackendId,
        deadline: StatusLineDeadline,
    ) -> Result<BackendResponseExchange<'p>, Box<(crate::pool::ConnectionGuard, anyhow::Error)>>
    {
        BackendResponseExchange::read(self.conn, request, self.buffer, pool, backend_id, deadline)
            .await
    }

    pub(crate) fn fail_client(self) {
        self.conn.fail_client();
    }

    pub(crate) fn fail_backend(self) {
        self.conn.fail_backend();
    }
}

/// Reuse the framer-owned packed suffix, or acquire an empty read buffer.
fn take_queued_input_or_acquire_empty(
    conn: &mut crate::stream::ConnectionStream,
    pool: &crate::pool::BufferPool,
) -> crate::pool::PooledBuffer {
    let Some((mut buffer, range)) = conn.take_leading_pooled_pending_input() else {
        return pool.acquire();
    };
    buffer.expose_initialized_range_without_copying(range);
    buffer
}

/// Typed timeout error returned when a backend fails to deliver a complete
/// NNTP status line before its active [`StatusLineDeadline`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StatusLineTimeout {
    pub(crate) buffered_bytes: usize,
    pub(crate) timeout: std::time::Duration,
}

impl std::fmt::Display for StatusLineTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Backend timed out reading status line after {:?} ({} bytes buffered)",
            self.timeout, self.buffered_bytes
        )
    }
}

impl std::error::Error for StatusLineTimeout {}

/// Shared deadline for receiving a complete backend NNTP status line.
///
/// Lazily armed to `now + BACKEND_READ` on the first blocking socket wait when
/// constructed via [`Self::default_backend_read`], or clamped to an outer
/// request deadline via [`Self::from_now_within`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StatusLineDeadline {
    deadline: Option<tokio::time::Instant>,
    timeout: Option<std::time::Duration>,
    outer_deadline_is_limit: bool,
}

impl StatusLineDeadline {
    /// Start unarmed; the first blocking status-line read pins `now + BACKEND_READ`.
    pub(crate) const fn default_backend_read() -> Self {
        Self {
            deadline: None,
            timeout: None,
            outer_deadline_is_limit: false,
        }
    }

    /// Pin a deadline at `min(now + BACKEND_READ, outer_deadline)`, or remain
    /// lazily unarmed when `outer_deadline` is `None`.
    pub(crate) fn from_now_within(outer_deadline: Option<tokio::time::Instant>) -> Self {
        let Some(outer) = outer_deadline else {
            return Self::default_backend_read();
        };
        let now = tokio::time::Instant::now();
        let backend_deadline = now + crate::constants::timeout::BACKEND_READ;
        let outer_deadline_is_limit = outer <= backend_deadline;
        let deadline = backend_deadline.min(outer);
        Self {
            deadline: Some(deadline),
            timeout: Some(deadline.saturating_duration_since(now)),
            outer_deadline_is_limit,
        }
    }

    /// Return the pinned deadline, arming it to `now + BACKEND_READ` on first use.
    pub(crate) fn resolve(&mut self) -> tokio::time::Instant {
        if let Some(deadline) = self.deadline {
            return deadline;
        }
        let now = tokio::time::Instant::now();
        let deadline = now + crate::constants::timeout::BACKEND_READ;
        self.deadline = Some(deadline);
        self.timeout = Some(crate::constants::timeout::BACKEND_READ);
        deadline
    }

    /// Return the clamped timeout duration associated with this deadline.
    pub(crate) fn effective_timeout(&self) -> std::time::Duration {
        self.timeout
            .unwrap_or(crate::constants::timeout::BACKEND_READ)
    }

    pub(crate) const fn is_limited_by_outer_deadline(&self) -> bool {
        self.outer_deadline_is_limit
    }
}

/// Setup borrows caller scratch. A fragmented status retains its prefix, whereas
/// a streaming consumer has already disposed of the preceding packet.
enum BackendInput<'a> {
    Scratch(&'a mut [u8]),
    Prefix(&'a mut crate::pool::PooledBuffer),
    Packet(&'a mut crate::pool::PooledBuffer),
}

/// Consume each window before fetching another. None from the consumer asks for
/// more input, while None from the reader means EOF or exhausted scratch space.
async fn read_backend<T, E: From<std::io::Error>>(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    mut input: BackendInput<'_>,
    mut consume: impl FnMut(&[u8], usize) -> Result<Option<T>, E>,
) -> Result<Option<T>, E> {
    use tokio::io::AsyncReadExt;
    let mut scanned = if let BackendInput::Prefix(buffer) = &input
        && !buffer.is_empty()
    {
        if let Some(result) = consume(buffer, 0)? {
            return Ok(Some(result));
        }
        buffer.initialized()
    } else {
        0
    };
    loop {
        let (window, n): (&[u8], usize) = match &mut input {
            BackendInput::Scratch(bytes) => {
                if scanned == bytes.len() {
                    return Ok(None);
                }
                let n = reader.read(&mut bytes[scanned..]).await?;
                (&bytes[..scanned + n], n)
            }
            BackendInput::Prefix(buffer) => {
                let n = buffer.read_more(reader).await?;
                (buffer, n)
            }
            BackendInput::Packet(buffer) => {
                let n = buffer.read_from(reader).await?;
                (buffer, n)
            }
        };
        if n == 0 {
            return Ok(None);
        }
        if let Some(result) = consume(window, scanned)? {
            return Ok(Some(result));
        }
        if !matches!(input, BackendInput::Packet(_)) {
            scanned += n;
        }
    }
}

async fn read_backend_packet(
    reader: &mut (impl tokio::io::AsyncRead + Unpin),
    buffer: &mut crate::pool::PooledBuffer,
) -> std::io::Result<usize> {
    read_backend(reader, BackendInput::Packet(buffer), |bytes, _| {
        Ok(Some(bytes.len()))
    })
    .await
    .map(Option::unwrap_or_default)
}

/// Failure while reading a complete single-line backend reply into caller-owned
/// scratch storage.
#[derive(Debug)]
pub(crate) enum SingleLineReplyReadError {
    /// The scratch buffer filled before the framer accepted a complete reply.
    Full { bytes_read: usize },
    /// The underlying connection returned an I/O error.
    Io(std::io::Error),
    /// The backend closed before a complete reply was accepted.
    Closed,
    /// The bytes read so far cannot be a valid reply for the request.
    Invalid { bytes_read: usize },
}

/// Setup and health probes expect one isolated reply. Only search newly
/// arrived bytes and never swallow the beginning of a second reply.
pub(crate) async fn read_single_line_reply(
    conn: &mut (impl tokio::io::AsyncRead + Unpin),
    request: &crate::protocol::RequestContext,
    scratch: &mut [u8],
) -> Result<String, SingleLineReplyReadError> {
    use SingleLineReplyReadError::{Closed, Full, Invalid, Io};
    let mut total = 0;
    let scan = read_backend(conn, BackendInput::Scratch(scratch), |bytes, scanned| {
        total = bytes.len();
        let status = scan_status_line_from(bytes, scanned);
        Ok((status != StatusLineScan::Incomplete).then_some(status))
    })
    .await
    .map_err(Io)?;
    match scan {
        Some(StatusLineScan::Complete(end))
            if end == total
                && crate::protocol::StatusCode::parse(&scratch[..end])
                    .is_some_and(|status| !request.has_response_body(status)) =>
        {
            Ok(String::from_utf8_lossy(&scratch[..end]).into_owned())
        }
        Some(_) => Err(Invalid { bytes_read: total }),
        None if total == scratch.len() => Err(Full { bytes_read: total }),
        None => Err(Closed),
    }
}

/// Append to the current status prefix. A ready read never arms the timer,
/// and all fragments share the deadline of the first blocking read.
async fn read_with_status_deadline<C: tokio::io::AsyncRead + Unpin>(
    conn: &mut C,
    buffer: &mut crate::pool::PooledBuffer,
    deadline: &mut StatusLineDeadline,
) -> anyhow::Result<usize> {
    let initial = buffer.initialized();
    let read = read_backend(conn, BackendInput::Prefix(buffer), |bytes, _| {
        Ok::<_, std::io::Error>((bytes.len() > initial).then_some(bytes.len() - initial))
    });
    Ok(with_status_deadline(deadline, read)
        .await
        .map_err(|timeout| StatusLineTimeout {
            buffered_bytes: initial,
            timeout,
        })??
        .unwrap_or_default())
}

async fn with_status_deadline<F: std::future::Future>(
    deadline: &mut StatusLineDeadline,
    read: F,
) -> Result<F::Output, std::time::Duration> {
    tokio::pin!(read);
    if let std::task::Poll::Ready(result) = futures::poll!(&mut read) {
        return Ok(result);
    }
    let started = tokio::time::Instant::now();
    let resolved = deadline.resolve();
    tokio::time::timeout_at(resolved, read)
        .await
        .map_err(|_| resolved.saturating_duration_since(started))
}

/// Find a typed [`StatusLineTimeout`] anywhere in an `anyhow::Error` chain,
/// including when nested inside a `std::io::Error` payload.
pub(crate) fn find_status_line_timeout(err: &anyhow::Error) -> Option<StatusLineTimeout> {
    for cause in err.chain() {
        if let Some(timeout) = cause.downcast_ref::<StatusLineTimeout>() {
            return Some(*timeout);
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
            && let Some(timeout) = io_err
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<StatusLineTimeout>())
        {
            return Some(*timeout);
        }
    }
    None
}

/// Extract any partial backend response bytes preserved on a status-line read failure.
pub(crate) fn status_line_bytes_read(err: &anyhow::Error) -> u64 {
    if let Some(timeout) = find_status_line_timeout(err) {
        return timeout.buffered_bytes as u64;
    }
    for cause in err.chain() {
        if let Some(read_err) =
            cause.downcast_ref::<crate::session::response_transfer::StatusLineReadError>()
        {
            return read_err.bytes_read;
        }
    }
    0
}

/// Receive the next response after its request was already written as part of
/// a pipeline window, retaining the connection in the same exchange as the
/// queued input and request-scoped framer.
pub(crate) async fn read_exchange_for_already_sent_request<'pool>(
    mut conn: crate::pool::ConnectionGuard,
    request: &crate::protocol::RequestContext,
    pool: &'pool crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
) -> anyhow::Result<BackendResponseExchange<'pool>> {
    let buffer = take_queued_input_or_acquire_empty(conn.framing_stream(FramerAccess(())), pool);
    BackendResponseExchange::read(
        conn,
        request,
        buffer,
        pool,
        backend_id,
        StatusLineDeadline::default_backend_read(),
    )
    .await
    .map_err(|failure| failure.1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PackedWindowResponseMeta {
    pub(crate) status_code: crate::protocol::StatusCode,
    pub(crate) wire_len: usize,
}

const MAX_PACKED_WINDOW_RESPONSES: usize = 16;

/// Complete consecutive 2xx multiline responses framed from one pooled backend
/// read buffer, together with any unframed trailing bytes still owned by the
/// framer.
pub(crate) struct PackedWindowBatch {
    conn: crate::pool::ConnectionGuard,
    buffer: crate::pool::PooledBuffer,
    write_range: Range<usize>,
    leftover_range: Range<usize>,
    responses: SmallVec<[PackedWindowResponseMeta; MAX_PACKED_WINDOW_RESPONSES]>,
}

/// Failure while forwarding a [`PackedWindowBatch`] to a client writer.
pub(crate) enum PackedWindowWriteError {
    /// Writing or flushing the batch failed; the caller decides pool fate
    /// using the returned connection guard and packed response count.
    ///
    /// When cleanup preserves any trailing suffix, `conn.finish_frame(FramerAccess(()))`
    /// only records that the backend finished sending the `count` packed
    /// responses; callers must still enforce `PipelineReusePolicy::MultipleInFlight`
    /// whenever `in_flight > count` because remaining pipelined replies may
    /// still arrive on the socket.
    ClientWrite {
        conn: Box<crate::pool::ConnectionGuard>,
        error: crate::session::response_transfer::ResponseTransferError,
        count: usize,
        progress: crate::session::response_transfer::TransferProgress,
    },
    /// Writing succeeded, but retaining the trailing suffix failed and the
    /// connection guard was already retired without cooldown.
    SuffixQueueRetired {
        error: crate::session::response_transfer::ResponseTransferError,
        responses: Box<SmallVec<[PackedWindowResponseMeta; MAX_PACKED_WINDOW_RESPONSES]>>,
    },
}

impl std::fmt::Debug for PackedWindowWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClientWrite {
                error,
                count,
                progress,
                ..
            } => f
                .debug_struct("ClientWrite")
                .field("error", error)
                .field("count", count)
                .field("progress", progress)
                .finish_non_exhaustive(),
            Self::SuffixQueueRetired { error, responses } => f
                .debug_struct("SuffixQueueRetired")
                .field("error", error)
                .field("count", &responses.len())
                .finish(),
        }
    }
}

impl PackedWindowBatch {
    /// Return the number of complete responses packed into this batch.
    pub(crate) fn len(&self) -> usize {
        self.responses.len()
    }

    /// Write the packed prefix to `writer`, flush it, record write stats, and
    /// preserve any trailing suffix on the connection.
    pub(crate) async fn write<W: AsyncWrite + Unpin>(
        self,
        writer: &mut W,
        in_flight: usize,
    ) -> Result<
        (
            crate::pool::ConnectionGuard,
            SmallVec<[PackedWindowResponseMeta; MAX_PACKED_WINDOW_RESPONSES]>,
        ),
        PackedWindowWriteError,
    > {
        let Self {
            mut conn,
            buffer,
            write_range,
            leftover_range,
            responses,
        } = self;
        let count = responses.len();
        let write_len = write_range.len();
        let write_result = match crate::session::response_transfer::write_all_counting(
            writer,
            &buffer[write_range],
        )
        .await
        {
            Ok(written) => match writer.flush().await {
                Ok(()) => Ok(written),
                Err(err) => Err((written, err)),
            },
            Err(err) => Err(err),
        };
        if let Err((written, err)) = write_result {
            let cleanup = if leftover_range.is_empty() {
                Ok(())
            } else {
                conn.framing_stream(FramerAccess(()))
                    .queue_pooled_pending_bytes_first(buffer, leftover_range)
                    .map_err(crate::session::response_transfer::ResponseTransferError::Io)
            };
            let transfer_err =
                crate::session::response_transfer::ResponseTransferError::from_client_write_after_cleanup(
                    err, cleanup,
                );
            // Marking response-complete here reflects full backend receipt of
            // the `count` packed responses (plus preserving any leftover suffix);
            // callers must still enforce `PipelineReusePolicy::MultipleInFlight`
            // whenever `in_flight > count`.
            if !matches!(
                transfer_err,
                crate::session::response_transfer::ResponseTransferError::ClientWriteUnpreserved(_)
            ) {
                conn.finish_frame(FramerAccess(()));
            }
            return Err(PackedWindowWriteError::ClientWrite {
                conn: Box::new(conn),
                error: transfer_err,
                count,
                progress: crate::session::response_transfer::TransferProgress::new(
                    crate::session::response_transfer::BackendBytesRead::new(write_len as u64),
                    crate::session::response_transfer::ClientBytesWritten::new(written as u64),
                ),
            });
        }

        let mut stats = ResponseWriteStats::default();
        stats.add_chunk(write_len);
        stats.record();

        if !leftover_range.is_empty() {
            if let Err(err) = conn
                .framing_stream(FramerAccess(()))
                .queue_pooled_pending_bytes_first(buffer, leftover_range)
            {
                conn.fail_client();
                return Err(PackedWindowWriteError::SuffixQueueRetired {
                    error: crate::session::response_transfer::ResponseTransferError::Io(err),
                    responses: Box::new(responses),
                });
            }
        } else if count == in_flight {
            conn.finish_frame(FramerAccess(()));
        }

        Ok((conn, responses))
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "retain inline packed response metadata without allocating"
)]
pub(crate) enum PackedWindowReadOutcome<'pool> {
    PackedBatch(PackedWindowBatch),
    SingleExchange(BackendResponseExchange<'pool>),
}

/// Read up to `max_count` (capped at 16) consecutive complete 2xx multiline
/// responses present in one pooled backend read buffer (performing at most one
/// read when a queued leftover is incomplete), falling back to a single-response
/// exchange when fewer than two complete responses fit.
pub(crate) async fn read_packed_window_responses<'pool, 'req, F>(
    mut conn: crate::pool::ConnectionGuard,
    max_count: usize,
    request_at: F,
    pool: &'pool crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
) -> anyhow::Result<PackedWindowReadOutcome<'pool>>
where
    F: Fn(usize) -> &'req crate::protocol::RequestContext,
{
    let mut deadline = StatusLineDeadline::default_backend_read();
    let mut buffer =
        take_queued_input_or_acquire_empty(conn.framing_stream(FramerAccess(())), pool);
    let mut did_socket_read = if buffer.initialized() == 0 {
        let n = read_with_status_deadline(
            conn.framing_stream(FramerAccess(())),
            &mut buffer,
            &mut deadline,
        )
        .await?;
        if n == 0 {
            anyhow::bail!("Backend connection closed unexpectedly");
        }
        true
    } else {
        false
    };

    if max_count >= 2 && !conn.is_borrowed_stateful() {
        let mut initial_scan = None;
        if !did_socket_read && buffer.initialized() < buffer.read_limit() {
            let scan = scan_status_line(&buffer[..buffer.initialized()]);
            if scan == StatusLineScan::Incomplete {
                let n = read_with_status_deadline(
                    conn.framing_stream(FramerAccess(())),
                    &mut buffer,
                    &mut deadline,
                )
                .await?;
                did_socket_read = true;
                if n == 0 {
                    anyhow::bail!("Backend connection closed unexpectedly");
                }
            } else {
                initial_scan = Some(scan);
            }
        }

        let status_scan =
            initial_scan.unwrap_or_else(|| scan_status_line(&buffer[..buffer.initialized()]));
        if let StatusLineScan::Complete(status_line_end) = status_scan
            && let Some(status_code) =
                crate::protocol::StatusCode::parse(&buffer[..status_line_end])
            && status_code.is_success()
            && request_at(0).has_response_body(status_code)
        {
            let mut framer = MultilineFramer::default();
            let filled = buffer.initialized();
            framer.update(&buffer[..status_line_end]);
            let initial_progress = framer
                .split_chunk(
                    &buffer[status_line_end..filled],
                    PackedPendingBytesPolicy::Allow,
                )
                .expect("pending bytes policy cannot reject trailing bytes");

            let mut retained_append_attempted = did_socket_read;
            let window0 = match initial_progress {
                ChunkProgress::Complete(_) => {
                    initial_progress.in_window(WindowOffset::new(status_line_end), filled)
                }
                ChunkProgress::Incomplete => {
                    if !did_socket_read
                        && !buffer.should_flush_retained_instead_of_compacting()
                        && let Some(permit) = buffer.retained_append_permit()
                    {
                        retained_append_attempted = true;
                        let mut body_progress = BodyReadProgress::default();
                        #[cfg(test)]
                        let mut body_timing = BodyTransferTiming::default();
                        let appended = match body_progress
                            .read_with_timeout(
                                #[cfg(test)]
                                &mut body_timing,
                                permit.read(conn.framing_stream(FramerAccess(()))),
                                backend_id,
                                filled as u64,
                            )
                            .await
                        {
                            Ok(crate::pool::AppendOutcome::Data(appended)) => appended,
                            Ok(crate::pool::AppendOutcome::Eof(_)) => {
                                anyhow::bail!("Backend connection closed unexpectedly");
                            }
                            Err(crate::session::response_transfer::ResponseTransferError::Io(
                                err,
                            )) => return Err(err),
                            Err(other) => {
                                anyhow::bail!("Backend packed append failed: {other:?}");
                            }
                        };
                        framer
                            .split_appended(appended, PackedPendingBytesPolicy::Allow)
                            .expect("pending bytes policy cannot reject trailing bytes")
                    } else {
                        if buffer.should_flush_retained_instead_of_compacting() {
                            retained_append_attempted = true;
                        }
                        ResponseWindow::Incomplete(IncompleteResponseWindow {
                            response: 0..filled,
                        })
                    }
                }
            };

            let complete0 = match window0 {
                ResponseWindow::Incomplete(incomplete) => {
                    return Ok(PackedWindowReadOutcome::SingleExchange(
                        BackendResponseExchange::new(
                            conn,
                            ClassifiedResponse {
                                buffer,
                                frame: Ok(ResponseFrame::PreframedMultiline {
                                    status: status_code,
                                    status_line_end: crate::protocol::StatusLineEnd::new(
                                        status_line_end,
                                    ),
                                    framer,
                                    window: ResponseWindow::Incomplete(incomplete),
                                    retained_append_attempted,
                                }),
                                kind: request_at(0).kind(),
                                rewritten_removed_bytes: RewrittenStatusBytesRemoved::zero(),
                            },
                            pool,
                            backend_id,
                        ),
                    ));
                }
                ResponseWindow::Complete(complete) => complete,
            };

            let limit = max_count.min(MAX_PACKED_WINDOW_RESPONSES);
            let mut responses: SmallVec<[PackedWindowResponseMeta; MAX_PACKED_WINDOW_RESPONSES]> =
                SmallVec::new();
            responses.push(PackedWindowResponseMeta {
                status_code,
                wire_len: complete0.response.end,
            });
            let mut offset = complete0.response.end;
            let filled = buffer.initialized();
            {
                let slice = &buffer[..filled];
                while responses.len() < limit {
                    if offset >= filled {
                        break;
                    }
                    let tail = &slice[offset..];
                    let Some((next_status_code, next_status_line_end)) =
                        successful_multiline_status(request_at(responses.len()), tail)
                    else {
                        break;
                    };
                    let mut next_framer = MultilineFramer::default();
                    next_framer.update(&tail[..next_status_line_end]);
                    match next_framer.split_chunk(
                        &tail[next_status_line_end..],
                        PackedPendingBytesPolicy::Allow,
                    ) {
                        Ok(ChunkProgress::Complete(CompleteChunk { consumed })) => {
                            let wire_len = next_status_line_end + consumed.0;
                            responses.push(PackedWindowResponseMeta {
                                status_code: next_status_code,
                                wire_len,
                            });
                            offset += wire_len;
                        }
                        Ok(ChunkProgress::Incomplete) | Err(_) => break,
                    }
                }
            }

            if responses.len() >= 2 {
                return Ok(PackedWindowReadOutcome::PackedBatch(PackedWindowBatch {
                    conn,
                    buffer,
                    write_range: 0..offset,
                    leftover_range: offset..filled,
                    responses,
                }));
            }

            return Ok(PackedWindowReadOutcome::SingleExchange(
                BackendResponseExchange::new(
                    conn,
                    ClassifiedResponse {
                        buffer,
                        frame: Ok(ResponseFrame::PreframedMultiline {
                            status: status_code,
                            status_line_end: crate::protocol::StatusLineEnd::new(status_line_end),
                            framer,
                            window: ResponseWindow::Complete(complete0),
                            retained_append_attempted,
                        }),
                        kind: request_at(0).kind(),
                        rewritten_removed_bytes: RewrittenStatusBytesRemoved::zero(),
                    },
                    pool,
                    backend_id,
                ),
            ));
        }
    }

    Ok(PackedWindowReadOutcome::SingleExchange(
        BackendResponseExchange::read(conn, request_at(0), buffer, pool, backend_id, deadline)
            .await
            .map_err(|failure| failure.1)?,
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct IncompleteResponseWindow {
    response: Range<usize>,
}

impl IncompleteResponseWindow {
    fn push_buffer_to(
        &self,
        response: &mut crate::pool::ChunkedResponse,
        pool: &crate::pool::BufferPool,
        buffer: &mut crate::pool::PooledBuffer,
    ) {
        push_response_slice_or_move_buffer(self.response.clone(), buffer, response, pool);
    }
}

/// Move dense pooled read buffers zero-copy when at least half of `read_limit()`
/// holds active response bytes; pack sparse/tiny slices into capture buffers to
/// bound retained memory relative to logical payload bytes.
fn push_response_slice_or_move_buffer(
    range: Range<usize>,
    buffer: &mut crate::pool::PooledBuffer,
    response: &mut crate::pool::ChunkedResponse,
    pool: &crate::pool::BufferPool,
) {
    if range.len().saturating_mul(2) >= buffer.read_limit() {
        let old = std::mem::replace(buffer, pool.acquire());
        response.push_buffer_range(old, range);
    } else {
        response.extend_from_slice(pool, &buffer[range]);
    }
}

/// Count consumed from one scanner push, never from an accumulated window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ChunkConsumed(usize);

/// Exclusive origin of the logical response window supplied to one scanner
/// push. It is not itself proof that a response is complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowOffset(usize);

impl WindowOffset {
    fn new(value: usize) -> Self {
        Self(value)
    }

    fn get(self) -> usize {
        self.0
    }

    fn after_chunk(self, consumed: ChunkConsumed) -> crate::protocol::FrameEnd {
        crate::protocol::FrameEnd::new(self.0 + consumed.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompleteChunk {
    consumed: ChunkConsumed,
}

#[derive(Debug, PartialEq, Eq)]
enum ChunkProgress {
    Complete(CompleteChunk),
    Incomplete,
}

impl ChunkProgress {
    // Translation lives here; operation contexts supply the origin from their
    // own buffer-bound append result, never from an application caller.
    fn in_window(self, origin: WindowOffset, window_len: usize) -> ResponseWindow {
        match self {
            Self::Complete(complete) => {
                let end = origin.after_chunk(complete.consumed);
                ResponseWindow::Complete(CompleteResponseWindow {
                    response: 0..end.get(),
                    next_response_input: end.get()..window_len,
                })
            }
            Self::Incomplete => ResponseWindow::Incomplete(IncompleteResponseWindow {
                response: 0..window_len,
            }),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ResponseWindow {
    Complete(CompleteResponseWindow),
    Incomplete(IncompleteResponseWindow),
}

/// The protocol cursor that owns one response's mutable framing context.
///
/// Keeping the connection, visible buffer, scanner continuation, current
/// window, and packed-response policy together prevents an operation from
/// pairing a continuation with a different buffer or backend stream. The
/// higher-level isolated and streaming operations differ in what they do with
/// a completed window, not in who owns the framing state.
struct ResponseCursor<'a> {
    conn: &'a mut crate::stream::ConnectionStream,
    io_buffer: &'a mut crate::pool::PooledBuffer,
    framer: MultilineFramer,
    frame: ResponseWindow,
    packed_policy: PackedPendingBytesPolicy,
}

impl<'a> ResponseCursor<'a> {
    #[cfg(test)]
    fn begin(
        conn: &'a mut crate::stream::ConnectionStream,
        io_buffer: &'a mut crate::pool::PooledBuffer,
        packed_policy: PackedPendingBytesPolicy,
    ) -> Result<Self, FramingError> {
        let mut framer = MultilineFramer::default();
        let frame = framer.frame_with_policy(io_buffer, packed_policy)?;
        Ok(Self {
            conn,
            io_buffer,
            framer,
            frame,
            packed_policy,
        })
    }

    /// Start a multiline cursor after the request-scoped status line has
    /// already been classified.  The status-line bytes still seed the
    /// rolling tail because an empty body forms `\r\n.\r\n` across that
    /// boundary, but they do not need to be searched a second time.
    fn begin_after_status_line(
        conn: &'a mut crate::stream::ConnectionStream,
        io_buffer: &'a mut crate::pool::PooledBuffer,
        status_line_end: crate::protocol::StatusLineEnd,
        packed_policy: PackedPendingBytesPolicy,
    ) -> Result<Self, FramingError> {
        let total_len = io_buffer.initialized();
        let status_line_end = status_line_end.get();
        if status_line_end > total_len {
            return Err(FramingError::InvalidFrameMetadata);
        }

        let mut framer = MultilineFramer::default();
        framer.update(&io_buffer[..status_line_end]);
        let frame = framer
            .split_chunk(&io_buffer[status_line_end..total_len], packed_policy)
            .map(|progress| progress.in_window(WindowOffset::new(status_line_end), total_len))?;
        Ok(Self {
            conn,
            io_buffer,
            framer,
            frame,
            packed_policy,
        })
    }

    fn frame_next_chunk(&mut self) -> Result<(), FramingError> {
        self.frame = self
            .framer
            .frame_with_policy(self.io_buffer, self.packed_policy)?;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FramedSingleLineChunk {
    response: Range<usize>,
    next_response_input: Range<usize>,
}

impl FramedSingleLineChunk {
    fn require_isolated(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.next_response_input.is_empty(),
            "unexpected bytes after isolated single-line response"
        );
        Ok(())
    }
}

#[derive(Debug)]
enum OrderedResponse {
    Backend(crate::protocol::RequestKind),
    Local(&'static [u8]),
}

mod ordered_writes {
    use smallvec::SmallVec;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum OrderedClientWrite<'a> {
        Backend { bytes: &'a [u8], completed: bool },
        Local(&'static [u8]),
    }

    impl OrderedClientWrite<'_> {
        #[must_use]
        pub(crate) const fn as_bytes(&self) -> &[u8] {
            match *self {
                Self::Backend { bytes, .. } => bytes,
                Self::Local(bytes) => bytes,
            }
        }

        #[cfg(any(test, feature = "framing-bench"))]
        #[must_use]
        pub(crate) const fn len(&self) -> usize {
            self.as_bytes().len()
        }
    }

    impl AsRef<[u8]> for OrderedClientWrite<'_> {
        fn as_ref(&self) -> &[u8] {
            self.as_bytes()
        }
    }

    pub(crate) type OrderedClientWrites<'a> = SmallVec<[OrderedClientWrite<'a>; 4]>;
}

#[cfg(test)]
pub(crate) use ordered_writes::{OrderedClientWrite, OrderedClientWrites};
#[cfg(not(test))]
use ordered_writes::{OrderedClientWrite, OrderedClientWrites};
pub(crate) type ReadyDeferredReplies = SmallVec<[&'static [u8]; 2]>;

/// One queue defines both the next expected wire response and the order in
/// which backend bytes and deferred local replies may reach the client.
#[derive(Default, Debug)]
pub(crate) struct BackendResponseOrder {
    pending: VecDeque<OrderedResponse>,
    line: SingleLineFramer,
    body: Option<ActiveBody>,
    progress: u64,
    framing_health: StreamFramingHealth,
    tally: ResponseTally,
}

impl BackendResponseOrder {
    pub(crate) fn push_request(&mut self, kind: crate::protocol::RequestKind) {
        self.pending.push_back(OrderedResponse::Backend(kind));
    }

    /// Whether at least one registered backend reply still needs backend bytes.
    #[inline]
    pub(crate) fn has_pending_backend_replies(&self) -> bool {
        self.pending
            .iter()
            .any(|reply| matches!(reply, OrderedResponse::Backend(_)))
    }

    /// Number of registered backend replies still awaiting completion.
    #[inline]
    pub(crate) fn pending_backend_reply_count(&self) -> usize {
        self.pending
            .iter()
            .filter(|reply| matches!(reply, OrderedResponse::Backend(_)))
            .count()
    }

    /// Queue a local reply that must be written only after earlier backend
    /// replies have been framed and forwarded.
    pub(crate) fn push_deferred_reply(&mut self, reply: &'static [u8]) {
        self.pending.push_back(OrderedResponse::Local(reply));
    }

    /// Whether local replies are waiting behind backend replies.
    #[inline]
    pub(crate) fn has_deferred_replies(&self) -> bool {
        self.pending
            .iter()
            .any(|reply| matches!(reply, OrderedResponse::Local(_)))
    }

    /// Whether a local reply is blocked behind an earlier backend reply.
    pub(crate) fn should_drain_backend_replies(&self) -> bool {
        matches!(self.pending.front(), Some(OrderedResponse::Backend(_)))
            && self.has_deferred_replies()
    }

    fn pop_ready_local(&mut self) -> Option<&'static [u8]> {
        let &OrderedResponse::Local(reply) = self.pending.front()? else {
            return None;
        };
        self.pending.pop_front();
        Some(reply)
    }

    pub(crate) fn take_ready_deferred_replies(&mut self) -> ReadyDeferredReplies {
        std::iter::from_fn(|| self.pop_ready_local()).collect()
    }

    /// Unflushed requests have not started waiting for a reply yet.
    pub(crate) fn read_progress(&self, unflushed: usize) -> Option<u64> {
        (self.pending_backend_reply_count() > unflushed).then_some(self.progress)
    }

    /// Whether any tracked backend reply completed via malformed/overlong framing.
    #[inline]
    pub(crate) const fn has_malformed_reply(&self) -> bool {
        matches!(self.framing_health, StreamFramingHealth::Malformed)
    }

    pub(crate) const fn must_close(&self) -> bool {
        !matches!(self.framing_health, StreamFramingHealth::Clean)
    }

    /// Take accumulated classification counts for completed backend replies.
    #[inline]
    pub(crate) fn take_reply_tally(&mut self) -> ResponseTally {
        std::mem::take(&mut self.tally)
    }

    #[cfg(test)]
    pub(in crate::session) fn client_writes_for_backend_read_for_test<'a>(
        &mut self,
        backend_read: &'a [u8],
    ) -> OrderedClientWrites<'a> {
        self.client_writes_for_backend_read(backend_read)
    }

    /// Convert raw backend bytes into ordered client writes.
    ///
    /// Returned backend slices borrow from `backend_read` in exact wire order;
    /// any local replies unblocked by completed tracked replies are interleaved
    /// as `OrderedClientWrite::Local`.
    fn client_writes_for_backend_read<'a>(
        &mut self,
        backend_read: &'a [u8],
    ) -> OrderedClientWrites<'a> {
        let mut writes = OrderedClientWrites::new();
        let mut chunk = backend_read;
        while !self.must_close() {
            while let Some(reply) = self.pop_ready_local() {
                writes.push(OrderedClientWrite::Local(reply));
            }
            if chunk.is_empty() {
                break;
            }
            let Some(&OrderedResponse::Backend(kind)) = self.pending.front() else {
                self.framing_health = StreamFramingHealth::Malformed;
                break;
            };
            let mut consumed = 0;
            if self.body.is_none() {
                let (n, line) = self.line.feed(chunk);
                let Some(line) = line else {
                    writes.push(OrderedClientWrite::Backend {
                        bytes: chunk,
                        completed: false,
                    });
                    break;
                };
                consumed = n;
                let Some((status, line, shape)) =
                    parse_tracked_status(line).and_then(|(status, line)| {
                        Some((status, line, ResponseShape::for_status(kind, status).ok()?))
                    })
                else {
                    self.framing_health = StreamFramingHealth::Malformed;
                    writes.push(OrderedClientWrite::Backend {
                        bytes: &chunk[..n],
                        completed: true,
                    });
                    break;
                };
                if let ResponseShape::Multiline = shape {
                    let mut framer = MultilineFramer::default();
                    framer.update(line);
                    self.body = Some(ActiveBody {
                        status,
                        framer,
                        bytes: line.len() as u64,
                    });
                } else {
                    self.tally.record_reply(kind, status, line.len() as u64);
                    if status.as_u16() == crate::protocol::codes::SERVICE_UNAVAILABLE {
                        self.framing_health = StreamFramingHealth::Discontinued;
                    }
                }
            }
            // Only complete status lines and actual body reads renew the wait.
            // A trickle of partial status bytes cannot extend its deadline.
            self.progress = self.progress.wrapping_add(1);
            if let Some(body) = &mut self.body {
                let bytes = &chunk[consumed..];
                let Some(n) = body.framer.advance_to_next_terminator_end(bytes) else {
                    body.bytes = body.bytes.saturating_add(bytes.len() as u64);
                    writes.push(OrderedClientWrite::Backend {
                        bytes: chunk,
                        completed: false,
                    });
                    break;
                };
                self.tally
                    .record_reply(kind, body.status, body.bytes.saturating_add(n as u64));
                self.body = None;
                consumed += n;
            }
            let (reply, rest) = chunk.split_at(consumed);
            writes.push(OrderedClientWrite::Backend {
                bytes: reply,
                completed: true,
            });
            self.pending.pop_front();
            if !rest.is_empty() && !self.has_pending_backend_replies() {
                self.framing_health = StreamFramingHealth::Malformed;
                break;
            }
            chunk = rest;
        }
        if self.must_close() {
            self.pending.clear();
        }
        debug_assert!(
            self.must_close()
                || writes
                    .iter()
                    .filter_map(|write| match write {
                        OrderedClientWrite::Backend { bytes, .. } => Some(bytes.len()),
                        OrderedClientWrite::Local(_) => None,
                    })
                    .sum::<usize>()
                    == backend_read.len()
        );

        writes
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
enum TestReaderHealth {
    #[default]
    Healthy,
    Failed,
}

/// Drive response reading for integration tests strictly through the framer.
#[doc(hidden)]
#[derive(Default, Debug)]
pub struct TestResponseReader {
    tracker: BackendResponseOrder,
    completed: VecDeque<Vec<u8>>,
    current: Vec<u8>,
    health: TestReaderHealth,
}

impl TestResponseReader {
    /// Construct a new framer-backed test response reader.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Read one complete response for `kind` from `stream`.
    ///
    /// # Errors
    /// Returns any stream read, timeout, or UTF-8 decoding error.
    pub async fn read_response<S: tokio::io::AsyncRead + Unpin>(
        &mut self,
        stream: &mut S,
        kind: crate::protocol::RequestKind,
    ) -> anyhow::Result<String> {
        let mut responses = self.read_responses(stream, &[kind]).await?;
        Ok(responses
            .pop()
            .expect("read_responses returns one response per request kind"))
    }

    /// Read one complete response per request kind while preserving coalesced
    /// bytes inside the same chunk across pipelined replies.
    ///
    /// # Errors
    /// Returns any stream read, timeout, or UTF-8 decoding error.
    pub async fn read_responses<S: tokio::io::AsyncRead + Unpin>(
        &mut self,
        stream: &mut S,
        kinds: &[crate::protocol::RequestKind],
    ) -> anyhow::Result<Vec<String>> {
        if self.health == TestReaderHealth::Failed {
            anyhow::bail!("TestResponseReader cannot continue after a previous error");
        }
        let result = self.read_responses_inner(stream, kinds).await;
        if result.is_err() {
            self.health = TestReaderHealth::Failed;
        }
        result
    }

    async fn read_responses_inner<S: tokio::io::AsyncRead + Unpin>(
        &mut self,
        stream: &mut S,
        kinds: &[crate::protocol::RequestKind],
    ) -> anyhow::Result<Vec<String>> {
        use tokio::io::AsyncReadExt;

        for &kind in kinds {
            self.tracker.push_request(kind);
        }

        let mut buf = [0_u8; 4096];
        while self.completed.len() < kinds.len() {
            let n = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut buf))
                .await
                .map_err(|_| anyhow::anyhow!("Timed out reading NNTP response"))??;
            if n == 0 {
                anyhow::bail!(
                    "Unexpected EOF reading NNTP response (partial={:?})",
                    String::from_utf8_lossy(&self.current)
                );
            }
            for item in self.tracker.client_writes_for_backend_read(&buf[..n]) {
                self.current.extend_from_slice(item.as_bytes());
                if matches!(
                    item,
                    OrderedClientWrite::Backend {
                        completed: true,
                        ..
                    }
                ) {
                    self.completed.push_back(std::mem::take(&mut self.current));
                }
            }
            if self.tracker.has_malformed_reply() {
                anyhow::bail!(
                    "Malformed or unsolicited NNTP backend response (partial={:?})",
                    String::from_utf8_lossy(&self.current)
                );
            }
        }

        let mut out = Vec::with_capacity(kinds.len());
        for _ in kinds {
            let raw = self
                .completed
                .pop_front()
                .expect("completed queue matches requested count");
            out.push(String::from_utf8(raw)?);
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum StreamFramingHealth {
    #[default]
    Clean,
    Discontinued,
    Malformed,
}

/// Per-reply classification deltas accumulated by `BackendResponseOrder` for
/// completed stateful backend replies.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResponseTally {
    pub(crate) articles: u64,
    pub(crate) article_bytes: u64,
    pub(crate) article_missing: u64,
    pub(crate) errors_4xx: u64,
    pub(crate) errors_5xx: u64,
}

impl ResponseTally {
    #[inline]
    pub(crate) const fn is_empty(&self) -> bool {
        self.articles == 0
            && self.article_bytes == 0
            && self.article_missing == 0
            && self.errors_4xx == 0
            && self.errors_5xx == 0
    }

    #[inline]
    fn record_reply(
        &mut self,
        kind: crate::protocol::RequestKind,
        status: crate::protocol::StatusCode,
        total_bytes: u64,
    ) {
        if status.is_article_missing() {
            self.article_missing = self.article_missing.saturating_add(1);
            return;
        }
        match crate::session::routing::determine_metrics_action_for_kind(kind, status) {
            crate::session::routing::MetricsAction::Article => {
                self.articles = self.articles.saturating_add(1);
                self.article_bytes = self.article_bytes.saturating_add(total_bytes);
            }
            crate::session::routing::MetricsAction::Error4xx => {
                self.errors_4xx = self.errors_4xx.saturating_add(1);
            }
            crate::session::routing::MetricsAction::Error5xx => {
                self.errors_5xx = self.errors_5xx.saturating_add(1);
            }
            crate::session::routing::MetricsAction::None => {}
        }
    }
}

#[derive(Debug)]
struct ActiveBody {
    status: crate::protocol::StatusCode,
    framer: MultilineFramer,
    bytes: u64,
}

#[derive(Default, Debug)]
struct MultilineFramer {
    data: [u8; TERMINATOR_TAIL_SIZE],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FramingError {
    UnexpectedTrailingResponseBytes,
    InvalidFrameMetadata,
    CapturedResponseTooLarge { bytes: usize, max: usize },
}

impl std::fmt::Display for FramingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::UnexpectedTrailingResponseBytes => {
                write!(
                    f,
                    "Backend sent unexpected trailing bytes after multiline response"
                )
            }
            Self::InvalidFrameMetadata => {
                write!(f, "Framer received inconsistent response metadata")
            }
            Self::CapturedResponseTooLarge { bytes, max } => write!(
                f,
                "Captured multiline response exceeded retention limit ({bytes} bytes > {max} bytes)"
            ),
        }
    }
}

impl std::error::Error for FramingError {}

#[derive(Debug)]
enum ResponseFrame {
    SingleLine {
        status: crate::protocol::StatusCode,
        status_line_end: crate::protocol::StatusLineEnd,
        framed: FramedSingleLineChunk,
    },
    Multiline {
        status: crate::protocol::StatusCode,
        status_line_end: crate::protocol::StatusLineEnd,
    },
    PreframedMultiline {
        status: crate::protocol::StatusCode,
        status_line_end: crate::protocol::StatusLineEnd,
        framer: MultilineFramer,
        window: ResponseWindow,
        retained_append_attempted: bool,
    },
}

fn successful_multiline_status(
    request: &crate::protocol::RequestContext,
    bytes: &[u8],
) -> Option<(crate::protocol::StatusCode, usize)> {
    let end = status_line_len(bytes)?;
    let status = crate::protocol::StatusCode::parse(&bytes[..end])?;
    (status.is_success() && request.has_response_body(status)).then_some((status, end))
}

impl ResponseFrame {
    #[cfg(test)]
    fn parse_bytes(
        request: &crate::protocol::RequestContext,
        chunk: &[u8],
    ) -> Result<Self, ResponseReadError> {
        Self::parse(request, chunk, 0)
    }

    fn parse(
        request: &crate::protocol::RequestContext,
        chunk: &[u8],
        scanned: usize,
    ) -> Result<Self, ResponseReadError> {
        let status_line_end = match scan_status_line_from(chunk, scanned) {
            StatusLineScan::Complete(end) => end,
            StatusLineScan::Invalid => return Err(ResponseReadError::Invalid),
            StatusLineScan::Incomplete => return Err(ResponseReadError::Incomplete),
        };
        let status = crate::protocol::StatusCode::parse(chunk).ok_or(ResponseReadError::Invalid)?;
        if let ResponseShape::Multiline = ResponseShape::for_status(request.kind(), status)? {
            return Ok(Self::Multiline {
                status,
                status_line_end: crate::protocol::StatusLineEnd::new(status_line_end),
            });
        }

        Ok(Self::SingleLine {
            status,
            status_line_end: crate::protocol::StatusLineEnd::new(status_line_end),
            framed: FramedSingleLineChunk {
                response: 0..status_line_end,
                next_response_input: status_line_end..chunk.len(),
            },
        })
    }
}

/// Classification retains its input and request-scoped shape. The buffer cannot
/// be replaced or mutated before the consuming transfer operation uses it.
/// Bytes removed when borrowed-stateful rewriting collapses a nonzero
/// article number to `0`, bounded by the maximum NNTP command/status line size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RewrittenStatusBytesRemoved(u16);

impl RewrittenStatusBytesRemoved {
    #[inline]
    const fn zero() -> Self {
        Self(0)
    }

    #[inline]
    fn from_removed(removed: usize) -> Self {
        Self(
            u16::try_from(removed)
                .expect("borrowed-stateful status line rewrite must fit within u16"),
        )
    }

    #[inline]
    const fn as_u64(self) -> u64 {
        self.0 as u64
    }
}

pub(crate) struct ClassifiedResponse {
    buffer: crate::pool::PooledBuffer,
    frame: Result<ResponseFrame, ResponseReadError>,
    kind: crate::protocol::RequestKind,
    rewritten_removed_bytes: RewrittenStatusBytesRemoved,
}

/// Owns a classified response and the backend connection that supplied it.
///
/// The response buffer and connection are deliberately moved together.  A
/// caller can inspect the classification, then consume the exchange through
/// `receive()`; it cannot pair the classified bytes with another connection
/// or forget which pool/window owns the continuation.
pub(crate) struct BackendResponseExchange<'pool> {
    conn: crate::pool::ConnectionGuard,
    response: ClassifiedResponse,
    pool: &'pool crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
}

/// Result of cleanly observing a framed backend response off its connection.
///
/// `wire_len` is the exact byte length of the observed response frame,
/// excluding any queued bytes belonging to subsequent pipelined responses.
pub(crate) struct ObservedExchange {
    pub(crate) conn: crate::pool::ConnectionGuard,
    pub(crate) wire_len: u64,
}

impl<'pool> BackendResponseExchange<'pool> {
    /// Consume queued bytes first and return the guard on any failure so the
    /// caller can apply its backend retirement policy.
    async fn read(
        mut conn: crate::pool::ConnectionGuard,
        request: &crate::protocol::RequestContext,
        buffer: crate::pool::PooledBuffer,
        pool: &'pool crate::pool::BufferPool,
        backend_id: crate::types::BackendId,
        mut deadline: StatusLineDeadline,
    ) -> Result<Self, Box<(crate::pool::ConnectionGuard, anyhow::Error)>> {
        match ClassifiedResponse::read_unbound_with_deadline(
            conn.framing_stream(FramerAccess(())),
            request,
            buffer,
            &mut deadline,
        )
        .await
        {
            Ok(mut response) => {
                if conn.is_borrowed_stateful() {
                    response.finalize_borrowed_stateful(request);
                }
                Ok(Self::new(conn, response, pool, backend_id))
            }
            Err(err) => Err(Box::new((conn, err))),
        }
    }

    fn new(
        conn: crate::pool::ConnectionGuard,
        response: ClassifiedResponse,
        pool: &'pool crate::pool::BufferPool,
        backend_id: crate::types::BackendId,
    ) -> Self {
        Self {
            conn,
            response,
            pool,
            backend_id,
        }
    }

    /// Construct an exchange for tests that inject an already-read response.
    /// Production callers must use `read` so the response and guard are bound
    /// by the same read operation.
    #[cfg(test)]
    pub(crate) fn new_for_test(
        conn: crate::pool::ConnectionGuard,
        response: ClassifiedResponse,
        pool: &'pool crate::pool::BufferPool,
        backend_id: crate::types::BackendId,
    ) -> Self {
        Self::new(conn, response, pool, backend_id)
    }

    pub(crate) fn status_code(&self) -> Option<crate::protocol::StatusCode> {
        self.response.status_code()
    }

    pub(crate) const fn backend_id(&self) -> crate::types::BackendId {
        self.backend_id
    }

    pub(crate) fn received_len(&self) -> usize {
        self.response.received_len()
    }

    /// Borrow a complete single-line payload before selecting its consuming
    /// operation. The bytes remain owned by this exchange and cannot be paired
    /// with another connection or response state.
    pub(crate) fn single_line_bytes(&self) -> Option<&[u8]> {
        self.response.single_line_bytes()
    }

    pub(crate) fn log_warnings(&self, client_addr: impl std::fmt::Display) {
        self.response.log_warnings(client_addr, self.backend_id);
    }

    /// Consuming the exchange prevents a second receive. The operation can
    /// only borrow this guard, so cancellation drops it with the exchange.
    /// On error the caller still needs the guard to choose a retirement policy.
    pub(crate) async fn receive<T, E>(
        mut self,
        operation: impl AsyncFnOnce(Receiving<'_>) -> Result<T, E>,
    ) -> (crate::pool::ConnectionGuard, Result<T, E>) {
        let receiving = self
            .response
            .receiving(&mut self.conn, self.pool, self.backend_id);
        let result = operation(receiving).await;
        assert!(
            result.is_err() || self.conn.response_is_complete(),
            "cannot release a backend exchange before completing its response"
        );
        (self.conn, result)
    }

    /// Keep unclassified input private even on the diagnostic path. A valid
    /// response must never be abandoned to run a health check on its body.
    #[cold]
    pub(crate) fn into_salvage_candidate(
        self,
        client: crate::types::ClientAddress,
        request: &crate::protocol::RequestContext,
    ) -> Option<crate::pool::SalvageCandidate> {
        if self.response.frame.is_ok() {
            self.conn.fail_backend();
            return None;
        }
        let borrowed_stateful = self.conn.is_borrowed_stateful();
        tracing::warn!(
            client = %client,
            backend = ?self.backend_id,
            command_verb = ?request.verb(),
            borrowed_stateful,
            first_bytes_hex = %super::backend::format_hex_preview(&self.response.buffer, 256),
            first_bytes_utf8 = %String::from_utf8_lossy(&self.response.buffer),
            "Backend returned invalid/unparseable response"
        );
        if borrowed_stateful {
            self.conn.fail_backend();
            return None;
        }
        Some(crate::pool::SalvageCandidate::new(
            self.conn,
            FramerAccess(()),
        ))
    }

    /// Retire an exchange whose response was never consumed.
    pub(crate) fn fail_backend(self) {
        self.conn.fail_backend();
    }

    /// Capture the framed response and return its connection only after the
    /// same exchange has proved that no response bytes remain queued.
    ///
    /// Consuming the exchange keeps response ownership, framing completion,
    /// and connection reuse in one operation. Any capture or framing failure
    /// retires the owning guard instead of allowing a caller to release an
    /// unfinished connection.
    pub(crate) async fn capture_isolated_and_reuse(self) -> anyhow::Result<CapturedResponse> {
        self.capture_isolated_and_reuse_with_limit(crate::constants::buffer::STANDALONE_CAPTURE_MAX)
            .await
    }

    /// Capture the framed response up to `max_bytes` wire bytes and return its
    /// connection only after the same exchange has proved that no response
    /// bytes remain queued.
    ///
    /// If the response exceeds `max_bytes`, the dirty connection is retired
    /// immediately without applying backend replacement cooldown.
    pub(crate) async fn capture_isolated_and_reuse_with_limit(
        self,
        max_bytes: usize,
    ) -> anyhow::Result<CapturedResponse> {
        let (mut connection, captured) = self
            .receive(async |response| response.capture_isolated_with_limit(max_bytes).await)
            .await;
        let captured = match captured {
            Ok(captured) => captured,
            Err(err) => {
                if matches!(
                    err.downcast_ref::<FramingError>(),
                    Some(FramingError::CapturedResponseTooLarge { .. })
                ) {
                    connection.fail_client();
                }
                return Err(err);
            }
        };
        // TLS or DEFLATE may have decoded bytes beyond this isolated read.
        // Keep the captured reply, but never lend the socket to another request.
        if connection.has_tls_buffered_plaintext() {
            connection.fail_client();
        } else {
            connection.complete_success();
        }
        Ok(captured)
    }

    /// Drain the framed response and return its completed connection and exact
    /// framed byte length to the caller's routing policy. The exchange owns
    /// failure cleanup; only a response proven complete can produce the
    /// returned guard.
    pub(crate) async fn observe_and_reuse(self) -> anyhow::Result<ObservedExchange> {
        let (conn, wire_len) = self
            .receive(async |response| response.observe().await)
            .await;
        Ok(ObservedExchange {
            conn,
            wire_len: wire_len?,
        })
    }

    #[cfg(test)]
    async fn write_for_test<W: AsyncWrite + Unpin>(
        self,
        writer: &mut W,
    ) -> (crate::pool::ConnectionGuard, u64) {
        let (conn, result) = self
            .receive(async |response| response.write(writer).await)
            .await;
        (conn, result.unwrap())
    }
}

impl ClassifiedResponse {
    async fn read_unbound_with_deadline<C: tokio::io::AsyncRead + Unpin>(
        conn: &mut C,
        request: &crate::protocol::RequestContext,
        mut buffer: crate::pool::PooledBuffer,
        deadline: &mut StatusLineDeadline,
    ) -> anyhow::Result<Self> {
        use crate::session::response_transfer::StatusLineReadError;
        let read = read_backend(conn, BackendInput::Prefix(&mut buffer), |bytes, scanned| {
            match ResponseFrame::parse(request, bytes, scanned) {
                Err(ResponseReadError::Incomplete) => Ok(None),
                Err(ResponseReadError::UnexpectedSuccess(status)) => anyhow::bail!(
                    "Unexpected {:?} response status: {}",
                    request.kind(),
                    status.as_u16()
                ),
                frame => Ok(Some(frame)),
            }
        });
        let frame = with_status_deadline(deadline, read)
            .await
            .map_err(|timeout| StatusLineTimeout {
                buffered_bytes: buffer.initialized(),
                timeout,
            })?
            .and_then(|frame| {
                frame.ok_or_else(|| {
                    let len = buffer.initialized();
                    if buffer.available_read_capacity() == 0 {
                        anyhow::anyhow!(
                            "Backend response exceeded the read buffer capacity ({len} bytes)"
                        )
                    } else {
                        anyhow::anyhow!(
                            "Backend EOF before complete backend response ({len} bytes)"
                        )
                    }
                })
            })
            .map_err(|err| StatusLineReadError::new(err, buffer.initialized() as u64))?;
        Ok(Self {
            buffer,
            frame,
            kind: request.kind(),
            rewritten_removed_bytes: RewrittenStatusBytesRemoved::zero(),
        })
    }

    #[cfg(any(test, response_contract))]
    pub(crate) async fn read_for_test<C: tokio::io::AsyncRead + Unpin>(
        conn: &mut C,
        request: &crate::protocol::RequestContext,
        buffer: crate::pool::PooledBuffer,
    ) -> anyhow::Result<Self> {
        let mut deadline = StatusLineDeadline::default_backend_read();
        Self::read_unbound_with_deadline(conn, request, buffer, &mut deadline).await
    }

    /// Bind the classified response to the same backend exchange that supplied
    /// its bytes. The resulting operation owns the only public path to
    /// forwarding, observation, or intentional capture.
    fn receiving<'a>(
        self,
        conn: &'a mut crate::pool::ConnectionGuard,
        pool: &'a crate::pool::BufferPool,
        backend_id: crate::types::BackendId,
    ) -> Receiving<'a> {
        Receiving {
            response: self,
            conn,
            pool,
            backend_id,
        }
    }

    pub(crate) fn status_code(&self) -> Option<crate::protocol::StatusCode> {
        match &self.frame {
            Ok(
                ResponseFrame::SingleLine { status, .. }
                | ResponseFrame::Multiline { status, .. }
                | ResponseFrame::PreframedMultiline { status, .. },
            ) => Some(*status),
            Err(_) => None,
        }
    }

    pub(crate) fn single_line_bytes(&self) -> Option<&[u8]> {
        match &self.frame {
            Ok(ResponseFrame::SingleLine { framed, .. }) => {
                Some(&self.buffer[framed.response.clone()])
            }
            Ok(ResponseFrame::Multiline { .. } | ResponseFrame::PreframedMultiline { .. })
            | Err(_) => None,
        }
    }

    pub(crate) fn received_len(&self) -> usize {
        self.buffer.len()
    }

    fn finalize_borrowed_stateful(&mut self, request: &crate::protocol::RequestContext) {
        let (status, status_line_end) = match &self.frame {
            Ok(ResponseFrame::SingleLine {
                status,
                status_line_end,
                ..
            })
            | Ok(ResponseFrame::Multiline {
                status,
                status_line_end,
            }) => (*status, *status_line_end),
            Ok(ResponseFrame::PreframedMultiline { .. }) | Err(_) => return,
        };
        if request.route_class() != crate::protocol::RequestRouteClass::ArticleByMessageId
            || !(220..=223).contains(&status.as_u16())
        {
            return;
        }
        let Some(span) =
            borrowed_nonzero_article_number_span(&self.buffer[..status_line_end.get()])
        else {
            return;
        };
        let removed = span.len() - 1;
        debug_assert_eq!(
            self.rewritten_removed_bytes,
            RewrittenStatusBytesRemoved::zero()
        );
        self.rewritten_removed_bytes = RewrittenStatusBytesRemoved::from_removed(removed);
        self.buffer.replace_leading_span_with_zero(span);
        match &mut self.frame {
            Ok(ResponseFrame::SingleLine {
                status_line_end,
                framed,
                ..
            }) => {
                *status_line_end =
                    crate::protocol::StatusLineEnd::new(status_line_end.get() - removed);
                framed.response = 0..(framed.response.end - removed);
                framed.next_response_input = (framed.next_response_input.start - removed)
                    ..(framed.next_response_input.end - removed);
            }
            Ok(
                ResponseFrame::Multiline {
                    status_line_end, ..
                }
                | ResponseFrame::PreframedMultiline {
                    status_line_end, ..
                },
            ) => {
                *status_line_end =
                    crate::protocol::StatusLineEnd::new(status_line_end.get() - removed);
            }
            Err(_) => {}
        }
    }

    pub(crate) fn log_warnings(
        &self,
        client_addr: impl std::fmt::Display,
        backend_id: crate::types::BackendId,
    ) {
        if let Err(ResponseReadError::Invalid) = self.frame {
            tracing::warn!(
                client = %client_addr,
                backend = ?backend_id,
                bytes = self.buffer.len(),
                first_bytes_hex = %crate::session::backend::format_hex_preview(&self.buffer, 256),
                "Backend returned invalid response"
            );
        }
    }

    pub(crate) fn require_isolated_single_line(&self) -> anyhow::Result<u64> {
        match &self.frame {
            Ok(ResponseFrame::SingleLine { framed, .. }) => {
                framed.require_isolated()?;
                Ok(framed.response.len() as u64)
            }
            Ok(ResponseFrame::Multiline { .. } | ResponseFrame::PreframedMultiline { .. }) => {
                anyhow::bail!("multiline response requires framer-owned completion")
            }
            Err(_) => anyhow::bail!("cannot complete an invalid backend response"),
        }
    }

    /// Complete a successfully isolated single-line response on its owning
    /// connection. Keeping the isolation check and guard transition together
    /// prevents callers from pairing an independent proof with a connection.
    fn complete_single_line(self, conn: &mut crate::pool::ConnectionGuard) -> anyhow::Result<u64> {
        let wire_len = self.require_isolated_single_line()?;
        conn.finish_frame(FramerAccess(()));
        Ok(wire_len)
    }

    #[cfg(any(test, response_contract))]
    fn stream_for_test<'a>(
        &'a mut self,
        conn: &'a mut crate::stream::ConnectionStream,
        pool: &'a crate::pool::BufferPool,
        backend_id: crate::types::BackendId,
    ) -> Result<StreamingResponse<'a>, crate::session::response_transfer::ResponseTransferError>
    {
        let frame = std::mem::replace(&mut self.frame, Err(ResponseReadError::Incomplete));
        StreamingResponse::from_classification(
            self.kind,
            frame,
            &mut self.buffer,
            conn,
            pool,
            backend_id,
        )
    }
}

/// A classified response and its owning backend exchange.
///
/// The borrow ties the response's continuation, pooled bytes, and connection
/// together until one consuming operation completes or retires the exchange.
pub(crate) struct Receiving<'a> {
    response: ClassifiedResponse,
    conn: &'a mut crate::pool::ConnectionGuard,
    pool: &'a crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
}

/// An intentionally captured response that retains the bytes produced by the
/// framer. The status, request shape, and owner travel together.
type CapturedResponse =
    crate::protocol::ArticleState<crate::protocol::FramedArticleState<crate::pool::PooledBuffer>>;

/// A retained response whose cache payload boundary was established by the
/// framer. The cache adapter receives this resource-bound state instead of
/// re-scanning the captured bytes for the multiline terminator.
pub(crate) type CapturedChunkedResponse = crate::protocol::ArticleState<
    crate::protocol::FramedArticleState<crate::pool::ChunkedResponse>,
>;

impl CapturedChunkedResponse {
    pub(crate) fn from_capture(
        kind: crate::protocol::RequestKind,
        status: crate::protocol::StatusCode,
        status_line_end: crate::protocol::StatusLineEnd,
        bytes: crate::pool::ChunkedResponse,
        payload_end: crate::cache::CachePayloadEnd,
    ) -> Self {
        let content_end = crate::protocol::ContentEnd::new(payload_end.as_usize());
        debug_assert!(payload_end.as_usize() <= bytes.len());
        let state = crate::protocol::ArticleState::new(crate::protocol::FramedArticleState::new(
            bytes,
            kind,
            status,
            status_line_end,
            content_end,
        ));
        debug_assert_eq!(state.content_end().get(), payload_end.as_usize());
        state
    }

    pub(crate) fn into_cache_ingest(self) -> crate::cache::FramedChunkedResponse {
        crate::cache::FramedChunkedResponse::from_article_state(self)
    }

    pub(crate) fn len(&self) -> usize {
        self.bytes().len()
    }
}

impl Receiving<'_> {
    fn stream(
        &mut self,
    ) -> Result<StreamingResponse<'_>, crate::session::response_transfer::ResponseTransferError>
    {
        let Self {
            response,
            conn,
            pool,
            backend_id,
        } = self;
        let frame = std::mem::replace(&mut response.frame, Err(ResponseReadError::Incomplete));
        StreamingResponse::from_classification(
            response.kind,
            frame,
            &mut response.buffer,
            conn.framing_stream(FramerAccess(())),
            pool,
            *backend_id,
        )
    }

    #[must_use]
    pub(crate) fn status_code(&self) -> Option<crate::protocol::StatusCode> {
        self.response.status_code()
    }

    fn isolated(&mut self) -> anyhow::Result<StreamingResponse<'_>> {
        if let Ok(ResponseFrame::SingleLine { framed, .. }) = &self.response.frame {
            framed.require_isolated()?;
        }
        let mut stream = self.stream()?;
        if let ResponseWindow::Complete(chunk) = &stream.cursor.frame
            && !chunk.next_response_input.is_empty()
        {
            return Err(isolated_multiline_error(
                FramingError::UnexpectedTrailingResponseBytes,
            ));
        }
        stream.cursor.packed_policy = PackedPendingBytesPolicy::Reject;
        Ok(stream)
    }

    pub(crate) async fn capture_isolated_with_limit(
        mut self,
        max_bytes: usize,
    ) -> anyhow::Result<CapturedResponse> {
        let mut stream = self.isolated()?;
        let ResponseMetadata {
            kind,
            status,
            status_line_end,
        } = stream.metadata;
        let capture = match stream.shape {
            ResponseShape::SingleLine => {
                ensure_capture_len_with_limit(self.response.buffer.initialized(), max_bytes)
                    .map_err(isolated_multiline_error)?;
                self.response.buffer
            }
            ResponseShape::Multiline => {
                let mut capture = stream.pool.acquire_capture();
                stream
                    .capture_payload_into(&mut capture, kind, status_line_end, max_bytes)
                    .await?;
                capture
            }
        };
        self.conn.finish_frame(FramerAccess(()));
        let content_end = crate::protocol::ContentEnd::new(capture.initialized());
        Ok(crate::protocol::ArticleState::new(
            crate::protocol::FramedArticleState::new(
                capture,
                kind,
                status,
                status_line_end,
                content_end,
            ),
        ))
    }

    pub(crate) async fn capture_isolated_chunked_optional(
        mut self,
        captured: &mut crate::pool::ChunkedResponse,
    ) -> anyhow::Result<(u64, Option<CapturedChunkedResponse>)> {
        let mut stream = self.isolated()?;
        anyhow::ensure!(
            matches!(stream.shape, ResponseShape::Multiline),
            "isolated multiline capture requires a multiline response"
        );
        let (wire_len, retained) = stream
            .capture_chunked_optional(captured, MAX_CAPTURED_MULTILINE_RESPONSE_BYTES)
            .await?;
        let captured = retained.map(|end| stream.captured(captured, end));
        self.conn.finish_frame(FramerAccess(()));
        Ok((wire_len, captured))
    }

    pub(crate) async fn observe_isolated(mut self) -> anyhow::Result<u64> {
        let wire_len = self.isolated()?.observe().await?;
        self.conn.finish_frame(FramerAccess(()));
        Ok(wire_len)
    }

    pub(crate) fn complete_single_line(self) -> anyhow::Result<u64> {
        let Self { response, conn, .. } = self;
        response.complete_single_line(conn)
    }

    #[cfg(test)]
    pub(crate) async fn write<W: AsyncWrite + Unpin>(
        self,
        writer: &mut W,
    ) -> Result<u64, crate::session::response_transfer::ResponseTransferError> {
        let mut progress = crate::session::response_transfer::TransferProgress::default();
        self.write_with_progress(writer, &mut progress).await
    }

    pub(crate) async fn write_with_progress<W: AsyncWrite + Unpin>(
        self,
        writer: &mut W,
        progress: &mut crate::session::response_transfer::TransferProgress,
    ) -> Result<u64, crate::session::response_transfer::ResponseTransferError> {
        let mut receiving = self;
        let rewritten_removed = receiving.response.rewritten_removed_bytes.as_u64();
        let (result, completed) = {
            let mut streaming = receiving.stream()?;
            streaming.bytes_received = streaming.bytes_received.saturating_add(rewritten_removed);
            progress.set_backend_read(streaming.bytes_received);
            let result = streaming.write_with_progress(writer, progress).await;
            let completed = streaming.is_complete();
            (result, completed)
        };
        if completed {
            receiving.conn.finish_frame(FramerAccess(()));
        }
        let stats = result?;
        stats.record();
        Ok(stats.bytes_written_u64())
    }

    pub(crate) async fn observe(
        self,
    ) -> Result<u64, crate::session::response_transfer::ResponseTransferError> {
        let mut receiving = self;
        let wire_len = receiving.stream()?.observe().await?;
        receiving.conn.finish_frame(FramerAccess(()));
        Ok(wire_len)
    }

    pub(crate) async fn capture_and_write_with_progress<W: AsyncWrite + Unpin>(
        self,
        writer: &mut W,
        captured: &mut crate::pool::ChunkedResponse,
        progress: &mut crate::session::response_transfer::TransferProgress,
    ) -> Result<
        (u64, Option<CapturedChunkedResponse>),
        crate::session::response_transfer::ResponseTransferError,
    > {
        let mut receiving = self;
        let rewritten_removed = receiving.response.rewritten_removed_bytes.as_u64();
        let (result, completed) = {
            let mut streaming = receiving.stream()?;
            streaming.bytes_received = streaming.bytes_received.saturating_add(rewritten_removed);
            progress.set_backend_read(streaming.bytes_received);
            let result = streaming
                .capture_and_write_with_progress(
                    writer,
                    captured,
                    MAX_CAPTURED_MULTILINE_RESPONSE_BYTES,
                    progress,
                )
                .await;
            let completed = streaming.is_complete();
            (result, completed)
        };
        if completed {
            receiving.conn.finish_frame(FramerAccess(()));
        }
        let result = result?;
        Ok(result)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ResponseReadError {
    Incomplete,
    Invalid,
    UnexpectedSuccess(crate::protocol::StatusCode),
}

#[cfg(test)]
pub(crate) async fn capture_isolated_multiline_response(
    conn: &mut crate::stream::ConnectionStream,
    io_buffer: &mut crate::pool::PooledBuffer,
    capture: &mut crate::pool::PooledBuffer,
) -> anyhow::Result<()> {
    let pool = crate::pool::BufferPool::new(crate::types::BufferSize::try_new(4096).unwrap(), 1);
    StreamingResponse::isolated_for_test(conn, io_buffer, &pool)
        .map_err(isolated_multiline_error)?
        .capture_into(capture, crate::constants::buffer::STANDALONE_CAPTURE_MAX)
        .await
}

impl<'a> StreamingResponse<'a> {
    // Split-point tests can start before even one byte of the status is available.
    #[cfg(test)]
    fn isolated_for_test(
        conn: &'a mut crate::stream::ConnectionStream,
        io_buffer: &'a mut crate::pool::PooledBuffer,
        pool: &'a crate::pool::BufferPool,
    ) -> Result<Self, FramingError> {
        Ok(Self {
            bytes_received: io_buffer.initialized() as u64,
            cursor: ResponseCursor::begin(conn, io_buffer, PackedPendingBytesPolicy::Reject)?,
            pool,
            backend_id: crate::types::BackendId::from_index(0),
            metadata: ResponseMetadata {
                kind: crate::protocol::RequestKind::Article,
                status: crate::protocol::StatusCode::new(220),
                status_line_end: crate::protocol::StatusLineEnd::new(0),
            },
            shape: ResponseShape::Multiline,
            retained_append_attempted: false,
            timing: BodyTransferTiming::default(),
            progress: BodyReadProgress::default(),
        })
    }

    async fn capture_payload_into(
        &mut self,
        capture: &mut crate::pool::PooledBuffer,
        kind: crate::protocol::RequestKind,
        status_line_end: crate::protocol::StatusLineEnd,
        max_bytes: usize,
    ) -> anyhow::Result<()> {
        self.capture_into(capture, max_bytes).await?;
        // RFC 3977 §§3.1.1 and 9.7. The dot line is framing. The empty
        // line between headers and body belongs to ARTICLE, even when
        // no body lines follow. Keep the client's existing convention of
        // omitting the final line ending on nonempty content.
        let payload_end = capture
            .initialized()
            .checked_sub(DOT_TERMINATOR.len())
            .ok_or_else(|| isolated_multiline_error(FramingError::InvalidFrameMetadata))?;
        let payload = capture
            .get(status_line_end.get()..payload_end)
            .ok_or_else(|| isolated_multiline_error(FramingError::InvalidFrameMetadata))?;
        let empty_article = kind == crate::protocol::RequestKind::Article
            && (payload == b"\r\n" || payload.ends_with(b"\r\n\r\n"))
            && captured_article_payload_sections(payload).is_some_and(|(_, body)| body.is_empty());
        let content_end = if payload.is_empty() || empty_article {
            payload_end
        } else {
            payload_end
                .checked_sub(crate::protocol::CRLF.len())
                .filter(|end| *end >= status_line_end.get())
                .ok_or_else(|| isolated_multiline_error(FramingError::InvalidFrameMetadata))?
        };
        capture.expose_initialized_range_without_copying(0..content_end);
        Ok(())
    }

    async fn capture_into(
        &mut self,
        capture: &mut crate::pool::PooledBuffer,
        max_bytes: usize,
    ) -> anyhow::Result<()> {
        self.transfer(
            Delivery::<tokio::io::Sink>::Contiguous { capture, max_bytes },
            &mut Default::default(),
        )
        .await
        .map_err(|err| match err {
            TransferError::Io(error) => error,
            other => other.into(),
        })?;
        Ok(())
    }

    async fn capture_chunked_optional(
        &mut self,
        response: &mut crate::pool::ChunkedResponse,
        limit: usize,
    ) -> anyhow::Result<(u64, Option<crate::cache::CachePayloadEnd>)> {
        response.clear();
        self.transfer(
            Delivery::<tokio::io::Sink>::Retain {
                response,
                limit,
                writer: None,
            },
            &mut Default::default(),
        )
        .await?;
        Ok((self.bytes_received, self.payload_end(response)))
    }
}

use crate::session::response_transfer::{ResponseTransferError as TransferError, TransferProgress};

enum Delivery<'a, W> {
    Forward(&'a mut W),
    Discard,
    Contiguous {
        capture: &'a mut crate::pool::PooledBuffer,
        max_bytes: usize,
    },
    Retain {
        response: &'a mut crate::pool::ChunkedResponse,
        limit: usize,
        writer: Option<&'a mut W>,
    },
}

#[cfg(test)]
async fn capture_response(
    request: &crate::protocol::RequestContext,
    io_buffer: crate::pool::PooledBuffer,
    conn: &mut crate::stream::ConnectionStream,
    response: &mut crate::pool::ChunkedResponse,
    pool: &crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
) -> Result<(), crate::session::response_transfer::ResponseTransferError> {
    ClassifiedResponse::read_for_test(conn, request, io_buffer)
        .await
        .map_err(crate::session::response_transfer::ResponseTransferError::Io)?
        .stream_for_test(conn, pool, backend_id)?
        .capture(response)
        .await
}

/// One response operation owns the matching scanner and exclusive I/O window.
/// No continuation or response range escapes independently of these resources.
struct StreamingResponse<'a> {
    cursor: ResponseCursor<'a>,
    pool: &'a crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
    metadata: ResponseMetadata,
    shape: ResponseShape,
    bytes_received: u64,
    retained_append_attempted: bool,
    #[cfg(test)]
    timing: BodyTransferTiming,
    progress: BodyReadProgress,
}

#[derive(Clone, Copy)]
struct ResponseMetadata {
    kind: crate::protocol::RequestKind,
    status: crate::protocol::StatusCode,
    status_line_end: crate::protocol::StatusLineEnd,
}

enum ResponseShape {
    SingleLine,
    Multiline,
}

impl ResponseShape {
    // RFC 3977 §6.2. Treating a different successful transfer as a single
    // line would let its body answer the next request on this socket.
    fn for_status(
        kind: crate::protocol::RequestKind,
        status: crate::protocol::StatusCode,
    ) -> Result<Self, ResponseReadError> {
        use crate::protocol::RequestKind::{Article, Body, Head, Stat};
        if crate::protocol::request_kind_has_response_body(kind, status) {
            return Ok(Self::Multiline);
        }
        if (200..300).contains(&status.as_u16())
            && match kind {
                Article | Body | Head => true,
                Stat => status.as_u16() != crate::protocol::codes::ARTICLE_EXISTS,
                _ => false,
            }
        {
            return Err(ResponseReadError::UnexpectedSuccess(status));
        }
        Ok(Self::SingleLine)
    }
}

impl<'a> StreamingResponse<'a> {
    fn is_complete(&self) -> bool {
        matches!(self.cursor.frame, ResponseWindow::Complete(_))
    }

    fn from_classification(
        kind: crate::protocol::RequestKind,
        classification: Result<ResponseFrame, ResponseReadError>,
        io_buffer: &'a mut crate::pool::PooledBuffer,
        conn: &'a mut crate::stream::ConnectionStream,
        pool: &'a crate::pool::BufferPool,
        backend_id: crate::types::BackendId,
    ) -> Result<Self, crate::session::response_transfer::ResponseTransferError> {
        let (shape, metadata, cursor, retained_append_attempted) =
            match classification.map_err(|err| {
                crate::session::response_transfer::ResponseTransferError::Io(anyhow::anyhow!(
                    "Failed to frame response: {err:?}"
                ))
            })? {
                ResponseFrame::SingleLine {
                    status,
                    status_line_end,
                    framed,
                } => (
                    ResponseShape::SingleLine,
                    ResponseMetadata {
                        kind,
                        status,
                        status_line_end,
                    },
                    ResponseCursor {
                        conn,
                        io_buffer,
                        framer: MultilineFramer::default(),
                        frame: ResponseWindow::Complete(CompleteResponseWindow {
                            response: framed.response,
                            next_response_input: framed.next_response_input,
                        }),
                        packed_policy: PackedPendingBytesPolicy::Allow,
                    },
                    false,
                ),
                ResponseFrame::Multiline {
                    status,
                    status_line_end,
                } => (
                    ResponseShape::Multiline,
                    ResponseMetadata {
                        kind,
                        status,
                        status_line_end,
                    },
                    ResponseCursor::begin_after_status_line(
                        conn,
                        io_buffer,
                        status_line_end,
                        PackedPendingBytesPolicy::Allow,
                    )
                    .map_err(|error| {
                        crate::session::response_transfer::ResponseTransferError::Io(
                            isolated_multiline_error(error),
                        )
                    })?,
                    false,
                ),
                ResponseFrame::PreframedMultiline {
                    status,
                    status_line_end,
                    framer,
                    window,
                    retained_append_attempted,
                } => (
                    ResponseShape::Multiline,
                    ResponseMetadata {
                        kind,
                        status,
                        status_line_end,
                    },
                    ResponseCursor {
                        conn,
                        io_buffer,
                        framer,
                        frame: window,
                        packed_policy: PackedPendingBytesPolicy::Allow,
                    },
                    retained_append_attempted,
                ),
            };
        let bytes_received = match &cursor.frame {
            ResponseWindow::Complete(chunk) => chunk.response.len() as u64,
            ResponseWindow::Incomplete(chunk) => chunk.response.len() as u64,
        };
        Ok(Self {
            cursor,
            pool,
            backend_id,
            metadata,
            shape,
            bytes_received,
            retained_append_attempted,
            #[cfg(test)]
            timing: BodyTransferTiming::default(),
            progress: BodyReadProgress::default(),
        })
    }

    /// Only newly appended bytes enter the scanner. Translation back into the
    /// visible window happens while the append result still borrows that window.
    async fn append_to_retained_prefix_if_writable(
        &mut self,
    ) -> Result<(), crate::session::response_transfer::ResponseTransferError> {
        if self.retained_append_attempted {
            return Ok(());
        }
        match &self.cursor.frame {
            ResponseWindow::Complete(_) => return Ok(()),
            ResponseWindow::Incomplete(_) => {}
        };
        if self
            .cursor
            .io_buffer
            .should_flush_retained_instead_of_compacting()
        {
            self.retained_append_attempted = true;
            return Ok(());
        }
        let Some(permit) = self.cursor.io_buffer.retained_append_permit() else {
            return Ok(());
        };
        self.retained_append_attempted = true;
        let appended = match self
            .progress
            .read_with_timeout(
                #[cfg(test)]
                &mut self.timing,
                permit.read(self.cursor.conn),
                self.backend_id,
                self.bytes_received,
            )
            .await?
        {
            crate::pool::AppendOutcome::Data(appended) => appended,
            crate::pool::AppendOutcome::Eof(buffer) => {
                let _ = buffer;
                return Err(
                    crate::session::response_transfer::ResponseTransferError::BackendEof {
                        backend_id: self.backend_id,
                        bytes_received: self.bytes_received,
                    },
                );
            }
        };
        let new_len = appended.as_new_bytes().len();
        self.cursor.frame = self
            .cursor
            .framer
            .split_appended(appended, self.cursor.packed_policy)
            .expect("pending bytes policy cannot reject trailing bytes");
        let leftover_len = match &self.cursor.frame {
            ResponseWindow::Complete(chunk) => chunk.next_response_input.len(),
            ResponseWindow::Incomplete(_) => 0,
        };
        self.bytes_received = self
            .bytes_received
            .saturating_add(new_len.saturating_sub(leftover_len) as u64);
        self.progress.record_chunk_progress(
            new_len,
            self.is_complete(),
            self.backend_id,
            self.bytes_received,
        )?;
        Ok(())
    }

    async fn read_next_chunk(
        &mut self,
    ) -> Result<(), crate::session::response_transfer::ResponseTransferError> {
        let read = self
            .progress
            .read_with_timeout(
                #[cfg(test)]
                &mut self.timing,
                read_backend_packet(self.cursor.conn, self.cursor.io_buffer),
                self.backend_id,
                self.bytes_received,
            )
            .await?;
        if read == 0 {
            return Err(
                crate::session::response_transfer::ResponseTransferError::BackendEof {
                    backend_id: self.backend_id,
                    bytes_received: self.bytes_received,
                },
            );
        }
        self.cursor.frame_next_chunk().map_err(|error| {
            crate::session::response_transfer::ResponseTransferError::Io(isolated_multiline_error(
                error,
            ))
        })?;
        let leftover_len = match &self.cursor.frame {
            ResponseWindow::Complete(chunk) => chunk.next_response_input.len(),
            ResponseWindow::Incomplete(_) => 0,
        };
        self.bytes_received = self
            .bytes_received
            .saturating_add(read.saturating_sub(leftover_len) as u64);
        self.progress.record_chunk_progress(
            read,
            self.is_complete(),
            self.backend_id,
            self.bytes_received,
        )?;
        Ok(())
    }

    async fn observe(&mut self) -> Result<u64, TransferError> {
        self.transfer(
            Delivery::<tokio::io::Sink>::Discard,
            &mut Default::default(),
        )
        .await?;
        Ok(self.bytes_received)
    }

    #[cfg(test)]
    async fn write<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
    ) -> Result<ResponseWriteStats, crate::session::response_transfer::ResponseTransferError> {
        let mut progress = crate::session::response_transfer::TransferProgress::default();
        self.write_with_progress(writer, &mut progress).await
    }

    async fn write_with_progress<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
        progress: &mut crate::session::response_transfer::TransferProgress,
    ) -> Result<ResponseWriteStats, crate::session::response_transfer::ResponseTransferError> {
        let res = self.append_to_retained_prefix_if_writable().await;
        progress.set_backend_read(self.bytes_received);
        res?;
        self.transfer(Delivery::Forward(writer), progress).await
    }

    /// Every buffered response has one continuation. A retention overflow changes
    /// the destination, and a failed client write drains the same frame in place.
    async fn transfer<W: AsyncWrite + Unpin>(
        &mut self,
        mut delivery: Delivery<'_, W>,
        progress: &mut TransferProgress,
    ) -> Result<ResponseWriteStats, TransferError> {
        let mut stats = ResponseWriteStats::default();
        let mut client_error = None;
        let result = loop {
            progress.set_backend_read(self.bytes_received);
            let range = match &self.cursor.frame {
                ResponseWindow::Complete(chunk) => chunk.response.clone(),
                ResponseWindow::Incomplete(chunk) => chunk.response.clone(),
            };
            if let Delivery::Retain {
                response,
                limit,
                writer,
            } = &mut delivery
                && matches!(self.shape, ResponseShape::Multiline)
                && capture_would_exceed_limit(response.len(), range.len(), *limit)
            {
                response.clear();
                delivery = match writer.take() {
                    Some(writer) => Delivery::Forward(writer),
                    None => Delivery::Discard,
                };
            }

            let buffer = &mut *self.cursor.io_buffer;
            let mut retain = None;
            match &mut delivery {
                Delivery::Discard => {}
                Delivery::Contiguous { capture, max_bytes } => {
                    let next_len = capture.initialized().saturating_add(range.len());
                    if next_len > *max_bytes {
                        capture.clear();
                        break Err(TransferError::Io(isolated_multiline_error(
                            FramingError::CapturedResponseTooLarge {
                                bytes: next_len,
                                max: *max_bytes,
                            },
                        )));
                    }
                    capture.extend_from_slice(&buffer[range]);
                }
                Delivery::Retain {
                    response,
                    writer: None,
                    ..
                } => retain = Some(&mut **response),
                Delivery::Retain {
                    response,
                    writer: Some(writer),
                    ..
                } => {
                    #[cfg(test)]
                    let started = tokio::time::Instant::now();
                    let write = crate::session::response_transfer::write_all_counting(
                        *writer,
                        &buffer[range],
                    )
                    .await;
                    #[cfg(test)]
                    {
                        self.timing.client_write_wait += started.elapsed();
                    }
                    match write {
                        Ok(written) => {
                            progress.add_client_written(written as u64);
                            stats.add_chunk(written);
                            retain = Some(&mut **response);
                        }
                        Err((written, error)) => {
                            progress.add_client_written(written as u64);
                            response.clear();
                            client_error = Some(error);
                        }
                    }
                }
                Delivery::Forward(writer) => {
                    #[cfg(test)]
                    let started = tokio::time::Instant::now();
                    if let ResponseWindow::Complete(chunk) = &mut self.cursor.frame {
                        stats += chunk
                            .write_from(*writer, buffer, self.cursor.conn, self.pool, progress)
                            .await?;
                        #[cfg(test)]
                        {
                            self.timing.client_write_wait += started.elapsed();
                            stats.timing = self.timing;
                        }
                        return Ok(stats);
                    }
                    let write = crate::session::response_transfer::write_all_counting(
                        *writer,
                        &buffer[range],
                    )
                    .await;
                    #[cfg(test)]
                    {
                        self.timing.client_write_wait += started.elapsed();
                    }
                    match write {
                        Ok(written) => {
                            progress.add_client_written(written as u64);
                            stats.add_chunk(written);
                        }
                        Err((written, error)) => {
                            progress.add_client_written(written as u64);
                            client_error = Some(error);
                        }
                    }
                }
            }
            if client_error
                .as_ref()
                .is_some_and(crate::stream::write_idle::is_pipeline_stall)
            {
                if let ResponseWindow::Complete(chunk) = &mut self.cursor.frame {
                    let cleanup = chunk.finish(buffer, self.cursor.conn, self.pool, None);
                    return Err(TransferError::from_client_write_after_cleanup(
                        client_error.unwrap(),
                        cleanup,
                    ));
                }
                return Err(TransferError::ClientWriteUnpreserved(client_error.unwrap()));
            }
            match &mut self.cursor.frame {
                ResponseWindow::Complete(chunk) => {
                    break chunk.finish(buffer, self.cursor.conn, self.pool, retain);
                }
                ResponseWindow::Incomplete(chunk) => {
                    if let Some(response) = retain {
                        chunk.push_buffer_to(response, self.pool, buffer);
                    }
                }
            }
            if client_error.is_some() {
                delivery = Delivery::Discard;
            }
            if let Err(error) = self.read_next_chunk().await {
                progress.set_backend_read(self.bytes_received);
                break Err(error);
            }
        };
        if let Some(error) = client_error {
            return Err(TransferError::from_client_write_after_cleanup(
                error, result,
            ));
        }
        result.map_err(|err| {
            if stats.bytes_written > 0 {
                err.after_client_delivery()
            } else {
                err
            }
        })?;
        #[cfg(test)]
        {
            stats.timing = self.timing;
        }
        Ok(stats)
    }

    fn payload_end(
        &self,
        response: &crate::pool::ChunkedResponse,
    ) -> Option<crate::cache::CachePayloadEnd> {
        if response.is_empty() {
            return None;
        }
        let end = match self.shape {
            ResponseShape::SingleLine => response.len(),
            ResponseShape::Multiline => response.len().checked_sub(DOT_TERMINATOR.len())?,
        };
        crate::cache::CachePayloadEnd::new(end, response.len())
    }

    fn captured(
        &self,
        response: &mut crate::pool::ChunkedResponse,
        end: crate::cache::CachePayloadEnd,
    ) -> CapturedChunkedResponse {
        CapturedChunkedResponse::from_capture(
            self.metadata.kind,
            self.metadata.status,
            self.metadata.status_line_end,
            std::mem::take(response),
            end,
        )
    }

    #[cfg(test)]
    async fn capture_and_write<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
        response: &mut crate::pool::ChunkedResponse,
        retention_limit: usize,
    ) -> Result<
        (u64, Option<CapturedChunkedResponse>),
        crate::session::response_transfer::ResponseTransferError,
    > {
        let mut progress = crate::session::response_transfer::TransferProgress::default();
        self.capture_and_write_with_progress(writer, response, retention_limit, &mut progress)
            .await
    }

    async fn capture_and_write_with_progress<W: AsyncWrite + Unpin>(
        &mut self,
        writer: &mut W,
        response: &mut crate::pool::ChunkedResponse,
        retention_limit: usize,
        progress: &mut crate::session::response_transfer::TransferProgress,
    ) -> Result<
        (u64, Option<CapturedChunkedResponse>),
        crate::session::response_transfer::ResponseTransferError,
    > {
        response.clear();
        let stats = match self
            .transfer(
                Delivery::Retain {
                    response,
                    limit: retention_limit,
                    writer: Some(writer),
                },
                progress,
            )
            .await
        {
            Ok(stats) => stats,
            Err(err) => {
                response.clear();
                return Err(err);
            }
        };
        let captured = self
            .payload_end(response)
            .map(|end| self.captured(response, end));
        stats.record();
        Ok((stats.bytes_written_u64(), captured))
    }

    #[cfg(test)]
    async fn capture(
        mut self,
        response: &mut crate::pool::ChunkedResponse,
    ) -> Result<(), TransferError> {
        response.clear();
        self.transfer(
            Delivery::<tokio::io::Sink>::Retain {
                response,
                limit: usize::MAX,
                writer: None,
            },
            &mut Default::default(),
        )
        .await?;
        if matches!(self.shape, ResponseShape::Multiline) {
            ensure_capture_len(response.len())
                .map_err(|err| TransferError::Io(isolated_multiline_error(err)))?;
        }
        Ok(())
    }
}

#[cfg(test)]
async fn write_response_with_stats<W: AsyncWrite + Unpin>(
    request: &crate::protocol::RequestContext,
    buffer: crate::pool::PooledBuffer,
    conn: &mut crate::stream::ConnectionStream,
    writer: &mut W,
    pool: &crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
) -> Result<ResponseWriteStats, crate::session::response_transfer::ResponseTransferError> {
    ClassifiedResponse::read_for_test(conn, request, buffer)
        .await
        .map_err(crate::session::response_transfer::ResponseTransferError::Io)?
        .stream_for_test(conn, pool, backend_id)
        .expect("classified response should stream")
        .write(writer)
        .await
        .inspect(|stats| stats.record())
}

#[cfg(test)]
async fn write_response<W: AsyncWrite + Unpin>(
    request: &crate::protocol::RequestContext,
    buffer: crate::pool::PooledBuffer,
    conn: &mut crate::stream::ConnectionStream,
    writer: &mut W,
    pool: &crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
) -> Result<u64, crate::session::response_transfer::ResponseTransferError> {
    write_response_with_stats(request, buffer, conn, writer, pool, backend_id)
        .await
        .map(ResponseWriteStats::bytes_written_u64)
}

impl MultilineFramer {
    fn frame_with_policy(
        &mut self,
        chunk: &[u8],
        suffix_policy: PackedPendingBytesPolicy,
    ) -> Result<ResponseWindow, FramingError> {
        self.split_chunk(chunk, suffix_policy)
            .map(|progress| progress.in_window(WindowOffset::new(0), chunk.len()))
    }

    #[cfg(test)]
    fn frame_multiline_chunk(&mut self, chunk: &[u8]) -> ResponseWindow {
        self.frame_with_policy(chunk, PackedPendingBytesPolicy::Allow)
            .expect("pending bytes policy cannot reject trailing bytes")
    }

    /// Frame bytes appended to a retained response window.
    ///
    /// The append result owns the same buffer that supplied the bytes and
    /// records the logical end before the read. Consuming it prevents a
    /// stale appended view from surviving the framing transition. Keeping
    /// coordinate translation here also prevents a caller from pairing an
    /// arbitrary origin with an unrelated appended slice.
    fn split_appended(
        &mut self,
        appended: crate::pool::buffer::AppendedRead<'_>,
        suffix_policy: PackedPendingBytesPolicy,
    ) -> Result<ResponseWindow, FramingError> {
        let origin = WindowOffset::new(appended.previous_len());
        let new_bytes = appended.as_new_bytes();
        self.split_chunk(new_bytes, suffix_policy)
            .map(|progress| progress.in_window(origin, origin.get() + new_bytes.len()))
    }

    /// Zero padding cannot participate in a terminator, so the last four
    /// bytes carry all the state even before the first full window.
    #[inline]
    fn update(&mut self, chunk: &[u8]) {
        let [_, b, c, d] = self.data;
        self.data = match *chunk {
            [.., w, x, y, z] => [w, x, y, z],
            [x, y, z] => [d, x, y, z],
            [y, z] => [c, d, y, z],
            [z] => [b, c, d, z],
            [] => return,
        };
    }

    fn split_chunk(
        &mut self,
        chunk: &[u8],
        suffix_policy: PackedPendingBytesPolicy,
    ) -> Result<ChunkProgress, FramingError> {
        // RFC 3977 §3.1.1 makes the first dot-only line final. Even a
        // malformed next status belongs to the next request, independent
        // of how TCP or TLS divided the two replies.
        let Some(end) = self.advance_to_next_terminator_end(chunk) else {
            return Ok(ChunkProgress::Incomplete);
        };
        if end != chunk.len() && suffix_policy == PackedPendingBytesPolicy::Reject {
            return Err(FramingError::UnexpectedTrailingResponseBytes);
        }
        Ok(ChunkProgress::Complete(CompleteChunk {
            consumed: ChunkConsumed(end),
        }))
    }

    // When two terminators overlap, the one consuming fewer new bytes wins.
    #[inline]
    fn find_spanning_terminator(&self, chunk: &[u8]) -> Option<usize> {
        match (self.data, chunk) {
            ([.., b'\r', b'\n', b'.', b'\r'], [b'\n', ..]) => Some(1),
            ([.., b'\r', b'\n', b'.'], [b'\r', b'\n', ..]) => Some(2),
            ([.., b'\r', b'\n'], [b'.', b'\r', b'\n', ..]) => Some(3),
            ([.., b'\r'], [b'\n', b'.', b'\r', b'\n', ..]) => Some(4),
            _ => None,
        }
    }

    /// Return the earliest terminator end offset touching the current chunk.
    ///
    /// Includes terminators split across the framer's prior tail and `chunk`.
    #[must_use]
    fn next_terminator_end(&self, chunk: &[u8]) -> Option<usize> {
        // A spanning hit always ends within the first 4 bytes of `chunk`, while an
        // in-chunk terminator must end at byte 5 or later, so spanning-first is
        // also earliest-first.
        self.find_spanning_terminator(chunk)
            .or_else(|| first_terminator_end(chunk))
    }

    /// Return the earliest terminator end offset, updating rolling state on miss.
    ///
    /// If no terminator is found, this appends `chunk` into the framer's rolling
    /// tail so a split terminator can be detected when the next chunk arrives.
    ///
    /// If a terminator is found, the framer is intentionally left unchanged. Callers
    /// should stop using this framer instance after `Some(_)` and start a fresh one
    /// for the next response.
    #[must_use]
    fn advance_to_next_terminator_end(&mut self, chunk: &[u8]) -> Option<usize> {
        let pos = self.next_terminator_end(chunk);
        if pos.is_none() {
            self.update(chunk);
        }
        pos
    }
}

fn borrowed_nonzero_article_number_span(status_line: &[u8]) -> Option<Range<usize>> {
    let after_code = status_line.get(3..)?;
    if after_code.first() != Some(&b' ') {
        return None;
    }
    let ws_len = after_code.iter().position(|byte| *byte != b' ')?;
    let num_start = 3 + ws_len;
    let num_len = status_line[num_start..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if num_len == 0 {
        return None;
    }
    let num_end = num_start + num_len;
    if status_line.get(num_end) != Some(&b' ') {
        return None;
    }
    if &status_line[num_start..num_end] == b"0" {
        return None;
    }
    Some(num_start..num_end)
}

fn isolated_multiline_error(err: FramingError) -> anyhow::Error {
    anyhow::Error::new(err)
}

#[cfg(test)]
fn ensure_capture_len(len: usize) -> Result<(), FramingError> {
    ensure_capture_len_with_limit(len, MAX_CAPTURED_MULTILINE_RESPONSE_BYTES)
}

fn ensure_capture_len_with_limit(len: usize, max: usize) -> Result<(), FramingError> {
    if len > max {
        return Err(FramingError::CapturedResponseTooLarge { bytes: len, max });
    }
    Ok(())
}

fn capture_would_exceed_limit(current_len: usize, next_len: usize, max: usize) -> bool {
    ensure_capture_len_with_limit(current_len.saturating_add(next_len), max).is_err()
}

#[must_use]
fn complete_multiline_payload_split(payload: &[u8]) -> Option<CompleteMultilinePayloadSplit> {
    if payload == b".\r\n" {
        return Some(CompleteMultilinePayloadSplit::new(0..0, 0..3));
    }
    let mut framer = MultilineFramer::default();
    match framer.split_chunk(payload, PackedPendingBytesPolicy::Reject) {
        Ok(ChunkProgress::Complete(complete)) => {
            let response_end = complete.consumed.0;
            let body_end = response_end.checked_sub(DOT_TERMINATOR.len())?;
            let terminator_start = response_end.checked_sub(DOT_TERMINATOR.len())?;
            Some(CompleteMultilinePayloadSplit::new(
                0..body_end,
                terminator_start..response_end,
            ))
        }
        Ok(ChunkProgress::Incomplete) | Err(_) => None,
    }
}

#[must_use]
fn complete_multiline_payload_body(payload: &[u8]) -> Option<&[u8]> {
    complete_multiline_payload_split(payload).map(|split| &payload[split.body()])
}

/// Split already bounded ARTICLE content, including a headerless article's
/// single blank line. The cache receives semantic sections without searching
/// response bytes or mistaking a separator inside the body for the first one.
///
/// `None` means the payload has no header/body separator at all. Such a
/// response is malformed and must not be reinterpreted as a body.
pub(crate) fn captured_article_payload_sections(
    payload: &[u8],
) -> Option<(Range<usize>, Range<usize>)> {
    if payload.starts_with(b"\r\n") {
        Some((0..0, 2..payload.len()))
    } else {
        memchr::memmem::find(payload, b"\r\n\r\n")
            .map(|split| (0..split + 2, split + 4..payload.len()))
    }
}

/// Returns the captured semantic payload, retaining its final content CRLF and
/// excluding only the dot terminator.
#[must_use]
pub(crate) fn captured_multiline_payload_body(payload: &[u8]) -> Option<&[u8]> {
    complete_multiline_payload_body(payload)
}

/// Strip captured `221 HEAD` trailing blank lines so merging with `222 BODY`
/// emits exactly one header/body separator CRLF.
///
/// RFC 3977 §6.2.2.2 says a HEAD response contains only headers and must not
/// include the empty separator line. Backends still send it, sometimes more
/// than once, and a malformed HEAD can consist of blank lines alone. Anything
/// from the first blank line on is not a header.
#[must_use]
pub(crate) fn trim_captured_head_trailing_blank_line(headers: &[u8]) -> &[u8] {
    if headers.starts_with(b"\r\n") {
        return &[];
    }
    memchr::memmem::find(headers, b"\r\n\r\n")
        .map_or(headers, |separator| &headers[..separator + 2])
}

/// Find the position of the NNTP multiline terminator in data
///
/// Returns the position AFTER the terminator (exclusive end), or None if not found.
/// This handles the case where extra data appears after the terminator in the same chunk.
///
/// Per [RFC 3977 §3.4.1](https://datatracker.ietf.org/doc/html/rfc3977#section-3.4.1),
/// the terminator is exactly "\r\n.\r\n" (CRLF, dot, CRLF).
///
/// Returns the earliest complete terminator when multiple responses are packed
/// into the same read buffer, after scanning the full buffer for terminators.
///
/// Never optimize this by checking only whether the buffer ends with the
/// terminator. A read buffer can contain multiple complete multiline responses
/// or payload bytes before a later terminator-shaped suffix. The first complete
/// terminator is the protocol boundary.
#[inline]
#[cfg(test)]
fn find_terminator_end(data: &[u8]) -> Option<usize> {
    find_terminator_end_from(data, 0)
}

#[inline]
fn first_terminator_end(data: &[u8]) -> Option<usize> {
    #[cfg(any(
        target_arch = "aarch64",
        all(target_arch = "x86_64", target_feature = "avx2")
    ))]
    {
        vector_scanner::find(data).map(|start| start + TERMINATOR.len())
    }
    #[cfg(not(any(
        target_arch = "aarch64",
        all(target_arch = "x86_64", target_feature = "avx2")
    )))]
    {
        TERMINATOR_FINDER
            .find(data)
            .map(|start| start + TERMINATOR.len())
    }
}

#[inline]
#[cfg(any(test, feature = "framing-bench"))]
fn terminator_ends_in_chunk(data: &[u8]) -> impl Iterator<Item = usize> + '_ {
    #[cfg(any(
        target_arch = "aarch64",
        all(target_arch = "x86_64", target_feature = "avx2")
    ))]
    {
        let mut remaining = data;
        std::iter::from_fn(move || {
            let start = vector_scanner::find(remaining)?;
            remaining = &remaining[start + TERMINATOR.len()..];
            Some(data.len() - remaining.len())
        })
    }
    #[cfg(not(any(
        target_arch = "aarch64",
        all(target_arch = "x86_64", target_feature = "avx2")
    )))]
    {
        TERMINATOR_FINDER
            .find_iter(data)
            .map(|found| found + TERMINATOR.len())
    }
}

// Wider native vector code wins on the measured ARM and x86 targets. Generic
// x86 keeps Finder's runtime dispatch rather than substituting an SSE scan.
#[cfg(any(
    test,
    feature = "framing-bench",
    target_arch = "aarch64",
    all(target_arch = "x86_64", target_feature = "avx2")
))]
mod vector_scanner {
    use super::{TERMINATOR, TERMINATOR_FINDER};

    // Keep candidate verification out of the vector loop's register allocation.
    #[cfg(any(
        test,
        feature = "framing-bench",
        target_arch = "aarch64",
        all(
            target_arch = "x86_64",
            target_feature = "avx2",
            target_feature = "avx512bw"
        )
    ))]
    #[inline(never)]
    pub(super) fn first_match(block: &[u8]) -> Option<usize> {
        block
            .windows(TERMINATOR.len())
            .position(|bytes| bytes == TERMINATOR)
    }

    // Verify only the candidate offsets indicated by the folded 32-byte CR mask
    // across all four lanes in ascending order, keeping verification cold.
    #[cfg(any(
        test,
        all(
            target_arch = "x86_64",
            target_feature = "avx2",
            not(target_feature = "avx512bw")
        )
    ))]
    #[inline(never)]
    pub(super) fn first_match_from_folded_mask(block: &[u8], candidates: u32) -> Option<usize> {
        for lane_base in [0usize, 32, 64, 96] {
            let mut bits = candidates;
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let pos = lane_base + bit;
                if pos + TERMINATOR.len() <= block.len()
                    && &block[pos..pos + TERMINATOR.len()] == TERMINATOR
                {
                    return Some(pos);
                }
            }
        }
        None
    }

    /// Scan 128-byte windows by OR-folding four 32-byte `b'\r'` masks and stepping by
    /// 124 bytes so any 5-byte terminator crossing a step boundary is fully contained
    /// in the next window or the `TERMINATOR_FINDER` tail.
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx2",
        not(target_feature = "avx512bw")
    ))]
    #[inline(always)]
    pub(super) fn find_folded_avx2(data: &[u8]) -> Option<usize> {
        use std::arch::x86_64::{
            __m256i, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_or_si256,
            _mm256_set1_epi8,
        };

        const WINDOW: usize = 128;
        const STEP: usize = 124;

        let mut remaining = data;
        // SAFETY: `target_feature = "avx2"` is enabled for this function's cfg.
        let cr = unsafe { _mm256_set1_epi8(b'\r'.cast_signed()) };

        while remaining.len() >= WINDOW {
            let ptr = remaining.as_ptr();
            // SAFETY: `remaining.len() >= WINDOW` (128 bytes), so unaligned 32-byte
            // loads at offsets 0, 32, 64, and 96 stay within `remaining`.
            let mask = unsafe {
                let v0 = _mm256_loadu_si256(ptr.cast::<__m256i>());
                let v1 = _mm256_loadu_si256(ptr.add(32).cast::<__m256i>());
                let v2 = _mm256_loadu_si256(ptr.add(64).cast::<__m256i>());
                let v3 = _mm256_loadu_si256(ptr.add(96).cast::<__m256i>());

                let c0 = _mm256_cmpeq_epi8(v0, cr);
                let c1 = _mm256_cmpeq_epi8(v1, cr);
                let c2 = _mm256_cmpeq_epi8(v2, cr);
                let c3 = _mm256_cmpeq_epi8(v3, cr);

                let folded = _mm256_or_si256(_mm256_or_si256(c0, c1), _mm256_or_si256(c2, c3));
                _mm256_movemask_epi8(folded).cast_unsigned()
            };

            let candidates = mask & mask.rotate_right(3);
            if candidates != 0
                && let Some(lane) = first_match_from_folded_mask(&remaining[..WINDOW], candidates)
            {
                return Some(data.len() - remaining.len() + lane);
            }

            remaining = &remaining[STEP..];
        }

        TERMINATOR_FINDER
            .find(remaining)
            .map(|start| data.len() - remaining.len() + start)
    }

    #[cfg(any(test, feature = "framing-bench"))]
    #[inline(always)]
    pub(super) fn find_repeat<const WIDTH: usize, const FIRST: usize, const BYTE: u8>(
        data: &[u8],
    ) -> Option<usize> {
        let mut offset = 0;
        while data.len() - offset >= WIDTH + 4 {
            let block = &data[offset..offset + WIDTH + 4];
            let mut possible = false;
            for lane in 0..WIDTH {
                possible |= (block[lane + FIRST] == BYTE) & (block[lane + FIRST + 3] == BYTE);
            }
            if possible && let Some(lane) = first_match(block) {
                return Some(offset + lane);
            }
            offset += WIDTH;
        }
        TERMINATOR_FINDER
            .find(&data[offset..])
            .map(|start| offset + start)
    }

    #[cfg(any(
        test,
        feature = "framing-bench",
        all(
            target_arch = "x86_64",
            target_feature = "avx2",
            target_feature = "avx512bw"
        )
    ))]
    #[inline(always)]
    pub(super) fn find_or<const WIDTH: usize, const FIRST: usize, const BYTE: u8>(
        data: &[u8],
        verify: impl Fn(&[u8]) -> Option<usize>,
    ) -> Option<usize> {
        let mut offset = 0;
        while data.len() - offset >= WIDTH + 4 {
            let block = &data[offset..offset + WIDTH + 4];
            let mut possible = false;
            for lane in 0..WIDTH {
                // Repeated terminator bytes always pass; a verifier rejects
                // any control-byte combinations admitted by the OR predicate.
                possible |= (block[lane + FIRST] | block[lane + FIRST + 3]) == BYTE;
            }
            if possible && let Some(lane) = verify(block) {
                return Some(offset + lane);
            }
            offset += WIDTH;
        }
        TERMINATOR_FINDER
            .find(&data[offset..])
            .map(|start| offset + start)
    }

    // Reject control-byte OR collisions in SIMD before the full verifier.
    #[cfg(any(
        test,
        feature = "framing-bench",
        all(
            target_arch = "x86_64",
            target_feature = "avx2",
            target_feature = "avx512bw"
        )
    ))]
    #[cfg_attr(
        all(target_arch = "x86_64", target_feature = "avx512bw"),
        inline(always)
    )]
    #[cfg_attr(
        not(all(target_arch = "x86_64", target_feature = "avx512bw")),
        inline(never)
    )]
    pub(super) fn exact_pair_match<const WIDTH: usize, const FIRST: usize, const BYTE: u8>(
        block: &[u8],
    ) -> Option<usize> {
        let mut possible = false;
        for lane in 0..WIDTH {
            possible |= (block[lane + FIRST] == BYTE) & (block[lane + FIRST + 3] == BYTE);
        }
        if possible { first_match(block) } else { None }
    }

    /// Scan 128-byte windows on AArch64 by loading each 16-byte chunk once,
    /// OR-folding eight `b'\r'` comparison masks, and stepping by 124 bytes so
    /// any 5-byte terminator crossing a step boundary stays intact in the next
    /// window or the `TERMINATOR_FINDER` tail.
    #[cfg(target_arch = "aarch64")]
    #[inline(always)]
    pub(super) fn find_folded_neon(data: &[u8]) -> Option<usize> {
        use std::arch::aarch64::{
            vandq_u8, vceqq_u8, vdupq_n_u8, vextq_u8, vld1q_u8, vmaxvq_u32, vorrq_u8,
            vreinterpretq_u32_u8,
        };

        const WINDOW: usize = 128;
        const STEP: usize = 124;

        let mut remaining = data;
        // SAFETY: NEON is baseline on AArch64.
        let cr = unsafe { vdupq_n_u8(b'\r') };

        while remaining.len() >= WINDOW {
            let ptr = remaining.as_ptr();
            // SAFETY: `remaining.len() >= WINDOW` (128 bytes), so loads at
            // offsets 0, 16, 32, 48, 64, 80, 96, and 112 stay in bounds.
            let candidate = unsafe {
                let c0 = vceqq_u8(vld1q_u8(ptr), cr);
                let c1 = vceqq_u8(vld1q_u8(ptr.add(16)), cr);
                let c2 = vceqq_u8(vld1q_u8(ptr.add(32)), cr);
                let c3 = vceqq_u8(vld1q_u8(ptr.add(48)), cr);
                let c4 = vceqq_u8(vld1q_u8(ptr.add(64)), cr);
                let c5 = vceqq_u8(vld1q_u8(ptr.add(80)), cr);
                let c6 = vceqq_u8(vld1q_u8(ptr.add(96)), cr);
                let c7 = vceqq_u8(vld1q_u8(ptr.add(112)), cr);

                let f0 = vorrq_u8(vorrq_u8(c0, c1), vorrq_u8(c2, c3));
                let f1 = vorrq_u8(vorrq_u8(c4, c5), vorrq_u8(c6, c7));
                let folded = vorrq_u8(f0, f1);
                let shifted = vextq_u8::<3>(folded, folded);
                vmaxvq_u32(vreinterpretq_u32_u8(vandq_u8(folded, shifted)))
            };

            if candidate != 0
                && let Some(lane) = first_match(&remaining[..WINDOW])
            {
                return Some(data.len() - remaining.len() + lane);
            }

            remaining = &remaining[STEP..];
        }

        TERMINATOR_FINDER
            .find(remaining)
            .map(|start| data.len() - remaining.len() + start)
    }

    #[cfg(any(
        target_arch = "aarch64",
        all(target_arch = "x86_64", target_feature = "avx2")
    ))]
    #[inline]
    pub(super) fn find(data: &[u8]) -> Option<usize> {
        #[cfg(target_arch = "aarch64")]
        {
            find_folded_neon(data)
        }
        #[cfg(all(target_arch = "x86_64", target_feature = "avx512bw"))]
        {
            find_or::<256, 1, b'\n'>(data, exact_pair_match::<256, 1, b'\n'>)
        }
        #[cfg(all(target_arch = "x86_64", not(target_feature = "avx512bw")))]
        {
            find_folded_avx2(data)
        }
    }
}

#[cfg(any(test, feature = "framing-bench"))]
pub(super) mod scanner_experiment {
    use super::vector_scanner::{exact_pair_match, find_or, find_repeat, first_match};
    use super::{TERMINATOR, TERMINATOR_FINDER};

    pub struct ScannerBenchmarkInput {
        bytes: Vec<u8>,
        expected: (usize, usize),
        requests: Option<Vec<(crate::protocol::RequestKind, usize)>>,
    }

    impl ScannerBenchmarkInput {
        pub fn new(body_len: usize, articles: usize) -> Self {
            let mut bytes = Vec::new();
            let mut checksum = 0usize;
            let mut requests = Vec::new();
            let mut random = 0x7ac3_85d1u32;
            for article in 0..articles {
                bytes.extend_from_slice(
                    format!("222 {article} <scanner-{article}@example.com>\r\n").as_bytes(),
                );
                let mut written = 0;
                while written < body_len {
                    let line_len = (body_len - written).min(128);
                    for column in 0..line_len {
                        random ^= random << 13;
                        random ^= random >> 17;
                        random ^= random << 5;
                        // Varied printable bytes with ordinary dots and stuffed lines.
                        let byte = if column == 0 && written % 4096 == 0 {
                            b'.'
                        } else {
                            33 + u8::try_from(random % 94).expect("printable byte")
                        };
                        if column == 0 && byte == b'.' {
                            bytes.push(b'.');
                        }
                        bytes.push(byte);
                    }
                    bytes.extend_from_slice(b"\r\n");
                    written += line_len;
                }
                bytes.extend_from_slice(b".\r\n");
                checksum = checksum.wrapping_add(bytes.len());
                requests.push((crate::protocol::RequestKind::Body, bytes.len()));
            }
            Self {
                bytes,
                expected: (articles, checksum),
                requests: Some(requests),
            }
        }

        pub fn new_yenc(decoded_len: usize, articles: usize) -> Self {
            let mut random = 0x7ac3_85d1u32;
            let decoded: Vec<u8> = (0..decoded_len)
                .map(|_| {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    random.to_le_bytes()[0]
                })
                .collect();
            let length = u64::try_from(decoded_len).expect("fixture length fits u64");
            let mut bytes = Vec::new();
            let mut checksum = 0usize;
            let mut requests = Vec::new();
            for article in 0..articles {
                bytes.extend_from_slice(
                    format!("222 {article} <yenc-{article}@example.com>\r\n").as_bytes(),
                );
                yenc::EncodeOptions::new()
                    .begin(1)
                    .end(length)
                    .encode_stream(
                        std::io::Cursor::new(&decoded),
                        &mut bytes,
                        length,
                        "scanner.bin",
                    )
                    .expect("encode binary fixture");
                bytes.extend_from_slice(b".\r\n");
                checksum = checksum.wrapping_add(bytes.len());
                requests.push((crate::protocol::RequestKind::Body, bytes.len()));
            }
            Self {
                bytes,
                expected: (articles, checksum),
                requests: Some(requests),
            }
        }

        pub fn mixed_yenc(decoded_len: usize, articles: usize) -> Self {
            use crate::protocol::RequestKind;
            let article = Self::new_yenc(decoded_len, 1);
            let mut bytes = Vec::new();
            let mut checksum = 0usize;
            let mut requests = Vec::new();
            for _ in 0..articles {
                for (reply, kind) in [
                    (
                        b"223 42 <stat@example.com>\r\n".as_slice(),
                        RequestKind::Stat,
                    ),
                    (
                        b"211 100 1 100 alt.binaries.test\r\n".as_slice(),
                        RequestKind::Group,
                    ),
                    (b"430 No such article\r\n".as_slice(), RequestKind::Body),
                ] {
                    bytes.extend_from_slice(reply);
                    requests.push((kind, bytes.len()));
                }
                bytes.extend_from_slice(article.bytes());
                checksum = checksum.wrapping_add(bytes.len());
                requests.push((RequestKind::Body, bytes.len()));
                bytes.extend_from_slice(b"111 20261022120000\r\n");
                requests.push((RequestKind::Date, bytes.len()));
            }
            Self {
                bytes,
                expected: (articles, checksum),
                requests: Some(requests),
            }
        }

        pub fn first_read(&self, capacity: usize) -> Self {
            let mut sample = Self::read_sample(&self.bytes[..self.bytes.len().min(capacity)]);
            sample.requests.clone_from(&self.requests);
            sample
        }

        pub fn final_read(&self, capacity: usize) -> Self {
            Self::read_sample(&self.bytes[self.bytes.len().saturating_sub(capacity)..])
        }

        fn read_sample(data: &[u8]) -> Self {
            Self {
                bytes: data.to_vec(),
                expected: benchmark_memchr_scanner(data),
                requests: None,
            }
        }

        pub fn bytes(&self) -> &[u8] {
            &self.bytes
        }

        pub fn expected(&self) -> (usize, usize) {
            self.expected
        }
    }

    pub fn benchmark_ordered_framing(
        input: &ScannerBenchmarkInput,
        chunk_size: usize,
    ) -> (usize, usize) {
        let requests = input
            .requests
            .as_ref()
            .expect("ordered input must start with a response");
        let mut order = super::BackendResponseOrder::default();
        for &(kind, _) in requests {
            order.push_request(kind);
        }
        let mut written = 0usize;
        for chunk in input.bytes().chunks(chunk_size) {
            for bytes in order.client_writes_for_backend_read(chunk) {
                assert!(matches!(bytes, super::OrderedClientWrite::Backend { .. }));
                written += bytes.len();
            }
        }
        let completed = requests.len() - order.pending_backend_reply_count();
        assert_eq!(written, input.bytes().len());
        assert_eq!(
            completed,
            requests.iter().filter(|(_, end)| *end <= written).count()
        );
        (written, completed)
    }

    pub fn benchmark_production_scanner(data: &[u8]) -> (usize, usize) {
        super::terminator_ends_in_chunk(data).fold((0, 0usize), |(count, sum), end| {
            (count + 1, sum.wrapping_add(end))
        })
    }

    pub fn benchmark_memchr_scanner(data: &[u8]) -> (usize, usize) {
        TERMINATOR_FINDER
            .find_iter(data)
            .fold((0, 0usize), |(count, checksum), start| {
                (count + 1, checksum.wrapping_add(start + TERMINATOR.len()))
            })
    }

    fn scan(data: &[u8], find: impl Fn(&[u8]) -> Option<usize>) -> (usize, usize) {
        let mut offset = 0;
        let mut count = 0;
        let mut checksum = 0usize;
        while let Some(start) = find(&data[offset..]) {
            offset += start + TERMINATOR.len();
            count += 1;
            checksum = checksum.wrapping_add(offset);
        }
        (count, checksum)
    }

    // Preserve candidate lanes as bytes so LLVM can retain both contiguous
    // vector loads before the caller extracts their positions.
    #[inline(never)]
    fn candidate_lanes(window: &[u8; 20]) -> [u8; 16] {
        let mut lanes = [0u8; 16];
        for lane in 0..16 {
            lanes[lane] = u8::from((window[lane] == b'\r') & (window[lane + 3] == b'\r'));
        }
        lanes
    }

    #[inline(never)]
    fn first_match_mask(block: &[u8]) -> Option<usize> {
        let mut remaining = block;
        while let Some(window) = remaining.first_chunk::<20>() {
            // One low bit per byte avoids packing lane bits into a u16.
            let mut mask = u128::from_le_bytes(candidate_lanes(window));
            while mask != 0 {
                let lane = mask.trailing_zeros() as usize / 8;
                if window[lane..lane + TERMINATOR.len()] == *TERMINATOR {
                    return Some(block.len() - remaining.len() + lane);
                }
                mask &= mask - 1;
            }
            remaining = &remaining[16..];
        }
        TERMINATOR_FINDER
            .find(remaining)
            .map(|start| block.len() - remaining.len() + start)
    }

    fn find_repeat_mask<const WIDTH: usize>(data: &[u8]) -> Option<usize> {
        let mut offset = 0;
        while data.len() - offset >= WIDTH + 4 {
            let block = &data[offset..offset + WIDTH + 4];
            let mut possible = false;
            for lane in 0..WIDTH {
                possible |= (block[lane] == b'\r') & (block[lane + 3] == b'\r');
            }
            if possible && let Some(lane) = first_match_mask(block) {
                return Some(offset + lane);
            }
            offset += WIDTH;
        }
        TERMINATOR_FINDER
            .find(&data[offset..])
            .map(|start| offset + start)
    }

    pub fn benchmark_cr_mask_128(data: &[u8]) -> (usize, usize) {
        scan(data, find_repeat_mask::<128>)
    }

    pub fn benchmark_cr_mask_256(data: &[u8]) -> (usize, usize) {
        scan(data, find_repeat_mask::<256>)
    }

    fn find_pair<const WIDTH: usize>(data: &[u8]) -> Option<usize> {
        let mut offset = 0;
        while data.len() - offset >= WIDTH + 4 {
            let block = &data[offset..offset + WIDTH + 4];
            let mut possible = false;
            for lane in 0..WIDTH {
                possible |= (block[lane] == b'\r') & (block[lane + 2] == b'.');
            }
            if possible && let Some(lane) = first_match(block) {
                return Some(offset + lane);
            }
            offset += WIDTH;
        }
        TERMINATOR_FINDER
            .find(&data[offset..])
            .map(|start| offset + start)
    }

    fn find_or_cursor<const WIDTH: usize, const BLOCK: usize>(data: &[u8]) -> Option<usize> {
        let mut remaining = data;
        while let Some(block) = remaining.first_chunk::<BLOCK>() {
            let mut possible = false;
            for lane in 0..WIDTH {
                possible |= (block[lane] | block[lane + 3]) == b'\r';
            }
            if possible && let Some(lane) = first_match(block) {
                return Some(data.len() - remaining.len() + lane);
            }
            remaining = &remaining[WIDTH..];
        }
        TERMINATOR_FINDER
            .find(remaining)
            .map(|start| data.len() - remaining.len() + start)
    }

    pub fn benchmark_cr_or_verified_128(data: &[u8]) -> (usize, usize) {
        scan(data, |data| {
            find_or::<128, 0, b'\r'>(data, exact_pair_match::<128, 0, b'\r'>)
        })
    }

    pub fn benchmark_cr_or_verified_256(data: &[u8]) -> (usize, usize) {
        scan(data, |data| {
            find_or::<256, 0, b'\r'>(data, exact_pair_match::<256, 0, b'\r'>)
        })
    }

    pub fn benchmark_lf_or_128(data: &[u8]) -> (usize, usize) {
        scan(data, |data| find_or::<128, 1, b'\n'>(data, first_match))
    }

    pub fn benchmark_lf_or_verified_128(data: &[u8]) -> (usize, usize) {
        scan(data, |data| {
            find_or::<128, 1, b'\n'>(data, exact_pair_match::<128, 1, b'\n'>)
        })
    }

    pub fn benchmark_lf_or_256(data: &[u8]) -> (usize, usize) {
        scan(data, |data| find_or::<256, 1, b'\n'>(data, first_match))
    }

    pub fn benchmark_lf_or_verified_256(data: &[u8]) -> (usize, usize) {
        scan(data, |data| {
            find_or::<256, 1, b'\n'>(data, exact_pair_match::<256, 1, b'\n'>)
        })
    }

    pub fn benchmark_cr_or_cursor_128(data: &[u8]) -> (usize, usize) {
        scan(data, find_or_cursor::<128, 132>)
    }

    pub fn benchmark_cr_or_cursor_256(data: &[u8]) -> (usize, usize) {
        scan(data, find_or_cursor::<256, 260>)
    }

    pub fn benchmark_cr_or_128(data: &[u8]) -> (usize, usize) {
        scan(data, |data| find_or::<128, 0, b'\r'>(data, first_match))
    }

    pub fn benchmark_cr_or_256(data: &[u8]) -> (usize, usize) {
        scan(data, |data| find_or::<256, 0, b'\r'>(data, first_match))
    }

    pub fn benchmark_cr_dot_64(data: &[u8]) -> (usize, usize) {
        scan(data, find_pair::<64>)
    }

    pub fn benchmark_cr_pair_64(data: &[u8]) -> (usize, usize) {
        scan(data, find_repeat::<64, 0, b'\r'>)
    }

    pub fn benchmark_cr_pair_256(data: &[u8]) -> (usize, usize) {
        scan(data, find_repeat::<256, 0, b'\r'>)
    }

    pub fn benchmark_cr_pair_128(data: &[u8]) -> (usize, usize) {
        scan(data, find_repeat::<128, 0, b'\r'>)
    }

    pub fn benchmark_lf_pair_64(data: &[u8]) -> (usize, usize) {
        scan(data, find_repeat::<64, 1, b'\n'>)
    }

    pub fn benchmark_lf_pair_128(data: &[u8]) -> (usize, usize) {
        scan(data, find_repeat::<128, 1, b'\n'>)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn check(data: &[u8]) {
            let expected = TERMINATOR_FINDER.find(data);
            assert_eq!(
                super::super::terminator_ends_in_chunk(data).next(),
                expected.map(|start| start + TERMINATOR.len())
            );
            assert_eq!(
                benchmark_production_scanner(data),
                benchmark_memchr_scanner(data)
            );
            assert_eq!(
                find_or::<128, 1, b'\n'>(data, first_match),
                expected,
                "LF OR128: {data:?}"
            );
            assert_eq!(
                find_or::<128, 1, b'\n'>(data, exact_pair_match::<128, 1, b'\n'>),
                expected,
                "LF OR128: {data:?}"
            );
            assert_eq!(
                find_or::<256, 1, b'\n'>(data, first_match),
                expected,
                "LF OR256: {data:?}"
            );
            assert_eq!(
                find_or::<256, 1, b'\n'>(data, exact_pair_match::<256, 1, b'\n'>),
                expected,
                "LF OR256: {data:?}"
            );
            assert_eq!(first_match_mask(data), expected, "mask verifier: {data:?}");
            assert_eq!(
                find_repeat_mask::<128>(data),
                expected,
                "CR mask128: {data:?}"
            );
            assert_eq!(
                find_repeat_mask::<256>(data),
                expected,
                "CR mask256: {data:?}"
            );
            assert_eq!(
                find_or::<128, 0, b'\r'>(data, exact_pair_match::<128, 0, b'\r'>),
                expected,
                "verified OR128: {data:?}"
            );
            assert_eq!(
                find_or::<256, 0, b'\r'>(data, exact_pair_match::<256, 0, b'\r'>),
                expected,
                "verified OR256: {data:?}"
            );
            assert_eq!(find_pair::<64>(data), expected, "CR/dot: {data:?}");
            assert_eq!(
                find_or::<128, 0, b'\r'>(data, first_match),
                expected,
                "CR OR128: {data:?}"
            );
            assert_eq!(
                find_or::<256, 0, b'\r'>(data, first_match),
                expected,
                "CR OR256: {data:?}"
            );
            assert_eq!(
                find_repeat::<256, 0, b'\r'>(data),
                expected,
                "CR256: {data:?}"
            );
            assert_eq!(
                find_or_cursor::<128, 132>(data),
                expected,
                "CR OR128 cursor: {data:?}"
            );
            assert_eq!(
                find_or_cursor::<256, 260>(data),
                expected,
                "CR OR256 cursor: {data:?}"
            );
            assert_eq!(
                find_repeat::<64, 0, b'\r'>(data),
                expected,
                "CR64: {data:?}"
            );
            assert_eq!(
                find_repeat::<128, 0, b'\r'>(data),
                expected,
                "CR128: {data:?}"
            );
            assert_eq!(
                find_repeat::<64, 1, b'\n'>(data),
                expected,
                "LF64: {data:?}"
            );
            assert_eq!(
                find_repeat::<128, 1, b'\n'>(data),
                expected,
                "LF128: {data:?}"
            );
        }

        fn check_lane_alignments(alignments: std::ops::Range<usize>) {
            for len in 0usize..544 {
                for alignment in alignments.clone() {
                    let storage = vec![b'x'; alignment + len];
                    check(&storage[alignment..]);
                }
            }
            // Cover every candidate lane across two blocks, including matches
            // crossing each block end, without repeating every shorter prefix.
            for len in [31usize, 68, 132, 260, 516] {
                for alignment in alignments.clone() {
                    let mut storage = vec![b'x'; alignment + len];
                    for start in 0..len.saturating_sub(4) {
                        storage[alignment + start..alignment + start + 5]
                            .copy_from_slice(TERMINATOR);
                        check(&storage[alignment..]);
                        for byte in 0..5 {
                            storage[alignment + start + byte] ^= 0x80;
                            check(&storage[alignment..]);
                            storage[alignment + start + byte] ^= 0x80;
                        }
                        storage[alignment + start..alignment + start + 5].fill(b'x');
                    }
                }
            }
        }

        #[test]
        fn simd_scanners_match_at_every_lane_alignment_and_tail() {
            check_lane_alignments(0..16);
        }

        #[test]
        fn simd_scanners_match_alignments_16_through_31() {
            check_lane_alignments(16..32);
        }

        #[test]
        fn simd_scanners_match_alignments_32_through_47() {
            check_lane_alignments(32..48);
        }

        #[test]
        fn simd_scanners_match_alignments_48_through_63() {
            check_lane_alignments(48..64);
        }

        #[test]
        fn simd_scanners_match_packed_stream_checksums() {
            for len in [1, 15, 16, 17, 31, 64, 127, 128, 1024, 65536] {
                let input = ScannerBenchmarkInput::new(len, 8);
                assert_eq!(benchmark_memchr_scanner(input.bytes()), input.expected());
                assert_eq!(benchmark_cr_dot_64(input.bytes()), input.expected());
                assert_eq!(benchmark_cr_pair_64(input.bytes()), input.expected());
                assert_eq!(benchmark_cr_pair_128(input.bytes()), input.expected());
                assert_eq!(benchmark_cr_pair_256(input.bytes()), input.expected());
                assert_eq!(benchmark_lf_or_128(input.bytes()), input.expected());
                assert_eq!(benchmark_lf_or_256(input.bytes()), input.expected());
                assert_eq!(
                    benchmark_lf_or_verified_128(input.bytes()),
                    input.expected()
                );
                assert_eq!(
                    benchmark_lf_or_verified_256(input.bytes()),
                    input.expected()
                );

                assert_eq!(benchmark_cr_mask_128(input.bytes()), input.expected());
                assert_eq!(benchmark_cr_mask_256(input.bytes()), input.expected());
                assert_eq!(benchmark_cr_or_128(input.bytes()), input.expected());
                assert_eq!(benchmark_cr_or_256(input.bytes()), input.expected());
                assert_eq!(
                    benchmark_cr_or_verified_128(input.bytes()),
                    input.expected()
                );
                assert_eq!(
                    benchmark_cr_or_verified_256(input.bytes()),
                    input.expected()
                );
                assert_eq!(benchmark_cr_or_cursor_128(input.bytes()), input.expected());
                assert_eq!(benchmark_cr_or_cursor_256(input.bytes()), input.expected());
                assert_eq!(benchmark_lf_pair_64(input.bytes()), input.expected());
                assert_eq!(benchmark_lf_pair_128(input.bytes()), input.expected());
            }
        }

        #[test]
        fn simd_scanners_match_encoded_articles_and_read_samples() {
            for decoded_len in [1, 128, 716_800, 768_000] {
                let mixed = ScannerBenchmarkInput::mixed_yenc(decoded_len, 2);
                for chunk_size in [1, 31, 16 * 1024, 1024 * 1024] {
                    benchmark_ordered_framing(&mixed, chunk_size);
                    benchmark_ordered_framing(
                        &mixed.first_read(mixed.bytes().len() / 2),
                        chunk_size,
                    );
                }
                assert_eq!(benchmark_memchr_scanner(mixed.bytes()), mixed.expected());
                check(mixed.bytes());
                let input = ScannerBenchmarkInput::new_yenc(decoded_len, 2);
                assert_eq!(benchmark_memchr_scanner(input.bytes()), input.expected());
                check(input.bytes());
                for capacity in [4096, 16 * 1024, 64 * 1024, 1024 * 1024] {
                    check(input.first_read(capacity).bytes());
                    check(input.final_read(capacity).bytes());
                }
            }
        }

        fn assert_production_matches_finder(data: &[u8]) {
            let expected_ends: Vec<usize> = TERMINATOR_FINDER
                .find_iter(data)
                .map(|start| start + TERMINATOR.len())
                .collect();
            let actual_ends: Vec<usize> = super::super::terminator_ends_in_chunk(data).collect();
            assert_eq!(actual_ends, expected_ends, "len={}", data.len());
            assert_eq!(
                benchmark_production_scanner(data),
                benchmark_memchr_scanner(data)
            );
            #[cfg(all(
                target_arch = "x86_64",
                target_feature = "avx2",
                not(target_feature = "avx512bw")
            ))]
            assert_eq!(
                super::super::vector_scanner::find_folded_avx2(data),
                TERMINATOR_FINDER.find(data)
            );
            #[cfg(target_arch = "aarch64")]
            assert_eq!(
                super::super::vector_scanner::find_folded_neon(data),
                TERMINATOR_FINDER.find(data)
            );
        }

        #[test]
        fn vector_scanner_preserves_folded_lane_candidates_and_block_overlap() {
            // 1. Realistic 768 KiB and 1 MiB bodies (yEnc, printable, mixed, and large
            // step-boundary offsets with preceding cross-lane false positives).
            let yenc_768k = ScannerBenchmarkInput::new_yenc(768 * 1024, 2);
            assert_eq!(
                benchmark_production_scanner(yenc_768k.bytes()),
                yenc_768k.expected()
            );
            assert_production_matches_finder(yenc_768k.bytes());

            let mixed_768k = ScannerBenchmarkInput::mixed_yenc(768 * 1024, 2);
            assert_eq!(
                benchmark_production_scanner(mixed_768k.bytes()),
                mixed_768k.expected()
            );
            assert_production_matches_finder(mixed_768k.bytes());

            let body_1m = ScannerBenchmarkInput::new(1024 * 1024, 2);
            assert_eq!(
                benchmark_production_scanner(body_1m.bytes()),
                body_1m.expected()
            );
            assert_production_matches_finder(body_1m.bytes());

            for body_size in [768 * 1024usize, 1024 * 1024] {
                let step_base = (body_size / 124) * 124;
                for boundary_offset in 120usize..=127 {
                    let mut buf = vec![b'x'; step_base + boundary_offset + TERMINATOR.len() + 8];
                    // Plant a cross-lane mod-32 CR collision in the first window.
                    buf[10] = b'\r';
                    buf[32 + 13] = b'\r';
                    let term_pos = step_base + boundary_offset;
                    buf[term_pos..term_pos + TERMINATOR.len()].copy_from_slice(TERMINATOR);
                    assert_production_matches_finder(&buf);
                }
            }

            // 2. All 124 block endings, overlap positions 124..128, and input alignments 0..64.
            for alignment in 0usize..64 {
                let mut storage = vec![b'x'; alignment + 260];
                for pos in 0usize..128 {
                    let data = &mut storage[alignment..];
                    data[pos..pos + TERMINATOR.len()].copy_from_slice(TERMINATOR);
                    assert_production_matches_finder(data);
                    data[pos..pos + TERMINATOR.len()].fill(b'x');

                    let second_pos = 124 + pos;
                    if second_pos + TERMINATOR.len() <= data.len() {
                        data[second_pos..second_pos + TERMINATOR.len()].copy_from_slice(TERMINATOR);
                        assert_production_matches_finder(data);
                        data[second_pos..second_pos + TERMINATOR.len()].fill(b'x');
                    }
                }
            }

            // Short tails (< 128 bytes remaining after stepping by 124).
            for alignment in 0usize..32 {
                for total_len in 125usize..=140 {
                    let mut storage = vec![b'x'; alignment + total_len];
                    for pos in 120usize..=total_len - TERMINATOR.len() {
                        let data = &mut storage[alignment..];
                        data[pos..pos + TERMINATOR.len()].copy_from_slice(TERMINATOR);
                        assert_production_matches_finder(data);
                        data[pos..pos + TERMINATOR.len()].fill(b'x');
                    }
                }
            }

            // 3. Folded-lane false positives (two `\r` bytes in distinct 32-byte lanes
            // colliding mod 32 at distance 3, including wraparound 29..31) followed by
            // a real terminator in the same window, next window, or tail.
            for lane1 in 0usize..4 {
                for lane2 in 0usize..4 {
                    if lane1 == lane2 {
                        continue;
                    }
                    for bit in 0usize..32 {
                        let p1 = lane1 * 32 + bit;
                        let p2 = lane2 * 32 + ((bit + 3) % 32);

                        // False positive only -> must return None.
                        let mut no_match = vec![b'x'; 256];
                        no_match[p1] = b'\r';
                        no_match[p2] = b'\r';
                        assert_production_matches_finder(&no_match);

                        // False positive followed by real terminator in next window & tail.
                        for term_pos in [124usize, 127, 250, 260] {
                            let mut with_later = vec![b'x'; term_pos + TERMINATOR.len() + 3];
                            with_later[p1] = b'\r';
                            with_later[p2] = b'\r';
                            with_later[term_pos..term_pos + TERMINATOR.len()]
                                .copy_from_slice(TERMINATOR);
                            assert_production_matches_finder(&with_later);
                        }

                        // False positive followed by real terminator in the same 128-byte window.
                        let mut with_same_window = vec![b'x'; 256];
                        with_same_window[p1] = b'\r';
                        with_same_window[p2] = b'\r';
                        with_same_window[119..119 + TERMINATOR.len()].copy_from_slice(TERMINATOR);
                        assert_production_matches_finder(&with_same_window);
                    }
                }
            }

            // Near-miss byte patterns at lane and step boundaries before a real terminator.
            for near_pos in [0usize, 29, 30, 31, 61, 62, 63, 93, 94, 95, 120, 124, 127] {
                for near in [b"\r\n.\rX", b"\r\nX\r\n", b"\rX.\r\n", b"\rXX\rX"] {
                    let mut buf = vec![b'x'; 260];
                    buf[near_pos..near_pos + 5].copy_from_slice(near);
                    buf[200..205].copy_from_slice(TERMINATOR);
                    check(&buf);
                }
            }

            // 4. Terminators split across 32-byte lane boundaries (29, 30, 31) and
            // across the 124-byte step boundary (120..127).
            let boundary_offsets = [
                28usize, 29, 30, 31, 32, 60, 61, 62, 63, 64, 92, 93, 94, 95, 96, 120, 121, 122,
                123, 124, 125, 126, 127,
            ];
            for alignment in 0usize..32 {
                for &pos in &boundary_offsets {
                    for total_len in [pos + TERMINATOR.len(), pos + TERMINATOR.len() + 1, 128, 256]
                    {
                        if pos + TERMINATOR.len() > total_len {
                            continue;
                        }
                        let mut storage = vec![b'x'; alignment + total_len];
                        storage[alignment + pos..alignment + pos + TERMINATOR.len()]
                            .copy_from_slice(TERMINATOR);
                        assert_production_matches_finder(&storage[alignment..]);
                    }
                }
            }
            // Full cross-scanner `check` on boundary offsets at alignment 0 and 17.
            for alignment in [0usize, 17] {
                for &pos in &boundary_offsets {
                    let mut storage = vec![b'x'; alignment + 260];
                    storage[alignment + pos..alignment + pos + TERMINATOR.len()]
                        .copy_from_slice(TERMINATOR);
                    check(&storage[alignment..]);
                }
            }

            // 5. Multiple packed terminators inside the same 128-byte window:
            // must return the earliest terminator first and yield all in order.
            for (first, second) in [
                (0usize, 5),
                (10, 29),
                (29, 34),
                (30, 93),
                (31, 123),
                (61, 120),
                (118, 123),
                (120, 125),
            ] {
                let mut buf = vec![b'x'; 256];
                // Add an earlier cross-lane false positive before `first` when possible.
                if first >= 40 {
                    buf[1] = b'\r';
                    buf[32 + 4] = b'\r';
                }
                buf[first..first + TERMINATOR.len()].copy_from_slice(TERMINATOR);
                buf[second..second + TERMINATOR.len()].copy_from_slice(TERMINATOR);

                assert_eq!(
                    super::super::terminator_ends_in_chunk(&buf).next(),
                    Some(first + TERMINATOR.len()),
                    "must return earliest terminator ({first} before {second})"
                );
                #[cfg(all(
                    target_arch = "x86_64",
                    target_feature = "avx2",
                    not(target_feature = "avx512bw")
                ))]
                assert_eq!(
                    super::super::vector_scanner::find_folded_avx2(&buf),
                    Some(first),
                    "find_folded_avx2 must return earliest terminator ({first} before {second})"
                );
                check(&buf);
            }
        }

        #[test]
        fn first_match_from_folded_mask_picks_earliest_across_lanes_and_boundaries() {
            // Multiple false-positive and true-positive candidates across lanes,
            // including cross-lane boundary offsets 29..31.
            for boundary_pos in [29usize, 30, 31] {
                let mut block = [b'x'; 128];
                // Earlier false-positive candidate bit in lane 0 (bit 5) and lane 1 (bit 37)
                // and a second real terminator later in lane 2 (offset 64 + 29 = 93).
                let later_pos = 64 + boundary_pos;
                block[boundary_pos..boundary_pos + TERMINATOR.len()].copy_from_slice(TERMINATOR);
                block[later_pos..later_pos + TERMINATOR.len()].copy_from_slice(TERMINATOR);

                // Bit 5 is a false positive; bit `boundary_pos` matches both `boundary_pos`
                // (lane 0) and `later_pos` (lane 2); bit 12 is another false positive.
                let candidates = (1u32 << 5) | (1u32 << 12) | (1u32 << boundary_pos);
                assert_eq!(
                    super::super::vector_scanner::first_match_from_folded_mask(&block, candidates),
                    Some(boundary_pos),
                    "must return earliest lane-0 boundary terminator at {boundary_pos}"
                );
            }

            // False positives in lane 0/1/2/3 before a true match at lane 3 (offset 96 + 27 = 123),
            // plus out-of-window candidate bit 28 (offset 124, where terminator wouldn't fit).
            let mut block = [b'x'; 128];
            block[123..128].copy_from_slice(TERMINATOR);
            let candidates = (1u32 << 3) | (1u32 << 19) | (1u32 << 27) | (1u32 << 28);
            assert_eq!(
                super::super::vector_scanner::first_match_from_folded_mask(&block, candidates),
                Some(123)
            );

            // Real terminator in lane 2 (offset 64 + 7 = 71) and lane 1 (offset 32 + 30 = 62):
            // lane 1 must win even though bit 7 < bit 30 within a single u32 mask.
            let mut block = [b'x'; 128];
            block[71..76].copy_from_slice(TERMINATOR);
            block[62..67].copy_from_slice(TERMINATOR);
            let candidates = (1u32 << 7) | (1u32 << 30);
            assert_eq!(
                super::super::vector_scanner::first_match_from_folded_mask(&block, candidates),
                Some(62)
            );

            // Only false-positive candidate bits set (including offset 124 boundary).
            let mut no_match = [b'x'; 128];
            no_match[124..128].copy_from_slice(b"\r\n.\r");
            let candidates = (1u32 << 0) | (1u32 << 15) | (1u32 << 28) | (1u32 << 31);
            assert_eq!(
                super::super::vector_scanner::first_match_from_folded_mask(&no_match, candidates),
                None
            );
        }

        proptest::proptest! {
            #[test]
            fn simd_scanners_match_arbitrary_input(data in proptest::collection::vec(proptest::num::u8::ANY, 0..4096)) {
                check(&data);
            }

            #[test]
            fn simd_scanners_reject_or_predicate_false_positives(data in proptest::collection::vec(
                proptest::sample::select(vec![0, 1, 2, 4, 5, 8, 9, 12, 13, b'\n', b'.', b'x']), 0..4096
            )) {
                check(&data);
            }

            #[test]
            fn simd_scanners_match_dense_framing_bytes(data in proptest::collection::vec(
                proptest::sample::select(vec![b'\r', b'\n', b'.', b'x']), 0..4096
            )) {
                check(&data);
            }
        }
    }
}

#[cfg(feature = "framing-bench")]
#[must_use]
pub fn benchmark_multiline_response(body_len: usize) -> Vec<u8> {
    let mut response = b"222 42 <benchmark@example.com>\r\n".to_vec();
    response.extend(std::iter::repeat_n(b'x', body_len));
    response.extend_from_slice(TERMINATOR);
    response
}

/// Measure the production-path baseline while retaining only its rolling tail.
#[cfg(feature = "framing-bench")]
#[must_use]
pub fn benchmark_incremental_multiline_frame(response: &[u8], chunk_size: usize) -> usize {
    let mut framer = MultilineFramer::default();
    let chunk_size = chunk_size.max(1);

    for chunk in response.chunks(chunk_size) {
        if let Ok(ChunkProgress::Complete(complete)) =
            framer.split_chunk(chunk, PackedPendingBytesPolicy::Allow)
        {
            return complete.consumed.0;
        }
    }

    0
}

/// Measure the control path that repeats a full accumulated-response rescan.
#[cfg(feature = "framing-bench")]
#[must_use]
pub fn benchmark_stateless_multiline_frame(response: &[u8], chunk_size: usize) -> usize {
    let chunk_size = chunk_size.max(1);
    let mut received = 0;

    for chunk in response.chunks(chunk_size) {
        received += chunk.len();
        let mut framer = MultilineFramer::default();
        if let Ok(ChunkProgress::Complete(complete)) =
            framer.split_chunk(&response[..received], PackedPendingBytesPolicy::Allow)
        {
            return complete.consumed.0;
        }
    }

    0
}

/// Build the same framer-bounded cache input that production capture hands to
/// the cache adapter.
///
/// This benchmark-only adapter keeps status classification, chunk progression,
/// terminator recognition, and payload-boundary derivation inside this module.
/// The cache benchmark therefore measures the production framed-ingest API
/// without fabricating a `FramedArticleState` from caller-supplied offsets.
#[cfg(feature = "framing-bench")]
#[must_use]
pub fn benchmark_framed_cache_response(
    response: &[u8],
    kind: crate::protocol::RequestKind,
    chunk_size: usize,
) -> crate::cache::FramedChunkedResponse {
    assert!(chunk_size > 0, "benchmark chunk size must be nonzero");
    let status_line_end = status_line_len(response).expect("benchmark response status line");
    let status =
        crate::protocol::StatusCode::parse(response).expect("benchmark response status code");
    let multiline = crate::protocol::request_kind_has_response_body(kind, status);

    let mut response_end = status_line_end;
    if multiline {
        let mut framer = MultilineFramer::default();
        framer.update(&response[..status_line_end]);
        let mut complete = false;
        for chunk in response[status_line_end..].chunks(chunk_size) {
            match framer
                .split_chunk(chunk, PackedPendingBytesPolicy::Allow)
                .expect("benchmark response must satisfy packed-byte policy")
            {
                ChunkProgress::Incomplete => response_end += chunk.len(),
                ChunkProgress::Complete(progress) => {
                    response_end += progress.consumed.0;
                    complete = true;
                    break;
                }
            }
        }
        assert!(complete, "benchmark response is incomplete");
        assert_eq!(
            response_end,
            response.len(),
            "benchmark response has a suffix"
        );
    }

    let pool = crate::pool::BufferPool::new(
        crate::types::BufferSize::try_new(chunk_size).expect("benchmark chunk size is valid"),
        1,
    )
    .with_capture_pool(chunk_size, response.len().div_ceil(chunk_size).max(1));
    let mut captured = crate::pool::ChunkedResponse::default();
    for chunk in response.chunks(chunk_size) {
        let mut buffer = pool.acquire_capture();
        buffer.copy_from_slice(chunk);
        captured.push_buffer_range(buffer, 0..chunk.len());
    }

    let payload_end = if multiline {
        response
            .len()
            .checked_sub(DOT_TERMINATOR.len())
            .expect("multiline benchmark response terminator")
    } else {
        status_line_end
    };
    let state = crate::protocol::ArticleState::new(crate::protocol::FramedArticleState::new(
        captured,
        kind,
        status,
        crate::protocol::StatusLineEnd::new(status_line_end),
        crate::protocol::ContentEnd::new(payload_end),
    ));
    crate::cache::FramedChunkedResponse::from_article_state(state)
}

/// Pre-allocated drained-response framing harness for zero-allocation tests.
#[doc(hidden)]
pub struct DrainedFramingHarness {
    tracker: BackendResponseOrder,
}

impl DrainedFramingHarness {
    /// Pre-allocate pending request slots before entering a zero-allocation region.
    #[must_use]
    pub fn with_pending_kinds(kinds: &[crate::protocol::RequestKind]) -> Self {
        let mut tracker = BackendResponseOrder {
            pending: VecDeque::with_capacity(kinds.len()),
            ..Default::default()
        };
        for &kind in kinds {
            tracker.push_request(kind);
        }
        Self { tracker }
    }

    /// Drain pre-split wire chunks through [`BackendResponseOrder`] and return
    /// `(completed_reply_count, total_forwarded_bytes)`.
    #[must_use]
    pub fn drain_chunks(&mut self, chunks: &[&[u8]]) -> (usize, usize) {
        let mut completed = 0;
        let mut forwarded = 0;
        for chunk in chunks {
            for item in self.tracker.client_writes_for_backend_read(chunk) {
                forwarded += item.as_bytes().len();
                completed += usize::from(matches!(
                    item,
                    OrderedClientWrite::Backend {
                        completed: true,
                        ..
                    }
                ));
            }
        }
        (completed, forwarded)
    }

    /// Return whether the tracker saw a malformed boundary.
    #[must_use]
    pub const fn has_malformed_reply(&self) -> bool {
        self.tracker.has_malformed_reply()
    }
}

/// Build an arbitrary-size multiline response for framing allocation checks.
#[doc(hidden)]
#[must_use]
pub fn build_test_multiline_response(status_line: &str, body_len: usize) -> Vec<u8> {
    let mut response = Vec::with_capacity(status_line.len() + body_len + TERMINATOR.len());
    response.extend_from_slice(status_line.as_bytes());
    response.extend(std::iter::repeat_n(b'x', body_len));
    response.extend_from_slice(TERMINATOR);
    response
}

/// Build a packed stream containing `article_count` consecutive `222` bodies.
#[cfg(feature = "framing-bench")]
#[must_use]
pub fn benchmark_packed_stream_response(
    article_count: usize,
    body_len: usize,
) -> (Vec<u8>, Vec<crate::protocol::RequestKind>) {
    let single = benchmark_multiline_response(body_len);
    let mut stream = Vec::with_capacity(single.len() * article_count);
    for _ in 0..article_count {
        stream.extend_from_slice(&single);
    }
    let kinds = vec![crate::protocol::RequestKind::Body; article_count];
    (stream, kinds)
}

/// Build a mixed stream interleaving single-line `STAT`/`430` replies with `222` bodies.
#[cfg(feature = "framing-bench")]
#[must_use]
pub fn benchmark_mixed_stream_response(
    article_count: usize,
    body_len: usize,
) -> (Vec<u8>, Vec<crate::protocol::RequestKind>) {
    let single = benchmark_multiline_response(body_len);
    let stat_reply = b"223 1 <stat@example.com> status\r\n";
    let missing_reply = b"430 No such article\r\n";
    let mut stream =
        Vec::with_capacity((single.len() + stat_reply.len() + missing_reply.len()) * article_count);
    let mut kinds = Vec::with_capacity(article_count * 3);
    for idx in 0..article_count {
        stream.extend_from_slice(if idx % 2 == 0 {
            stat_reply
        } else {
            missing_reply
        });
        kinds.push(crate::protocol::RequestKind::Stat);
        stream.extend_from_slice(&single);
        kinds.push(crate::protocol::RequestKind::Body);
    }
    (stream, kinds)
}

/// Drain a packed/mixed stream across fixed chunk sizes through [`BackendResponseOrder`].
#[cfg(feature = "framing-bench")]
#[must_use]
pub fn benchmark_drain_stream_chunks(
    kinds: &[crate::protocol::RequestKind],
    stream: &[u8],
    chunk_size: usize,
) -> usize {
    let mut tracker = BackendResponseOrder {
        pending: VecDeque::with_capacity(kinds.len()),
        ..Default::default()
    };
    for &kind in kinds {
        tracker.push_request(kind);
    }
    let chunk_size = chunk_size.max(1);
    let mut completed = 0;
    for chunk in stream.chunks(chunk_size) {
        for item in tracker.client_writes_for_backend_read(chunk) {
            if matches!(
                item,
                OrderedClientWrite::Backend {
                    completed: true,
                    ..
                }
            ) {
                completed += 1;
            }
        }
    }
    completed
}

#[inline]
#[cfg(test)]
fn find_terminator_end_from(data: &[u8], start: usize) -> Option<usize> {
    let data = data.get(start..)?;
    let mut first = None;
    for end in terminator_ends_in_chunk(data) {
        first.get_or_insert(start + end);
    }
    first
}

/// Reusable splice cursor holding only the backend kernel pipe pair.
///
/// Scanning buffers are acquired transiently from the LIFO [`BufferPool`] for
/// each synchronous `tee(2)` + framing step and dropped immediately before any
/// `.await`, keeping only one hot buffer per active worker thread instead of
/// retaining a full scratch allocation per concurrent backend socket.
#[cfg(target_os = "linux")]
struct SplicedBackendCursor {
    pipe: crate::stream::SplicePipePair,
    #[cfg(test)]
    injected_initial_refill_error: Option<std::io::Error>,
    #[cfg(test)]
    injected_client_splice_error: Option<std::io::Error>,
}

#[cfg(target_os = "linux")]
impl SplicedBackendCursor {
    const fn new(pipe: crate::stream::SplicePipePair) -> Self {
        Self {
            pipe,
            #[cfg(test)]
            injected_initial_refill_error: None,
            #[cfg(test)]
            injected_client_splice_error: None,
        }
    }

    #[inline]
    const fn is_empty(&self) -> bool {
        self.pipe.is_empty()
    }

    #[inline]
    const fn remaining_bytes(&self) -> usize {
        self.pipe.buffered()
    }

    /// Return the pipe pair to `pool` only when empty; otherwise drop it.
    fn release_or_drop(self, pool: &crate::pool::BufferPool) {
        if self.pipe.is_empty() {
            pool.release_splice_pipe(self.pipe);
        }
    }

    async fn splice_from_backend_if_empty(
        &mut self,
        backend_tcp: &tokio::net::TcpStream,
        max_len: usize,
    ) -> std::io::Result<usize> {
        #[cfg(test)]
        if let Some(err) = self.injected_initial_refill_error.take() {
            return Err(err);
        }
        if !self.pipe.is_empty() {
            return Ok(self.pipe.buffered());
        }
        self.pipe.splice_from_tcp(backend_tcp, max_len).await
    }

    async fn splice_from_backend_if_empty_with_deadline(
        &mut self,
        backend_tcp: &tokio::net::TcpStream,
        max_len: usize,
        status_deadline: &mut StatusLineDeadline,
    ) -> std::io::Result<usize> {
        #[cfg(test)]
        if let Some(err) = self.injected_initial_refill_error.take() {
            return Err(err);
        }
        if !self.pipe.is_empty() {
            return Ok(self.pipe.buffered());
        }
        let timed = {
            let fut = self.pipe.splice_from_tcp(backend_tcp, max_len);
            tokio::pin!(fut);
            if let std::task::Poll::Ready(result) = futures::poll!(&mut fut) {
                return result;
            }
            let deadline = status_deadline.resolve();
            let timeout = status_deadline.effective_timeout();
            tokio::time::timeout_at(deadline, fut)
                .await
                .map_err(|_| timeout)
        };
        match timed {
            Ok(result) => result,
            Err(timeout) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                StatusLineTimeout {
                    buffered_bytes: self.pipe.buffered(),
                    timeout,
                },
            )),
        }
    }

    fn drain_pipe_into_pending_tail(
        mut pipe: crate::stream::SplicePipePair,
        mirrored: usize,
        conn: &mut crate::stream::ConnectionStream,
        pool: &crate::pool::BufferPool,
    ) -> anyhow::Result<()> {
        pipe.discard_p2_and_scan_cache()?;
        if mirrored == 0 && pipe.is_empty() {
            pool.release_splice_pipe(pipe);
            return Ok(());
        }
        if mirrored > 0 {
            pipe.discard_from_p1(mirrored)?;
        }
        let mut tail_segments: SmallVec<[(crate::pool::PooledBuffer, Range<usize>); 2]> =
            SmallVec::new();
        while !pipe.is_empty() {
            let mut buf = pool.acquire();
            let n = buf.read_from_splice_pipe(&mut pipe)?;
            if n == 0 {
                anyhow::bail!("splice pipe p1 unexpectedly empty while draining");
            }
            tail_segments.push((buf, 0..n));
        }
        pool.release_splice_pipe(pipe);
        for (buf, range) in tail_segments.into_iter().rev() {
            conn.queue_pooled_pending_bytes_first(buf, range)?;
        }
        Ok(())
    }

    fn drain_into_pending_returning_initial(
        self,
        conn: &mut crate::stream::ConnectionStream,
        pool: &crate::pool::BufferPool,
    ) -> anyhow::Result<crate::pool::PooledBuffer> {
        let mut pipe = self.pipe;
        pipe.discard_p2_and_scan_cache()?;
        if pipe.is_empty() {
            pool.release_splice_pipe(pipe);
            return Ok(take_queued_input_or_acquire_empty(conn, pool));
        }
        let mut initial = pool.acquire();
        let n = initial.read_from_splice_pipe(&mut pipe)?;
        if n == 0 {
            anyhow::bail!("splice pipe p1 unexpectedly empty while draining");
        }
        Self::drain_pipe_into_pending_tail(pipe, 0, conn, pool)?;
        Ok(initial)
    }
}

/// Outcome of attempting to attach a splice pipe pair to a backend guard.
#[cfg(target_os = "linux")]
#[allow(clippy::large_enum_variant)]
pub(crate) enum SplicedAcquireOutcome {
    Acquired(SplicedConnection),
    Buffered(crate::pool::ConnectionGuard),
}

/// Outcome of attempting to reclaim a clean [`crate::pool::ConnectionGuard`]
/// without discarding unread buffered transport bytes.
#[allow(clippy::large_enum_variant)]
pub(crate) enum CleanGuardOutcome<Dirty> {
    Clean(crate::pool::ConnectionGuard),
    Dirty(Dirty),
}

/// Bind a splice pipe pair to the exact backend connection whose bytes it holds.
///
/// Handlers cannot detach the guard while unread bytes remain in the pipe, nor
/// drain one connection's pipelined tail into another connection.
#[cfg(target_os = "linux")]
pub(crate) struct SplicedConnection {
    conn: crate::pool::ConnectionGuard,
    cursor: SplicedBackendCursor,
}

#[cfg(target_os = "linux")]
impl SplicedConnection {
    pub(crate) fn acquire(
        conn: crate::pool::ConnectionGuard,
        pool: &crate::pool::BufferPool,
    ) -> SplicedAcquireOutcome {
        if !conn.is_plain_tcp() {
            return SplicedAcquireOutcome::Buffered(conn);
        }
        match pool.acquire_splice_pipe() {
            Some(pipe) => SplicedAcquireOutcome::Acquired(Self {
                conn,
                cursor: SplicedBackendCursor::new(pipe),
            }),
            None => SplicedAcquireOutcome::Buffered(conn),
        }
    }

    #[cfg(test)]
    fn from_parts(conn: crate::pool::ConnectionGuard, cursor: SplicedBackendCursor) -> Self {
        Self { conn, cursor }
    }

    #[cfg(test)]
    fn has_pending_bytes(&self) -> bool {
        self.conn.has_pending_bytes()
    }

    #[inline]
    pub(crate) const fn is_empty(&self) -> bool {
        self.cursor.is_empty()
    }

    #[inline]
    pub(crate) const fn remaining_bytes(&self) -> usize {
        self.cursor.remaining_bytes()
    }

    pub(crate) fn writer(&mut self) -> impl AsyncWrite + Unpin + '_ {
        self.conn.writer()
    }

    pub(crate) async fn wait_for_input(&mut self) -> std::io::Result<()> {
        self.conn.wait_for_input().await
    }

    pub(crate) fn has_tls_buffered_plaintext(&mut self) -> bool {
        self.conn.has_tls_buffered_plaintext()
    }

    pub(crate) const fn is_borrowed_stateful(&self) -> bool {
        self.conn.is_borrowed_stateful()
    }

    /// Reclaim the guard only when no unframed bytes remain in the splice pipe.
    pub(crate) fn into_clean_guard(
        self,
        pool: &crate::pool::BufferPool,
    ) -> CleanGuardOutcome<Self> {
        if self.cursor.is_empty() {
            self.cursor.release_or_drop(pool);
            CleanGuardOutcome::Clean(self.conn)
        } else {
            CleanGuardOutcome::Dirty(self)
        }
    }

    /// Drain all remaining pipe bytes into this exact guard's pending queue
    /// in wire order and release the empty pipe.
    pub(crate) fn drain_into_guard(
        mut self,
        pool: &crate::pool::BufferPool,
    ) -> anyhow::Result<crate::pool::ConnectionGuard> {
        SplicedBackendCursor::drain_pipe_into_pending_tail(
            self.cursor.pipe,
            0,
            self.conn.framing_stream(FramerAccess(())),
            pool,
        )?;
        Ok(self.conn)
    }

    pub(crate) fn fail_client(self, pool: &crate::pool::BufferPool) {
        self.cursor.release_or_drop(pool);
        self.conn.fail_client();
    }

    pub(crate) fn fail_backend(self, pool: &crate::pool::BufferPool) {
        self.cursor.release_or_drop(pool);
        self.conn.fail_backend();
    }
}

/// Only the splice implementation can turn an output target back into a socket.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(crate) struct SpliceTarget<'a>(&'a tokio::net::TcpStream);

#[cfg(target_os = "linux")]
impl<'a> From<&'a tokio::net::TcpStream> for SpliceTarget<'a> {
    fn from(socket: &'a tokio::net::TcpStream) -> Self {
        Self(socket)
    }
}

#[cfg(target_os = "linux")]
pub(crate) struct SplicedForwardRequest<'a, 'pool> {
    pub(crate) conn: SplicedConnection,
    pub(crate) client_tcp: SpliceTarget<'a>,
    pub(crate) request: &'a crate::protocol::RequestContext,
    pub(crate) pool: &'pool crate::pool::BufferPool,
    pub(crate) backend_id: crate::types::BackendId,
    pub(crate) sample_timing: bool,
    pub(crate) status_deadline: StatusLineDeadline,
}

#[cfg(target_os = "linux")]
pub(crate) enum SplicedForwardOutcome<'pool> {
    Forwarded {
        conn: SplicedConnection,
        status_code: crate::protocol::StatusCode,
        bytes_written: crate::session::response_transfer::ClientBytesWritten,
        first_read_at: Option<std::time::Instant>,
        bytes_received: crate::session::response_transfer::BackendBytesRead,
    },
    FallbackExchange(BackendResponseExchange<'pool>),
}

#[cfg(target_os = "linux")]
pub(crate) enum SplicedForwardError {
    BeforeClientDelivery {
        conn: crate::pool::ConnectionGuard,
        error: anyhow::Error,
        progress: crate::session::response_transfer::TransferProgress,
    },
    AfterClientDelivery {
        conn: crate::pool::ConnectionGuard,
        error: crate::session::response_transfer::ResponseTransferError,
        progress: crate::session::response_transfer::TransferProgress,
    },
}

#[cfg(target_os = "linux")]
impl std::fmt::Debug for SplicedForwardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BeforeClientDelivery {
                error, progress, ..
            } => f
                .debug_struct("BeforeClientDelivery")
                .field("error", error)
                .field("progress", progress)
                .finish_non_exhaustive(),
            Self::AfterClientDelivery {
                error, progress, ..
            } => f
                .debug_struct("AfterClientDelivery")
                .field("error", error)
                .field("progress", progress)
                .finish_non_exhaustive(),
        }
    }
}

#[cfg(target_os = "linux")]
async fn write_all_tcp(
    policy: crate::stream::write_idle::WritePolicy,
    client_tcp: &tokio::net::TcpStream,
    mut bytes: &[u8],
) -> Result<usize, (usize, std::io::Error)> {
    let total = bytes.len();
    let mut written = 0usize;
    while !bytes.is_empty() {
        let n = match policy
            .write_once(async {
                loop {
                    client_tcp.writable().await?;
                    match client_tcp.try_write(bytes) {
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue;
                        }
                        result => return result,
                    }
                }
            })
            .await
        {
            Ok(n) => n,
            Err(err) => return Err((written, err)),
        };
        if n == 0 {
            return Err((written, std::io::ErrorKind::WriteZero.into()));
        }
        written += n;
        bytes = &bytes[n..];
    }
    Ok(total)
}

#[cfg(target_os = "linux")]
fn format_rewritten_status_line(status_line: &[u8], span: Range<usize>) -> Box<[u8]> {
    let prefix = &status_line[..span.start];
    let suffix = &status_line[span.end..];
    let mut buf = Vec::with_capacity(prefix.len() + 1 + suffix.len());
    buf.extend_from_slice(prefix);
    buf.push(b'0');
    buf.extend_from_slice(suffix);
    buf.into_boxed_slice()
}

#[cfg(target_os = "linux")]
struct SplicedFallbackTarget<'a, 'pool> {
    request: &'a crate::protocol::RequestContext,
    pool: &'pool crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
    status_deadline: StatusLineDeadline,
}

#[cfg(target_os = "linux")]
async fn fallback_from_spliced_cursor<'pool>(
    cursor: SplicedBackendCursor,
    mut conn: crate::pool::ConnectionGuard,
    target: SplicedFallbackTarget<'_, 'pool>,
) -> Result<SplicedForwardOutcome<'pool>, Box<SplicedForwardError>> {
    let initial_buf = match cursor
        .drain_into_pending_returning_initial(conn.framing_stream(FramerAccess(())), target.pool)
    {
        Ok(buf) => buf,
        Err(error) => {
            return Err(Box::new(SplicedForwardError::BeforeClientDelivery {
                conn,
                error,
                progress: crate::session::response_transfer::TransferProgress::default(),
            }));
        }
    };
    fallback_to_buffer(conn, initial_buf, target).await
}

#[cfg(target_os = "linux")]
async fn fallback_to_buffer<'pool>(
    conn: crate::pool::ConnectionGuard,
    buffer: crate::pool::PooledBuffer,
    target: SplicedFallbackTarget<'_, 'pool>,
) -> Result<SplicedForwardOutcome<'pool>, Box<SplicedForwardError>> {
    match BackendResponseExchange::read(
        conn,
        target.request,
        buffer,
        target.pool,
        target.backend_id,
        target.status_deadline,
    )
    .await
    {
        Ok(exchange) => Ok(SplicedForwardOutcome::FallbackExchange(exchange)),
        Err(failure) => {
            let (conn, error) = *failure;
            let bytes_read = status_line_bytes_read(&error);
            Err(Box::new(SplicedForwardError::BeforeClientDelivery {
                conn,
                error,
                progress: crate::session::response_transfer::TransferProgress::new(
                    crate::session::response_transfer::BackendBytesRead::new(bytes_read),
                    crate::session::response_transfer::ClientBytesWritten::new(0),
                ),
            }))
        }
    }
}

#[cfg(target_os = "linux")]
struct SplicedClientContext<'a, 'pool> {
    policy: crate::stream::write_idle::WritePolicy,
    client_tcp: &'a tokio::net::TcpStream,
    request: &'a crate::protocol::RequestContext,
    pool: &'pool crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
}

#[cfg(target_os = "linux")]
enum SplicedClientWriteStep<'pool> {
    Sent {
        cursor: SplicedBackendCursor,
        conn: crate::pool::ConnectionGuard,
    },
    Return(Result<SplicedForwardOutcome<'pool>, Box<SplicedForwardError>>),
}

#[cfg(target_os = "linux")]
async fn write_pipe_prefix_fallback(
    ctx: &SplicedClientContext<'_, '_>,
    pipe: &mut crate::stream::SplicePipePair,
    mut remaining: usize,
) -> Result<
    usize,
    (
        usize,
        crate::session::response_transfer::ResponseTransferError,
    ),
> {
    let mut written_total = 0usize;
    let mut buf = ctx.pool.acquire();
    while remaining > 0 {
        let n = match buf.read_from_splice_pipe_up_to(pipe, remaining) {
            Ok(0) => {
                return Err((
                    written_total,
                    crate::session::response_transfer::ResponseTransferError::Io(anyhow::anyhow!(
                        "splice pipe p1 unexpectedly empty during client fallback write"
                    ))
                    .after_client_delivery(),
                ));
            }
            Ok(n) => n,
            Err(err) => {
                return Err((
                    written_total,
                    crate::session::response_transfer::ResponseTransferError::Io(
                        anyhow::Error::from(err)
                            .context("failed to drain splice pipe during client fallback write"),
                    )
                    .after_client_delivery(),
                ));
            }
        };
        if let Err((written, err)) = write_all_tcp(ctx.policy, ctx.client_tcp, &buf[..n]).await {
            return Err((
                written_total + written,
                crate::session::response_transfer::ResponseTransferError::from_client_write(err),
            ));
        }
        written_total += n;
        remaining -= n;
    }
    Ok(written_total)
}

#[cfg(target_os = "linux")]
async fn send_pipe_prefix_to_client<'a, 'pool>(
    mut cursor: SplicedBackendCursor,
    conn: crate::pool::ConnectionGuard,
    ctx: &SplicedClientContext<'a, 'pool>,
    to_send: usize,
    bytes_written: usize,
    bytes_received: u64,
    client_splice_denied: &mut bool,
) -> SplicedClientWriteStep<'pool> {
    use crate::session::response_transfer::TransferProgress;

    if *client_splice_denied {
        return match write_pipe_prefix_fallback(ctx, &mut cursor.pipe, to_send).await {
            Ok(_) => SplicedClientWriteStep::Sent { cursor, conn },
            Err((sent, error)) => SplicedClientWriteStep::Return(Err(Box::new(
                SplicedForwardError::AfterClientDelivery {
                    conn,
                    error,
                    progress: TransferProgress::new(
                        crate::session::response_transfer::BackendBytesRead::new(
                            bytes_received.max(bytes_written.saturating_add(sent) as u64),
                        ),
                        crate::session::response_transfer::ClientBytesWritten::new(
                            bytes_written.saturating_add(sent) as u64,
                        ),
                    ),
                },
            ))),
        };
    }

    let before_buffered = cursor.pipe.buffered();
    #[cfg(test)]
    let splice_res = if let Some(err) = cursor.injected_client_splice_error.take() {
        Err(err)
    } else {
        cursor
            .pipe
            .splice_to_tcp_with_policy(ctx.client_tcp, to_send, ctx.policy)
            .await
    };
    #[cfg(not(test))]
    let splice_res = cursor
        .pipe
        .splice_to_tcp_with_policy(ctx.client_tcp, to_send, ctx.policy)
        .await;

    match splice_res {
        Ok(_) => SplicedClientWriteStep::Sent { cursor, conn },
        Err(err) => {
            if crate::stream::is_splice_syscall_unsupported(&err)
                && cursor.pipe.buffered() == before_buffered
            {
                ctx.pool.mark_splice_unsupported();
                if bytes_written == 0 {
                    return SplicedClientWriteStep::Return(
                        fallback_from_spliced_cursor(
                            cursor,
                            conn,
                            SplicedFallbackTarget {
                                request: ctx.request,
                                pool: ctx.pool,
                                backend_id: ctx.backend_id,
                                status_deadline: StatusLineDeadline::default_backend_read(),
                            },
                        )
                        .await,
                    );
                }
                *client_splice_denied = true;
                return match write_pipe_prefix_fallback(ctx, &mut cursor.pipe, to_send).await {
                    Ok(_) => SplicedClientWriteStep::Sent { cursor, conn },
                    Err((sent, error)) => SplicedClientWriteStep::Return(Err(Box::new(
                        SplicedForwardError::AfterClientDelivery {
                            conn,
                            error,
                            progress: TransferProgress::new(
                                crate::session::response_transfer::BackendBytesRead::new(
                                    bytes_received.max(bytes_written.saturating_add(sent) as u64),
                                ),
                                crate::session::response_transfer::ClientBytesWritten::new(
                                    bytes_written.saturating_add(sent) as u64,
                                ),
                            ),
                        },
                    ))),
                };
            }
            let sent = before_buffered
                .saturating_sub(cursor.pipe.buffered())
                .min(to_send);
            let total_written = bytes_written.saturating_add(sent) as u64;
            let total_read =
                bytes_received.max(bytes_written.saturating_add(before_buffered) as u64);
            SplicedClientWriteStep::Return(Err(Box::new(
                SplicedForwardError::AfterClientDelivery {
                    conn,
                    error:
                        crate::session::response_transfer::ResponseTransferError::from_client_write(
                            err,
                        ),
                    progress: TransferProgress::new(
                        crate::session::response_transfer::BackendBytesRead::new(total_read),
                        crate::session::response_transfer::ClientBytesWritten::new(total_written),
                    ),
                },
            )))
        }
    }
}

#[cfg(target_os = "linux")]
enum InitialSpliceScan {
    Forward {
        status_code: crate::protocol::StatusCode,
        status_line_end: usize,
        rewritten_status: Option<Box<[u8]>>,
        body_to_send: usize,
        complete: bool,
    },
    Fallback,
    TeeUnsupported,
    IoError(std::io::Error),
}

/// Frame and zero-copy splice a pass-through multiline response from backend
/// TCP directly to client TCP via [`SplicedBackendCursor`].
///
/// Falls back to [`SplicedForwardOutcome::FallbackExchange`] before writing any
/// bytes to `client_tcp` whenever the status line is incomplete in the current
/// buffer, invalid, non-2xx, or single-line.
#[cfg(target_os = "linux")]
pub(crate) async fn forward_spliced_passthrough_response<'a, 'pool>(
    params: SplicedForwardRequest<'a, 'pool>,
) -> Result<SplicedForwardOutcome<'pool>, Box<SplicedForwardError>> {
    forward_spliced_with_policy(params, crate::stream::write_idle::WritePolicy::Dedicated).await
}

#[cfg(target_os = "linux")]
fn scan_spliced_body_tiles(
    pipe: &mut crate::stream::SplicePipePair,
    framer: &mut MultilineFramer,
) -> std::io::Result<(usize, bool)> {
    let mut body_to_send = 0usize;
    let mut complete = false;
    while !complete {
        let chunk = pipe.next_scan_chunk()?;
        if chunk.is_empty() {
            break;
        }
        let chunk_len = chunk.len();
        match framer
            .split_chunk(chunk, PackedPendingBytesPolicy::Allow)
            .expect("pending bytes policy cannot reject trailing bytes")
        {
            ChunkProgress::Complete(CompleteChunk { consumed }) => {
                body_to_send += consumed.0;
                pipe.consume_scan_bytes(consumed.0);
                complete = true;
            }
            ChunkProgress::Incomplete => {
                body_to_send += chunk_len;
                pipe.consume_scan_bytes(chunk_len);
            }
        }
    }
    Ok((body_to_send, complete))
}

#[cfg(target_os = "linux")]
enum PendingSplicePrefix {
    Ready {
        buffer: crate::pool::PooledBuffer,
        range: Range<usize>,
        status_code: crate::protocol::StatusCode,
        framer: MultilineFramer,
    },
    Fallback,
}

/// Inspect a single leading pooled pending segment before entering `splice`.
///
/// Only incomplete `2xx` multiline responses hand off to `splice`: complete,
/// non-2xx, overflowed, or borrowed-stateful pending buffers stay on the
/// buffered path with zero extra socket reads.
#[cfg(target_os = "linux")]
fn take_incomplete_pending_prefix_for_splice(
    conn: &mut crate::pool::ConnectionGuard,
    request: &crate::protocol::RequestContext,
) -> PendingSplicePrefix {
    if conn.is_borrowed_stateful() {
        return PendingSplicePrefix::Fallback;
    }
    let Some((buffer, range)) = conn
        .framing_stream(FramerAccess(()))
        .take_leading_pooled_pending_input()
    else {
        return PendingSplicePrefix::Fallback;
    };
    if conn.framing_stream(FramerAccess(())).has_pending_bytes() {
        let _ = conn
            .framing_stream(FramerAccess(()))
            .queue_pooled_pending_bytes_first(buffer, range);
        return PendingSplicePrefix::Fallback;
    }
    let prefix = &buffer[range.clone()];
    let Some((status_code, status_line_end)) = successful_multiline_status(request, prefix) else {
        let _ = conn
            .framing_stream(FramerAccess(()))
            .queue_pooled_pending_bytes_first(buffer, range);
        return PendingSplicePrefix::Fallback;
    };
    let mut framer = MultilineFramer::default();
    framer.update(&prefix[..status_line_end]);
    match framer
        .split_chunk(&prefix[status_line_end..], PackedPendingBytesPolicy::Allow)
        .expect("pending bytes policy cannot reject trailing bytes")
    {
        ChunkProgress::Incomplete => PendingSplicePrefix::Ready {
            buffer,
            range,
            status_code,
            framer,
        },
        ChunkProgress::Complete(_) => {
            let _ = conn
                .framing_stream(FramerAccess(()))
                .queue_pooled_pending_bytes_first(buffer, range);
            PendingSplicePrefix::Fallback
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) async fn forward_spliced_with_policy<'a, 'pool>(
    params: SplicedForwardRequest<'a, 'pool>,
    policy: crate::stream::write_idle::WritePolicy,
) -> Result<SplicedForwardOutcome<'pool>, Box<SplicedForwardError>> {
    let SplicedForwardRequest {
        conn: SplicedConnection {
            mut conn,
            mut cursor,
        },
        client_tcp: SpliceTarget(client_tcp),
        request,
        pool,
        backend_id,
        sample_timing,
        mut status_deadline,
    } = params;

    let mut write_stats = ResponseWriteStats::default();
    let mut bytes_received: u64 = 0;
    let mut client_splice_denied = false;
    let client_ctx = SplicedClientContext {
        policy,
        client_tcp,
        request,
        pool,
        backend_id,
    };

    let (status_code, mut framer, first_read_at, mut pending_send) = if conn
        .framing_stream(FramerAccess(()))
        .has_pending_bytes()
    {
        if !cursor.is_empty() {
            cursor.release_or_drop(pool);
            return Err(Box::new(SplicedForwardError::BeforeClientDelivery {
                conn,
                error: anyhow::anyhow!(
                    "spliced passthrough received both pending bytes and non-empty splice cursor"
                ),
                progress: crate::session::response_transfer::TransferProgress::default(),
            }));
        }
        match take_incomplete_pending_prefix_for_splice(&mut conn, request) {
            PendingSplicePrefix::Ready {
                buffer,
                range,
                status_code,
                framer,
            } => {
                let first_read_at = sample_timing.then(std::time::Instant::now);
                let prefix = &buffer[range];
                let prefix_len = prefix.len() as u64;
                if let Err((written, err)) = write_all_tcp(policy, client_tcp, prefix).await {
                    drop(buffer);
                    cursor.release_or_drop(pool);
                    return Err(Box::new(SplicedForwardError::AfterClientDelivery {
                        conn,
                        error:
                            crate::session::response_transfer::ResponseTransferError::from_client_write(
                                err,
                            )
                            .after_client_delivery(),
                        progress: crate::session::response_transfer::TransferProgress::new(
                            crate::session::response_transfer::BackendBytesRead::new(prefix_len),
                            crate::session::response_transfer::ClientBytesWritten::new(
                                written as u64,
                            ),
                        ),
                    }));
                }
                let sent_len = prefix.len();
                drop(buffer);
                write_stats.add_chunk(sent_len);
                bytes_received += sent_len as u64;
                (status_code, framer, first_read_at, (0usize, false))
            }
            PendingSplicePrefix::Fallback => {
                cursor.release_or_drop(pool);
                let buffer =
                    take_queued_input_or_acquire_empty(conn.framing_stream(FramerAccess(())), pool);
                return fallback_to_buffer(
                    conn,
                    buffer,
                    SplicedFallbackTarget {
                        request,
                        pool,
                        backend_id,
                        status_deadline,
                    },
                )
                .await;
            }
        }
    } else {
        let read = {
            let Some(backend_tcp) = conn.framing_stream(FramerAccess(())).as_tcp_stream() else {
                cursor.release_or_drop(pool);
                return Err(Box::new(SplicedForwardError::BeforeClientDelivery {
                    conn,
                    error: anyhow::anyhow!("spliced passthrough requires plain TCP backend stream"),
                    progress: crate::session::response_transfer::TransferProgress::default(),
                }));
            };
            let splice_result = cursor
                .splice_from_backend_if_empty_with_deadline(
                    backend_tcp,
                    pool.buffer_size_bytes(),
                    &mut status_deadline,
                )
                .await;
            match splice_result {
                Ok(n) => n,
                Err(error) => {
                    if crate::stream::is_splice_syscall_unsupported(&error) {
                        pool.mark_splice_unsupported();
                        if cursor.pipe.is_empty() {
                            pool.release_splice_pipe(cursor.pipe);
                            return fallback_to_buffer(
                                conn,
                                pool.acquire(),
                                SplicedFallbackTarget {
                                    request,
                                    pool,
                                    backend_id,
                                    status_deadline,
                                },
                            )
                            .await;
                        }
                        return fallback_from_spliced_cursor(
                            cursor,
                            conn,
                            SplicedFallbackTarget {
                                request,
                                pool,
                                backend_id,
                                status_deadline,
                            },
                        )
                        .await;
                    }
                    let buffered = cursor.pipe.buffered() as u64;
                    cursor.release_or_drop(pool);
                    let err = if let Some(timeout) = error
                        .get_ref()
                        .and_then(|inner| inner.downcast_ref::<StatusLineTimeout>())
                    {
                        anyhow::Error::new(*timeout)
                            .context("failed to splice initial backend bytes")
                    } else {
                        anyhow::Error::from(error).context("failed to splice initial backend bytes")
                    };
                    return Err(Box::new(SplicedForwardError::BeforeClientDelivery {
                        conn,
                        error: err,
                        progress: crate::session::response_transfer::TransferProgress::new(
                            crate::session::response_transfer::BackendBytesRead::new(buffered),
                            crate::session::response_transfer::ClientBytesWritten::new(0),
                        ),
                    }));
                }
            }
        };
        if read == 0 {
            cursor.release_or_drop(pool);
            return Err(Box::new(SplicedForwardError::BeforeClientDelivery {
                conn,
                error: anyhow::anyhow!("Backend connection closed unexpectedly"),
                progress: crate::session::response_transfer::TransferProgress::default(),
            }));
        }

        let borrowed_stateful = conn.is_borrowed_stateful();
        let mut framer = MultilineFramer::default();

        // Scan using the pipe pair's persistent L2-resident scratch buffer so
        // pipelined bytes after `\r\n.\r\n` stay in `p2`/scan cache without being
        // re-`tee`'d or re-copied on the next response.
        let initial_scan = match cursor
            .pipe
            .fill_scan_buf_if_short(crate::constants::buffer::COMMAND)
        {
            Ok([]) => InitialSpliceScan::IoError(std::io::Error::other(
                "splice pipe scan returned 0 bytes for non-empty pipe",
            )),
            Err(err) if crate::stream::is_splice_syscall_unsupported(&err) => {
                InitialSpliceScan::TeeUnsupported
            }
            Err(err) => InitialSpliceScan::IoError(err),
            Ok(initial_slice) => {
                if let Some((status_code, status_line_end)) =
                    successful_multiline_status(request, initial_slice)
                {
                    let rewritten_status = if borrowed_stateful
                        && request.route_class()
                            == crate::protocol::RequestRouteClass::ArticleByMessageId
                        && (220..=223).contains(&status_code.as_u16())
                    {
                        borrowed_nonzero_article_number_span(&initial_slice[..status_line_end]).map(
                            |span| {
                                format_rewritten_status_line(
                                    &initial_slice[..status_line_end],
                                    span,
                                )
                            },
                        )
                    } else {
                        None
                    };
                    framer.update(&initial_slice[..status_line_end]);
                    cursor.pipe.consume_scan_bytes(status_line_end);

                    match scan_spliced_body_tiles(&mut cursor.pipe, &mut framer) {
                        Ok((body_to_send, complete)) => InitialSpliceScan::Forward {
                            status_code,
                            status_line_end,
                            rewritten_status,
                            body_to_send,
                            complete,
                        },
                        Err(err) => InitialSpliceScan::IoError(err),
                    }
                } else {
                    InitialSpliceScan::Fallback
                }
            }
        };

        let (
            status_code,
            status_line_end,
            rewritten_status,
            initial_body_to_send,
            initial_complete,
        ) = match initial_scan {
            InitialSpliceScan::Forward {
                status_code,
                status_line_end,
                rewritten_status,
                body_to_send,
                complete,
            } => (
                status_code,
                status_line_end,
                rewritten_status,
                body_to_send,
                complete,
            ),
            InitialSpliceScan::Fallback | InitialSpliceScan::TeeUnsupported => {
                if matches!(initial_scan, InitialSpliceScan::TeeUnsupported) {
                    pool.mark_splice_unsupported();
                }
                return fallback_from_spliced_cursor(
                    cursor,
                    conn,
                    SplicedFallbackTarget {
                        request,
                        pool,
                        backend_id,
                        status_deadline,
                    },
                )
                .await;
            }
            InitialSpliceScan::IoError(error) => {
                let buffered = cursor.pipe.buffered() as u64;
                cursor.release_or_drop(pool);
                return Err(Box::new(SplicedForwardError::BeforeClientDelivery {
                    conn,
                    error: anyhow::Error::from(error)
                        .context("failed to tee initial spliced backend bytes"),
                    progress: crate::session::response_transfer::TransferProgress::new(
                        crate::session::response_transfer::BackendBytesRead::new(buffered),
                        crate::session::response_transfer::ClientBytesWritten::new(0),
                    ),
                }));
            }
        };

        let first_read_at = sample_timing.then(std::time::Instant::now);
        let initial_pipe_to_send = if let Some(rewritten_buf) = rewritten_status {
            if let Err((written, err)) = write_all_tcp(policy, client_tcp, &rewritten_buf).await {
                let buffered = cursor.pipe.buffered() as u64;
                cursor.release_or_drop(pool);
                return Err(Box::new(SplicedForwardError::AfterClientDelivery {
                    conn,
                    error:
                        crate::session::response_transfer::ResponseTransferError::from_client_write(
                            err,
                        ),
                    progress: crate::session::response_transfer::TransferProgress::new(
                        crate::session::response_transfer::BackendBytesRead::new(
                            bytes_received.saturating_add(buffered.max(status_line_end as u64)),
                        ),
                        crate::session::response_transfer::ClientBytesWritten::new(written as u64),
                    ),
                }));
            }
            write_stats.add_chunk(rewritten_buf.len());
            if let Err(err) = cursor.pipe.discard_from_p1(status_line_end) {
                let buffered = cursor.pipe.buffered() as u64;
                drop(cursor);
                return Err(Box::new(SplicedForwardError::AfterClientDelivery {
                    conn,
                    error: crate::session::response_transfer::ResponseTransferError::LocalPipe(
                        anyhow::Error::from(err)
                            .context("failed to discard rewritten status line from splice pipe"),
                    )
                    .after_client_delivery(),
                    progress: crate::session::response_transfer::TransferProgress::new(
                        crate::session::response_transfer::BackendBytesRead::new(
                            bytes_received.saturating_add(buffered.max(status_line_end as u64)),
                        ),
                        crate::session::response_transfer::ClientBytesWritten::new(
                            write_stats.bytes_written_u64(),
                        ),
                    ),
                }));
            }
            bytes_received += status_line_end as u64;
            initial_body_to_send
        } else {
            status_line_end + initial_body_to_send
        };

        (
            status_code,
            framer,
            first_read_at,
            (initial_pipe_to_send, initial_complete),
        )
    };

    let mut body_progress = BodyReadProgress::default();
    #[cfg(test)]
    let mut body_timing = BodyTransferTiming::default();

    loop {
        let (to_send, is_complete) = pending_send;
        if is_complete && cursor.pipe.buffered() == to_send {
            // A disconnect during the final send leaves this backend clean.
            conn.finish_frame(FramerAccess(()));
        }
        if to_send > 0 {
            match send_pipe_prefix_to_client(
                cursor,
                conn,
                &client_ctx,
                to_send,
                write_stats.bytes_written,
                bytes_received,
                &mut client_splice_denied,
            )
            .await
            {
                SplicedClientWriteStep::Sent {
                    cursor: next_cursor,
                    conn: next_conn,
                } => {
                    cursor = next_cursor;
                    conn = next_conn;
                }
                SplicedClientWriteStep::Return(outcome) => return outcome,
            }
            write_stats.add_chunk(to_send);
            bytes_received += to_send as u64;
        }

        if is_complete {
            write_stats.record();
            conn.finish_frame(FramerAccess(()));
            return Ok(SplicedForwardOutcome::Forwarded {
                conn: SplicedConnection { conn, cursor },
                status_code,
                bytes_written: crate::session::response_transfer::ClientBytesWritten::new(
                    write_stats.bytes_written_u64(),
                ),
                first_read_at,
                bytes_received: crate::session::response_transfer::BackendBytesRead::new(
                    bytes_received,
                ),
            });
        }

        // At this point we have sent either the buffered prefix, a rewritten
        // status, or the first pipe segment (which includes the status).
        use crate::session::response_transfer::{
            BackendBytesRead, ClientBytesWritten, ResponseTransferError, TransferProgress,
        };
        let failed = |conn, error: ResponseTransferError, buffered: usize| {
            Box::new(SplicedForwardError::AfterClientDelivery {
                conn,
                error: error.after_client_delivery(),
                progress: TransferProgress::new(
                    BackendBytesRead::new(bytes_received.saturating_add(buffered as u64)),
                    ClientBytesWritten::new(write_stats.bytes_written_u64()),
                ),
            })
        };
        if cursor.pipe.is_empty() {
            let Some(backend_tcp) = conn.framing_stream(FramerAccess(())).as_tcp_stream() else {
                let error = ResponseTransferError::Io(anyhow::anyhow!(
                    "backend stream ceased to be plain TCP mid-splice"
                ));
                return Err(failed(conn, error, 0));
            };
            let read = body_progress
                .read_with_timeout(
                    #[cfg(test)]
                    &mut body_timing,
                    cursor.splice_from_backend_if_empty(backend_tcp, pool.buffer_size_bytes()),
                    backend_id,
                    bytes_received,
                )
                .await;
            match read {
                Ok(0) => {
                    return Err(failed(
                        conn,
                        ResponseTransferError::BackendEof {
                            backend_id,
                            bytes_received,
                        },
                        0,
                    ));
                }
                Ok(_) => {}
                Err(error) => return Err(failed(conn, error, cursor.pipe.buffered())),
            }
        }

        // Scan newly spliced bytes in L2-resident tiles from `p2`, stopping as
        // soon as the response terminates so trailing pipelined bytes remain in
        // `p2`/scan cache for the next response without re-copying.
        let next_step = match scan_spliced_body_tiles(&mut cursor.pipe, &mut framer) {
            Ok((0, _)) => Err(std::io::Error::other(
                "splice pipe scan returned 0 bytes for non-empty pipe",
            )),
            Ok(step) => Ok(step),
            Err(err) => Err(err),
        };

        pending_send = match next_step {
            Ok(step) => step,
            Err(err) => {
                let error = ResponseTransferError::Io(
                    anyhow::Error::from(err)
                        .context("failed to tee remaining response body via splice"),
                );
                return Err(failed(conn, error, cursor.pipe.buffered()));
            }
        };
        // Only the scanned prefix belongs to this reply. A tiny final read
        // completes it even at the progress deadline.
        if let Err(error) = body_progress.record_chunk_progress(
            pending_send.0,
            pending_send.1,
            backend_id,
            bytes_received,
        ) {
            return Err(failed(conn, error, cursor.pipe.buffered()));
        }
    }
}

/// The first line fills a single read buffer exactly. The following reply
/// remains inside rustls, invisible to the ordinary pending-input queue.
#[cfg(test)]
pub(crate) use tests::tls_passthrough_tests::tls_connection_pair;

#[cfg(test)]
pub(crate) async fn test_buffered_tls_exchange<'a>(
    pool: &'a crate::pool::BufferPool,
    status: crate::protocol::StatusCode,
) -> (
    BackendResponseExchange<'a>,
    crate::pool::DeadpoolConnectionProvider,
    tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
) {
    let (conn, mut server) = tests::tls_passthrough_tests::tls_connection_pair().await;
    let provider = conn.provider().clone();
    let request = crate::protocol::RequestContext::parse(b"STAT <a@example>\r\n").unwrap();
    let mut record = format!("{} 0 <a@example> ", status.as_u16()).into_bytes();
    record.resize(pool.buffer_size_bytes() - 2, b'x');
    record.extend_from_slice(b"\r\n430 Missing\r\n");
    server.write_all(&record).await.unwrap();
    server.flush().await.unwrap();
    let exchange = read_exchange_for_already_sent_request(
        conn,
        &request,
        pool,
        crate::types::BackendId::from_index(0),
    )
    .await
    .unwrap();
    assert_eq!(exchange.status_code(), Some(status));
    (exchange, provider, server)
}

#[cfg(test)]
pub(crate) fn test_tls_acceptor() -> tokio_rustls::TlsAcceptor {
    tests::tls_passthrough_tests::test_tls_acceptor()
}

#[cfg(test)]
mod tests {
    mod contract_fixtures {
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/response_contract.rs"
        ));
    }

    use super::*;
    use crate::session::response_transfer::ResponseTransferError;
    use crate::types::BufferSize;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn request_kind(shape: contract_fixtures::RequestShape) -> crate::protocol::RequestKind {
        match shape {
            contract_fixtures::RequestShape::Article => crate::protocol::RequestKind::Article,
            contract_fixtures::RequestShape::Body => crate::protocol::RequestKind::Body,
            contract_fixtures::RequestShape::Head => crate::protocol::RequestKind::Head,
            contract_fixtures::RequestShape::Stat => crate::protocol::RequestKind::Stat,
            contract_fixtures::RequestShape::Group => crate::protocol::RequestKind::Group,
            contract_fixtures::RequestShape::ListGroup => crate::protocol::RequestKind::ListGroup,
        }
    }

    const EXHAUSTIVE_BYTES: [u8; 4] = *b"\r\n.x";

    // RFC 3977 §§3.1.1, 6.1, 6.2, 9.4 and 9.7. Build the complete
    // transcript from logical lines before choosing any read boundaries.
    // Neither classification nor expected offsets come from the parser.
    mod transcript {
        use proptest::prelude::*;

        #[derive(Clone, Debug)]
        pub(super) struct Reply {
            pub command: &'static [u8],
            pub wire: Vec<u8>,
            pub content_end: usize,
        }

        pub(super) fn body(lines: &[Vec<u8>]) -> Vec<u8> {
            let mut bytes = Vec::new();
            for line in lines {
                if line.first() == Some(&b'.') {
                    bytes.push(b'.');
                }
                bytes.extend_from_slice(line);
                bytes.extend_from_slice(b"\r\n");
            }
            bytes
        }

        impl Reply {
            pub fn single(command: &'static [u8], status: &[u8]) -> Self {
                Self {
                    command,
                    wire: status.to_vec(),
                    content_end: status.len(),
                }
            }

            pub fn block(command: &'static [u8], status: &[u8], lines: &[Vec<u8>]) -> Self {
                let mut wire = status.to_vec();
                wire.extend(body(lines));
                let content_end = wire.len();
                wire.extend_from_slice(b".\r\n");
                Self {
                    command,
                    wire,
                    content_end,
                }
            }

            pub fn body(lines: &[Vec<u8>]) -> Self {
                Self::block(b"BODY <a@example>\r\n", b"222 0 <a@example>\r\n", lines)
            }
        }

        pub(super) fn body_lines() -> impl Strategy<Value = Vec<Vec<u8>>> {
            let octet = prop_oneof![1u8..=9, 11u8..=12, 14u8..=255];
            prop::collection::vec(
                prop_oneof![
                    1 => Just(vec![]),
                    1 => Just(b".".to_vec()),
                    1 => Just(b"..".to_vec()),
                    1 => Just(b".leading".to_vec()),
                    5 => prop::collection::vec(octet, 1..48),
                ],
                0..6,
            )
        }

        pub(super) fn fragments<'a>(bytes: &'a [u8], seeds: &[usize]) -> Vec<&'a [u8]> {
            let mut cuts = vec![0, 0, bytes.len(), bytes.len()];
            cuts.extend(seeds.iter().map(|seed| seed % (bytes.len() + 1)));
            cuts.sort_unstable();
            cuts.windows(2)
                .map(|pair| &bytes[pair[0]..pair[1]])
                .collect()
        }

        pub(super) fn multiline() -> impl Strategy<Value = Reply> {
            prop_oneof![
                body_lines().prop_map(|lines| Reply::body(&lines)),
                body_lines().prop_map(|mut lines| {
                    lines.insert(0, vec![]);
                    lines.insert(0, b"Message-ID: <a@example>".to_vec());
                    Reply::block(b"ARTICLE <a@example>\r\n", b"220 0 <a@example>\r\n", &lines)
                }),
                prop::sample::select(vec![
                    Reply::block(
                        b"HEAD <a@example>\r\n",
                        b"221 0 <a@example>\r\n",
                        &[
                            b"Message-ID: <a@example>".to_vec(),
                            b"Subject: test".to_vec(),
                            b" folded".to_vec()
                        ]
                    ),
                    Reply::block(
                        b"LISTGROUP example\r\n",
                        b"211 1 1 1 example\r\n",
                        &[b"1".to_vec()]
                    ),
                    Reply::block(b"LIST\r\n", b"215 list\r\n", &[b"example 1 1 y".to_vec()]),
                    Reply::block(
                        b"CAPABILITIES\r\n",
                        b"101 capabilities\r\n",
                        &[
                            b"VERSION 2".to_vec(),
                            b"READER".to_vec(),
                            b"LIST ACTIVE NEWSGROUPS HEADERS OVERVIEW.FMT".to_vec(),
                            b"OVER MSGID".to_vec(),
                            b"HDR".to_vec(),
                            b"NEWNEWS".to_vec()
                        ]
                    ),
                    Reply::block(b"HELP\r\n", b"100 help\r\n", &[b"Try LIST".to_vec()]),
                    Reply::block(
                        b"OVER <a@example>\r\n",
                        b"224 overview\r\n",
                        &[
                            b"0\ttest\ta@example\t1 Jan 2026 00:00:00 +0000\t<a@example>\t\t123\t1"
                                .to_vec()
                        ]
                    ),
                    Reply::block(
                        b"HDR Subject <a@example>\r\n",
                        b"225 headers\r\n",
                        &[b"0 test".to_vec()]
                    ),
                    Reply::block(
                        b"NEWNEWS * 20260101 000000 GMT\r\n",
                        b"230 news\r\n",
                        &[b"<a@example>".to_vec()]
                    ),
                    Reply::block(b"NEWGROUPS 20260101 000000 GMT\r\n", b"231 groups\r\n", &[]),
                ]),
            ]
        }

        pub(super) fn replies() -> impl Strategy<Value = Vec<Reply>> {
            let single = prop::sample::select(vec![
                Reply::single(b"STAT <a@example>\r\n", b"223 0 <a@example>\r\n"),
                Reply::single(b"GROUP missing\r\n", b"411 missing\r\n"),
                Reply::single(b"DATE\r\n", b"111 20260101000000\r\n"),
            ]);
            prop::collection::vec(prop_oneof![single, multiline()], 0..7).prop_map(|generated| {
                let mut records = vec![
                    Reply::single(b"GROUP example\r\n", b"211 1 1 1 example\r\n"),
                    Reply::block(
                        b"LISTGROUP example\r\n",
                        b"211 1 1 1 example\r\n",
                        &[b"1".to_vec()],
                    ),
                    Reply::single(b"ARTICLE <missing@example>\r\n", b"430 missing\r\n"),
                    Reply::body(&[]),
                ];
                records.extend(generated);
                records.push(Reply::body(&[b".".to_vec(), vec![1, 255]]));
                records
            })
        }
    }

    fn multiline_response_sequences() -> impl proptest::strategy::Strategy<Value = Vec<Vec<u8>>> {
        use proptest::prelude::*;
        prop::collection::vec(transcript::multiline(), 1..7).prop_map(|generated| {
            let mut responses = vec![
                transcript::Reply::body(&[]).wire,
                transcript::Reply::body(&[b".".to_vec(), b".leading".to_vec()]).wire,
            ];
            responses.extend(generated.into_iter().map(|record| record.wire));
            responses
        })
    }

    mod adversarial_properties {
        use super::transcript::{Reply, body_lines, fragments, replies};
        use super::*;
        use proptest::prelude::*;

        fn expected_client_prefix(
            records: &[Reply],
            locals: &[Vec<u8>],
            delivered: usize,
        ) -> Vec<u8> {
            let mut expected = Vec::new();
            let mut remaining = delivered;
            for (record, local) in records.iter().zip(locals) {
                let available = remaining.min(record.wire.len());
                expected.extend_from_slice(&record.wire[..available]);
                remaining -= available;
                if available != record.wire.len() {
                    break;
                }
                expected.extend_from_slice(local);
            }
            expected
        }

        #[test]
        fn exhaustive_short_transcripts_preserve_order_at_every_read_and_eof() {
            use crate::protocol::RequestKind::{Body, Help};
            // A bit at position n ends a read after byte n. All compositions
            // of each transcript occur once. Check each prefix before the
            // next read so an early completion cannot be hidden by later IO.
            let missing = (Body, b"430\r\n".as_slice());
            let help = (Help, b"100\r\n.\r\n".as_slice());
            let dot = (Help, b"100\r\n..\r\n.\r\n".as_slice());
            let blank = (Help, b"100\r\n\r\n.\r\n".as_slice());
            let mut partitions = 0;
            for (first, second) in [
                (missing, missing),
                (help, missing),
                (missing, help),
                (help, help),
                (dot, missing),
                (missing, dot),
                (blank, missing),
                (missing, blank),
            ] {
                let input = [first.1, second.1].concat();
                let expected = [first.1, b"500 local\r\n", second.1, b"501 local\r\n"].concat();
                for cuts in 0..1u32 << (input.len() - 1) {
                    let mut state = crate::session::SessionLoopState::default();
                    state.mark_backend_request_sent(first.0);
                    state.push_deferred_reply(b"500 local\r\n");
                    state.mark_backend_request_sent(second.0);
                    state.push_deferred_reply(b"501 local\r\n");
                    let mut start = 0;
                    let mut emitted = 0;
                    for end in 1..=input.len() {
                        if end != input.len() && cuts & (1 << (end - 1)) == 0 {
                            continue;
                        }
                        for write in state.client_writes_for_backend_read(&input[start..end]) {
                            let bytes = write.as_bytes();
                            assert_eq!(
                                bytes,
                                &expected[emitted..emitted + bytes.len()],
                                "input={input:?} cuts={cuts:b} end={end}"
                            );
                            emitted += bytes.len();
                        }
                        let done =
                            usize::from(end >= first.1.len()) + usize::from(end == input.len());
                        assert_eq!(state.pending_backend_reply_count(), 2 - done);
                        assert_eq!(state.has_deferred_replies(), done != 2);
                        assert!(!state.backend_requires_close());
                        assert_eq!(emitted, end + done * b"500 local\r\n".len());
                        start = end;
                    }
                    partitions += 1;
                }
            }
            assert_eq!(partitions, 205_312);
        }

        #[test]
        fn mismatched_article_success_never_exposes_a_body_as_the_next_reply() {
            use crate::protocol::{RequestContext, RequestKind};
            for (verb, expected) in [
                ("ARTICLE", 220),
                ("HEAD", 221),
                ("BODY", 222),
                ("STAT", 223),
            ] {
                let request =
                    RequestContext::parse(format!("{verb} <a@example>\r\n").as_bytes()).unwrap();
                for code in 200..300 {
                    let status = format!("{code} 0 <a@example>\r\n");
                    let wire = [status.as_bytes(), b"430 Missing\r\n.\r\n430 Real\r\n"].concat();
                    assert_eq!(
                        ResponseFrame::parse_bytes(&request, &wire).is_ok(),
                        code == expected,
                        "{verb} {code}"
                    );
                    if code == expected {
                        continue;
                    }
                    for split in 0..=wire.len() {
                        let mut order = BackendResponseOrder::default();
                        order.push_request(request.kind());
                        order.push_request(RequestKind::Body);
                        let mut emitted = Vec::new();
                        for part in [&wire[..split], &wire[split..]] {
                            for write in order.client_writes_for_backend_read(part) {
                                let OrderedClientWrite::Backend { bytes, .. } = write else {
                                    panic!("no local replies queued");
                                };
                                emitted.extend_from_slice(bytes);
                            }
                        }
                        assert_eq!(emitted, status.as_bytes());
                        assert!(order.must_close(), "{verb} {code} split={split}");
                        assert_eq!(order.take_reply_tally().article_missing, 0);
                    }
                }
            }
        }

        #[test]
        fn exhaustive_status_octets_agree_between_classification_and_ordered_delivery() {
            let request = crate::protocol::RequestContext::parse(b"BODY <a@example>\r\n").unwrap();
            let check = |input: &[u8], valid: bool| {
                assert_eq!(
                    ResponseFrame::parse_bytes(&request, input).is_ok(),
                    valid,
                    "{input:?}"
                );
                for split in 0..=input.len() {
                    let mut tracker = BackendResponseOrder::default();
                    tracker.push_request(request.kind());
                    for fragment in [&input[..split], &input[split..]] {
                        for _ in tracker.client_writes_for_backend_read(fragment) {}
                    }
                    assert_eq!(
                        tracker.has_malformed_reply(),
                        !valid,
                        "{input:?}, split={split}"
                    );
                }
            };
            for code in 0..=999 {
                check(
                    format!("{code:03}\r\n").as_bytes(),
                    (100..600).contains(&code) && (!(200..300).contains(&code) || code == 222),
                );
            }
            for octet in 0..=255u8 {
                for pos in 0..=3 {
                    let mut line = *b"430 x\r\n";
                    line[pos] = octet;
                    let valid = match pos {
                        0 => matches!(octet, b'1' | b'3'..=b'5'),
                        1 | 2 => octet.is_ascii_digit(),
                        _ => octet == b' ',
                    };
                    check(&line, valid);
                }
            }
        }

        #[test]
        fn packed_malformed_status_does_not_hide_the_previous_completion() {
            let mut state = crate::session::SessionLoopState::default();
            state.mark_backend_request_sent(crate::protocol::RequestKind::Body);
            state.push_deferred_reply(b"500 local reply\r\n");
            state.mark_backend_request_sent(crate::protocol::RequestKind::Stat);

            let backend = b"222 body\r\n.\r\nnot-a-status\r\n";
            let actual = state
                .client_writes_for_backend_read(backend)
                .into_iter()
                .flat_map(|bytes| bytes.as_bytes().to_vec())
                .collect::<Vec<_>>();

            assert_eq!(
                actual,
                b"222 body\r\n.\r\n500 local reply\r\nnot-a-status\r\n"
            );
            assert!(!state.has_pending_backend_replies());
            assert!(!state.has_deferred_replies());
        }

        proptest! {
            // Guards RFC 3977 §3.2.1/§3.5 bugs in stateful pipelining:
            // - backend 400 or malformed/overlong status lines let deferred local replies
            //   (like 101 CAPABILITIES or 205 QUIT) flush after 400 or mid-response
            // - trailing bytes after a terminal status were forwarded instead of closing
            #[test]
            fn prop_terminal_status_stops_before_local_and_later_backend_replies(
                kind in 0u8..5,
                extra in 0usize..64,
                is_multiline_req in any::<bool>(),
                tail in prop_oneof![
                    Just(b"111 later\r\n".to_vec()),
                    Just(b"body\r\n.\r\n200 after\r\n".to_vec()),
                    prop::collection::vec(any::<u8>(), 0..32),
                ],
                split_positions in prop::collection::vec(0usize..128, 1..8),
            ) {
                let terminal: Vec<u8> = match kind {
                    0 => {
                        let mut line = b"222 ".to_vec();
                        line.resize(crate::constants::buffer::COMMAND - 1 + extra, b'x');
                        line.extend_from_slice(b"\r\n");
                        line
                    }
                    1 => b"400 bye\r\n".to_vec(),
                    2 => b"222 x\ry\r\n".to_vec(),
                    3 => b"222 x\0y\r\n".to_vec(),
                    _ => b"222 bare-lf\n".to_vec(),
                };
                let wire = [terminal.as_slice(), tail.as_slice()].concat();
                let mut cuts: Vec<usize> = split_positions
                    .into_iter()
                    .map(|p| p % (wire.len() + 1))
                    .collect();
                cuts.sort_unstable();
                cuts.dedup();
                for cuts in [&[][..], cuts.as_slice()] {
                    let mut order = BackendResponseOrder::default();
                    order.push_request(if is_multiline_req {
                        crate::protocol::RequestKind::Body
                    } else {
                        crate::protocol::RequestKind::Date
                    });
                    order.push_deferred_reply(b"205 bye\r\n");
                    order.push_request(crate::protocol::RequestKind::Date);
                    let mut got = Vec::new();
                    for chunk in fragments(&wire, cuts) {
                        for piece in order.client_writes_for_backend_read(chunk) {
                            got.extend_from_slice(piece.as_bytes());
                        }
                    }
                    prop_assert!(order.must_close(), "kind={kind} wire={wire:?}");
                    prop_assert_eq!(&got, &terminal, "kind={} cuts={:?}", kind, cuts);
                    prop_assert!(order.take_ready_deferred_replies().is_empty());
                }
            }
        }

        #[test]
        fn overlong_status_discards_without_growing_or_completing_early() {
            let cap = crate::constants::buffer::COMMAND;
            let mut tracker = BackendResponseOrder::default();
            tracker.push_request(crate::protocol::RequestKind::Date);
            let prefix = vec![b'x'; cap - 1];
            tracker.client_writes_for_backend_read(&prefix);
            assert!(tracker.line.has_pending_input());
            for _ in 0..32 {
                let chunk = vec![b'x'; cap + 1];
                let writes = tracker.client_writes_for_backend_read(&chunk);
                assert!(writes.iter().all(|write| matches!(write, OrderedClientWrite::Backend { bytes, completed: false } if *bytes == chunk)));
                assert_eq!(tracker.pending.len(), 1);
                assert!(tracker.line.has_pending_input());
                assert_eq!(tracker.progress, 0);
            }
            assert!(matches!(
                tracker.client_writes_for_backend_read(b"\r\n").as_slice(),
                [OrderedClientWrite::Backend {
                    bytes: b"\r\n",
                    completed: true
                }]
            ));
            assert!(tracker.pending.is_empty());
        }

        proptest! {
            #[test]
            fn overlong_status_completion_is_partition_independent(extra in 0usize..64) {
                const LOCAL: &[u8] = b"500 local\r\n";
                let cap = 512; // RFC 3977 §3.1, including CRLF
                for length in [cap - 1, cap, cap + 1, cap + 4 + extra] {
                    let mut line = b"223 0 <a@example> ".to_vec();
                    line.resize(length - 2, b'x');
                    line.extend_from_slice(b"\r\n");
                    let records = vec![
                        Reply::single(b"STAT <a@example>\r\n", &line),
                        Reply::body(&[b"second".to_vec()]),
                    ];
                    let stream = records.iter().flat_map(|r| r.wire.iter().copied()).collect::<Vec<_>>();
                    let byte_cuts = (0..=stream.len()).collect::<Vec<_>>();
                    for cuts in [&[][..], &[cap + 1][..], byte_cuts.as_slice()] {
                        let mut state = crate::session::SessionLoopState::default();
                        for record in &records {
                            state.mark_backend_request_sent(crate::protocol::RequestContext::parse(record.command).unwrap().kind());
                            state.push_deferred_reply(LOCAL);
                        }
                        let mut delivered = 0;
                        let mut actual = Vec::new();
                        for chunk in fragments(&stream, cuts) {
                            for bytes in state.client_writes_for_backend_read(chunk) {
                                actual.extend_from_slice(bytes.as_bytes());
                            }
                            delivered += chunk.len();
                            if length > cap {
                                prop_assert_eq!(&actual, &stream[..delivered.min(length)]);
                                continue;
                            }
                            prop_assert_eq!(&actual, &expected_client_prefix(&records, &vec![LOCAL.to_vec(); 2], delivered),
                                "status length={}, delivered={}", length, delivered);
                        }
                        prop_assert!(!state.has_pending_backend_replies());
                        prop_assert!(!state.has_deferred_replies());
                    }
                }
            }

            #[test]
            fn alternating_request_receive_and_local_drain_matches_queue(
                records in replies(),
                actions in prop::collection::vec((0u8..5, 0usize..256), 0..80),
            ) {
                #[derive(Debug)]
                enum Pending { Backend { record: usize, delivered: usize }, Local }
                const LOCAL: &[u8] = b"500 local reply\r\n";
                let mut state = BackendResponseOrder::default();
                let mut model = VecDeque::<Pending>::new();
                let mut sent = 0;
                let actions = [(0, 0), (1, 0), (2, 1), (1, 0), (3, 0)]
                    .into_iter().chain(actions).chain([(4, 0), (2, usize::MAX), (3, 0), (3, 0)]);
                for (action, amount) in actions {
                    let mut actual = Vec::new();
                    let mut expected = Vec::new();
                    match action {
                        0 | 4 => {
                            let end = if action == 4 { records.len() } else { (sent + 1).min(records.len()) };
                            while sent < end {
                                state.push_request(crate::protocol::RequestContext::parse(records[sent].command).unwrap().kind());
                                model.push_back(Pending::Backend { record: sent, delivered: 0 });
                                sent += 1;
                            }
                        }
                        1 => { state.push_deferred_reply(LOCAL); model.push_back(Pending::Local); }
                        2 | 3 => {
                            while matches!(model.front(), Some(Pending::Local)) {
                                model.pop_front(); expected.extend_from_slice(LOCAL);
                            }
                            if action == 3 {
                                for bytes in state.take_ready_deferred_replies() { actual.extend_from_slice(bytes); }
                            } else {
                                let input = model.iter().filter_map(|entry| match entry {
                                    Pending::Backend { record, delivered } => Some(&records[*record].wire[*delivered..]),
                                    Pending::Local => None,
                                }).flatten().copied().take(amount).collect::<Vec<_>>();
                                for bytes in state.client_writes_for_backend_read(&input) { actual.extend_from_slice(bytes.as_bytes()); }
                                let mut left = input.len();
                                while left > 0 {
                                    let Some(Pending::Backend { record, delivered }) = model.front_mut() else { unreachable!() };
                                    let take = left.min(records[*record].wire.len() - *delivered);
                                    expected.extend_from_slice(&records[*record].wire[*delivered..*delivered + take]);
                                    *delivered += take; left -= take;
                                    if *delivered == records[*record].wire.len() {
                                        model.pop_front();
                                        while matches!(model.front(), Some(Pending::Local)) {
                                            model.pop_front(); expected.extend_from_slice(LOCAL);
                                        }
                                    }
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                    prop_assert_eq!(actual, expected, "action={}, amount={}", action, amount);
                    prop_assert_eq!(state.has_pending_backend_replies(), model.iter().any(|e| matches!(e, Pending::Backend { .. })));
                    prop_assert_eq!(state.has_deferred_replies(), model.iter().any(|e| matches!(e, Pending::Local)));
                    prop_assert_eq!(state.should_drain_backend_replies(), matches!(model.front(), Some(Pending::Backend { .. })) && model.iter().any(|e| matches!(e, Pending::Local)));
                }
                prop_assert!(model.is_empty());
            }
        }

        proptest! {
            #[test]
            fn adversarial_framer_matches_independent_byte_scan(
                mut data in prop::collection::vec(prop_oneof![
                    4 => prop::sample::select(vec![b'\r', b'\n', b'.', b'x', b'2', 0, 255]),
                    1 => any::<u8>(),
                ], 0..1024),
                inject in any::<bool>(),
                position in 0usize..4096,
                cuts in prop::collection::vec(0usize..4096, 0..48),
            ) {
                if inject {
                    let at = position % (data.len() + 1);
                    data.splice(at..at, b"\r\n.\r\n".iter().copied());
                }
                let expected_end = data.windows(5)
                    .position(|window| window == b"\r\n.\r\n")
                    .map(|start| start + 5);
                let byte_cuts = (0..=data.len()).collect::<Vec<_>>();
                for schedule in [cuts.as_slice(), byte_cuts.as_slice(), &[]] {
                    let mut framer = MultilineFramer::default();
                    let mut delivered = 0;
                    let mut stopped = false;
                    for chunk in fragments(&data, schedule) {
                        let before = delivered;
                        delivered += chunk.len();
                        let expected = match expected_end {
                            Some(end) if end < delivered => Err(FramingError::UnexpectedTrailingResponseBytes),
                            Some(end) if end == delivered => Ok(ChunkProgress::Complete(CompleteChunk {
                                consumed: ChunkConsumed(end - before),
                            })),
                            _ => Ok(ChunkProgress::Incomplete),
                        };
                        let actual = framer.split_chunk(chunk, PackedPendingBytesPolicy::Reject);
                        prop_assert_eq!(&actual, &expected, "delivered={}, chunk={:?}", delivered, chunk);
                        if expected != Ok(ChunkProgress::Incomplete) {
                            stopped = true;
                            break;
                        }
                    }
                    prop_assert_eq!(stopped, expected_end.is_some());
                }
            }

            #[test]
            fn adversarial_framer_requires_the_entire_terminator(
                lines in body_lines(),
                cuts in prop::collection::vec(0usize..4096, 0..48),
            ) {
                let response = Reply::body(&lines).wire;
                for missing in 1..=5 {
                    let split = response.len() - missing;
                    let mut framer = MultilineFramer::default();
                    for chunk in fragments(&response[..split], &cuts) {
                        prop_assert_eq!(framer.split_chunk(chunk, PackedPendingBytesPolicy::Reject),
                            Ok(ChunkProgress::Incomplete));
                    }
                    prop_assert_eq!(framer.split_chunk(&response[split..], PackedPendingBytesPolicy::Reject),
                        Ok(ChunkProgress::Complete(CompleteChunk { consumed: ChunkConsumed(missing) })));
                }
            }

            #[test]
            fn adversarial_framer_suffix_policies_have_distinct_contracts(
                lines in body_lines(),
                suffix in prop::collection::vec(any::<u8>(), 0..128),
            ) {
                let response = Reply::body(&lines).wire;
                for split in [0, response.len() - 1, response.len() - 2, response.len() - 3, response.len() - 4] {
                    let tail = [&response[split..], suffix.as_slice()].concat();
                    for policy in [PackedPendingBytesPolicy::Reject, PackedPendingBytesPolicy::Allow] {
                        let mut framer = MultilineFramer::default();
                        prop_assert_eq!(framer.split_chunk(&response[..split], policy), Ok(ChunkProgress::Incomplete));
                        let expected = match policy {
                            PackedPendingBytesPolicy::Reject if !suffix.is_empty() => Err(FramingError::UnexpectedTrailingResponseBytes),
                            _ => Ok(ChunkProgress::Complete(CompleteChunk { consumed: ChunkConsumed(response.len() - split) })),
                        };
                        prop_assert_eq!(framer.split_chunk(&tail, policy), expected);
                    }
                }
            }

            #[test]
            fn adversarial_pipeline_tracks_mixed_reply_boundaries(
                records in replies(),
                cuts in prop::collection::vec(0usize..8192, 0..64),
            ) {
                let stream = records.iter().flat_map(|record| record.wire.iter().copied()).collect::<Vec<_>>();
                let ends = records.iter().scan(0, |end, record| {
                    *end += record.wire.len();
                    Some(*end)
                }).collect::<Vec<_>>();
                let byte_cuts = (0..=stream.len()).collect::<Vec<_>>();
                for schedule in [cuts.as_slice(), byte_cuts.as_slice(), &[]] {
                    let mut tracker = BackendResponseOrder::default();
                    for record in &records {
                        let request = crate::protocol::RequestContext::parse(record.command).expect("fixture command");
                        tracker.push_request(request.kind());
                    }
                    let mut delivered = 0;
                    let mut completed = 0;
                    let mut forwarded = Vec::new();
                    for chunk in fragments(&stream, schedule) {
                        let before = delivered;
                        let mut consumed = 0;
                        for output in tracker.client_writes_for_backend_read(chunk) {
                            let OrderedClientWrite::Backend { bytes, completed: complete } = output else { panic!("unexpected local reply") };
                            prop_assert_eq!(bytes, &chunk[consumed..consumed + bytes.len()]);
                            consumed += bytes.len();
                            forwarded.extend_from_slice(bytes);
                            if complete {
                                prop_assert!(completed < ends.len(), "extra completion");
                                prop_assert_eq!(before + consumed, ends[completed], "reply {}", completed);
                                completed += 1;
                            }
                        }
                        prop_assert_eq!(consumed, chunk.len());
                        delivered += chunk.len();
                        let expected_completed = ends.iter().take_while(|end| **end <= delivered).count();
                        prop_assert_eq!(completed, expected_completed);
                        prop_assert_eq!(tracker.pending.len(), records.len() - expected_completed);
                        prop_assert_eq!(&forwarded, &stream[..delivered]);
                    }
                    prop_assert_eq!(completed, records.len());
                }
            }

            #[test]
            fn adversarial_pipeline_defers_local_replies_until_true_completion(
                records in replies(),
                cuts in prop::collection::vec(0usize..8192, 0..64),
                missing in 1usize..=4,
            ) {
                const LOCAL: &[u8] = b"500 deferred local reply\r\n";
                let stream = records.iter().flat_map(|record| record.wire.iter().copied()).collect::<Vec<_>>();
                let locals = vec![LOCAL.to_vec(); records.len()];
                let byte_cuts = (0..=stream.len()).collect::<Vec<_>>();
                for limit in [stream.len(), stream.len() - missing] {
                    for schedule in [cuts.as_slice(), byte_cuts.as_slice(), &[]] {
                        let mut state = crate::session::SessionLoopState::default();
                        for record in &records {
                            let request = crate::protocol::RequestContext::parse(record.command).expect("fixture command");
                            state.mark_backend_request_sent(request.kind());
                            state.push_deferred_reply(LOCAL);
                        }
                        let mut delivered = 0;
                        let mut actual = Vec::new();
                        for chunk in fragments(&stream[..limit], schedule) {
                            for write in state.client_writes_for_backend_read(chunk) {
                                actual.extend_from_slice(write.as_bytes());
                            }
                            delivered += chunk.len();
                            let expected = expected_client_prefix(&records, &locals, delivered);
                            prop_assert_eq!(&actual, &expected, "backend bytes delivered={}", delivered);
                            prop_assert_eq!(state.has_pending_backend_replies(), delivered < stream.len());
                            prop_assert_eq!(state.has_deferred_replies(), delivered < stream.len());
                        }
                        for write in state.client_writes_for_backend_read(&stream[limit..]) {
                            actual.extend_from_slice(write.as_bytes());
                        }
                        prop_assert_eq!(actual, expected_client_prefix(&records, &locals, stream.len()));
                        prop_assert!(!state.has_pending_backend_replies());
                        prop_assert!(!state.has_deferred_replies());
                        prop_assert!(state.take_ready_deferred_replies().is_empty());
                    }
                }
            }
        }
    }

    mod operation_properties {
        use super::*;
        use proptest::prelude::*;
        use tokio::io::{AsyncRead, ReadBuf};

        struct ScriptedBackend {
            chunks: VecDeque<Vec<u8>>,
            offset: usize,
            pending: bool,
            error: Option<io::ErrorKind>,
        }

        impl ScriptedBackend {
            fn new(bytes: &[u8], sizes: &[usize]) -> Self {
                let mut chunks = VecDeque::new();
                let mut at = 0;
                for size in sizes.iter().copied().cycle() {
                    if at == bytes.len() {
                        break;
                    }
                    let end = (at + size.max(1)).min(bytes.len());
                    chunks.push_back(bytes[at..end].to_vec());
                    at = end;
                }
                assert_eq!(at, bytes.len());
                Self {
                    chunks,
                    offset: 0,
                    pending: true,
                    error: None,
                }
            }
        }

        impl AsyncRead for ScriptedBackend {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                if buf.remaining() == 0 {
                    return Poll::Ready(Ok(()));
                }
                if self.pending {
                    self.pending = false;
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                self.pending = true;
                if let Some(chunk) = self.chunks.front() {
                    let count = buf.remaining().min(chunk.len() - self.offset);
                    buf.put_slice(&chunk[self.offset..self.offset + count]);
                    self.offset += count;
                    if self.offset == self.chunks.front().unwrap().len() {
                        self.chunks.pop_front();
                        self.offset = 0;
                    }
                    Poll::Ready(Ok(()))
                } else if let Some(kind) = self.error.take() {
                    Poll::Ready(Err(io::Error::new(kind, "scripted backend error")))
                } else {
                    Poll::Ready(Ok(()))
                }
            }
        }

        impl AsyncWrite for ScriptedBackend {
            fn poll_write(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<io::Result<usize>> {
                Poll::Ready(Ok(bytes.len()))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        #[derive(Clone, Copy)]
        enum WriteFailure {
            BrokenPipe,
            Zero,
        }

        struct QuotaWriter {
            bytes: Vec<u8>,
            quotas: Vec<usize>,
            calls: usize,
            pending: bool,
            fail: Option<(usize, WriteFailure)>,
            failed: bool,
            writes_after_failure: usize,
            addresses: Vec<(usize, usize)>,
        }

        impl QuotaWriter {
            fn new(quotas: Vec<usize>, fail: Option<(usize, WriteFailure)>) -> Self {
                Self {
                    bytes: Vec::new(),
                    quotas,
                    calls: 0,
                    pending: true,
                    fail,
                    failed: false,
                    writes_after_failure: 0,
                    addresses: Vec::new(),
                }
            }
        }

        impl AsyncWrite for QuotaWriter {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.failed {
                    self.writes_after_failure += 1;
                    return Poll::Ready(Err(io::Error::other("write after failure")));
                }
                if let Some((at, failure)) = self.fail
                    && self.bytes.len() == at
                {
                    self.failed = true;
                    return Poll::Ready(match failure {
                        WriteFailure::BrokenPipe => Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "scripted client failure",
                        )),
                        WriteFailure::Zero => Ok(0),
                    });
                }
                if self.pending {
                    self.pending = false;
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                self.pending = true;
                let quota = self.quotas[self.calls % self.quotas.len()].max(1);
                self.calls += 1;
                let before_failure = self
                    .fail
                    .map_or(usize::MAX, |(at, _)| at - self.bytes.len());
                let count = bytes.len().min(quota).min(before_failure);
                self.addresses.push((bytes.as_ptr() as usize, count));
                self.bytes.extend_from_slice(&bytes[..count]);
                Poll::Ready(Ok(count))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        }

        fn pool(size: usize) -> crate::pool::BufferPool {
            crate::pool::BufferPool::new(BufferSize::try_new(size).unwrap(), 8)
        }

        use super::transcript::{Reply, body, body_lines, replies};

        async fn read_following_response(
            conn: &mut crate::stream::ConnectionStream,
            pool: &crate::pool::BufferPool,
            case: usize,
        ) -> Vec<u8> {
            let command = framing_pipeline_fixture(case, 0).0;
            let request = crate::protocol::RequestContext::parse(&command).unwrap();
            let buffer = take_queued_input_or_acquire_empty(conn, pool);
            let mut response = ClassifiedResponse::read_for_test(conn, &request, buffer)
                .await
                .unwrap();
            let mut writer = RecordingWriter::default();
            response
                .stream_for_test(conn, pool, crate::types::BackendId::from_index(0))
                .unwrap()
                .write(&mut writer)
                .await
                .unwrap();
            writer.bytes
        }

        async fn assert_backend_eof(conn: &mut crate::stream::ConnectionStream) {
            assert_eq!(conn.read(&mut [0; 1]).await.unwrap(), 0);
        }

        #[derive(Clone, Copy, Debug)]
        enum Consumer {
            Write,
            Capture,
            CaptureAndWrite,
            Observe,
            Disconnect,
        }

        const CONSUMERS: [Consumer; 5] = [
            Consumer::Write,
            Consumer::Capture,
            Consumer::CaptureAndWrite,
            Consumer::Observe,
            Consumer::Disconnect,
        ];

        async fn consume(
            operation: Consumer,
            record: &Reply,
            conn: &mut crate::stream::ConnectionStream,
            pool: &crate::pool::BufferPool,
            input: crate::pool::PooledBuffer,
        ) -> anyhow::Result<()> {
            let request = crate::protocol::RequestContext::parse(record.command).unwrap();
            let mut classified = ClassifiedResponse::read_for_test(conn, &request, input).await?;
            let mut stream =
                classified.stream_for_test(conn, pool, crate::types::BackendId::from_index(0))?;
            let expected = &record.wire;
            let mut captured = crate::pool::ChunkedResponse::default();
            let mut writer = RecordingWriter::default();
            match operation {
                Consumer::Write => {
                    let stats = stream.write(&mut writer).await?;
                    assert_eq!(stats.bytes_written_u64(), expected.len() as u64);
                    assert_eq!(&writer.bytes, expected);
                }
                Consumer::Capture => {
                    stream.capture(&mut captured).await?;
                    assert_eq!(&captured.to_vec(), expected);
                }
                Consumer::CaptureAndWrite => {
                    let (n, retained) = stream
                        .capture_and_write(&mut writer, &mut captured, expected.len())
                        .await?;
                    assert_eq!(n, expected.len() as u64);
                    assert_eq!(&writer.bytes, expected);
                    let retained = retained.expect("fits exactly");
                    assert_eq!(retained.content_end().get(), record.content_end);
                    assert_eq!(&retained.bytes().to_vec(), expected);
                }
                Consumer::Observe => assert_eq!(stream.observe().await?, expected.len() as u64),
                Consumer::Disconnect => {
                    let mut writer = QuotaWriter::new(vec![1], Some((1, WriteFailure::BrokenPipe)));
                    match stream.write(&mut writer).await {
                        Err(ResponseTransferError::ClientDisconnect(_)) => {}
                        other => anyhow::bail!("failed to drain after disconnect: {other:?}"),
                    }
                    assert_eq!(writer.bytes, expected[..1]);
                    assert_eq!(writer.writes_after_failure, 0);
                }
            }
            Ok(())
        }

        async fn consume_remaining(
            records: &[Reply],
            conn: &mut crate::stream::ConnectionStream,
            pool: &crate::pool::BufferPool,
            operation: Consumer,
        ) {
            for reply in records {
                let input = take_queued_input_or_acquire_empty(conn, pool);
                consume(operation, reply, conn, pool, input).await.unwrap();
            }
            assert_backend_eof(conn).await;
            assert_eq!(pool.buffers_in_use(), 0);
            assert_eq!(pool.capture_buffers_in_use(), 0);
        }

        #[tokio::test(start_paused = true)]
        async fn pipeline_backpressure_preserves_only_fully_read_replies() {
            use crate::session::response_transfer::TransferProgress;
            use crate::stream::write_idle::{PipelineWriter, is_pipeline_stall};

            let reply = Reply::body(&[b"first".to_vec(), b".last".to_vec()]);
            let next = Reply::single(b"STAT <b@example>\r\n", b"223 0 <b@example>\r\n");
            let prefix = reply.wire.len() - 8;
            let tail = [&reply.wire[prefix..], &next.wire].concat();
            let request = crate::protocol::RequestContext::parse(reply.command).unwrap();
            let pool = pool(512);
            // Fail while streaming an incomplete prefix (under any retention limit),
            // or while writing a complete response with a queued suffix.
            for (initial_len, limit, received) in [
                (prefix, 0, prefix),
                (prefix, prefix, prefix),
                (prefix, reply.wire.len(), prefix),
                (reply.wire.len(), 0, reply.wire.len()),
                (reply.wire.len(), reply.wire.len(), reply.wire.len()),
            ] {
                let mut input = pool.acquire();
                let (initial_bytes, remaining_tail) = if initial_len == prefix {
                    (&reply.wire[..prefix], tail.as_slice())
                } else {
                    (&reply.wire[..], next.wire.as_slice())
                };
                input.copy_from_slice(initial_bytes);
                let backend =
                    ScriptedBackend::new(remaining_tail, &[2, remaining_tail.len().max(1)]);
                let mut conn = crate::stream::ConnectionStream::for_test(backend);
                if initial_len == reply.wire.len() {
                    // Pack the next reply into the same read buffer so the complete
                    // response has a queued suffix waiting to be preserved.
                    input.copy_from_slice(&[reply.wire.as_slice(), next.wire.as_slice()].concat());
                }
                let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, input)
                    .await
                    .unwrap();
                let mut stream = classified
                    .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
                    .unwrap();
                let (mut client, mut reader) = tokio::io::duplex(1);
                let mut progress = TransferProgress::default();
                let mut capture = crate::pool::ChunkedResponse::default();
                let started = tokio::time::Instant::now();
                let error = stream
                    .capture_and_write_with_progress(
                        &mut PipelineWriter::new(&mut client),
                        &mut capture,
                        limit,
                        &mut progress,
                    )
                    .await
                    .expect_err("one byte of client capacity");
                assert_eq!(
                    started.elapsed(),
                    crate::constants::timeout::PIPELINE_WRITE_IDLE
                );
                assert_eq!(reader.read_u8().await.unwrap(), reply.wire[0]);
                assert_eq!(progress.client_bytes_written.as_u64(), 1);
                assert_eq!(progress.backend_bytes_read.as_u64(), received as u64);
                assert!(capture.is_empty());
                if received == reply.wire.len() {
                    assert!(
                        matches!(error, ResponseTransferError::ClientWrite(ref e) if is_pipeline_stall(e))
                    );
                    assert_eq!(conn.pending_bytes_len(), next.wire.len());
                    let input = take_queued_input_or_acquire_empty(&mut conn, &pool);
                    consume(Consumer::Write, &next, &mut conn, &pool, input)
                        .await
                        .unwrap();
                } else {
                    assert!(
                        matches!(error, ResponseTransferError::ClientWriteUnpreserved(ref e) if is_pipeline_stall(e))
                    );
                    // A stalled shared pipeline must retire immediately, without
                    // spending additional backend read time on a drain.
                    let expected = &tail[received - prefix..];
                    let mut unread = vec![0; expected.len()];
                    conn.read_exact(&mut unread).await.unwrap();
                    assert_eq!(unread, expected);
                    assert_backend_eof(&mut conn).await;
                }
            }
        }

        #[tokio::test(start_paused = true)]
        async fn capabilities_probe_counts_fragmented_errors_and_expires_once() {
            let pool = pool(1024);
            let valid = b"101 list\r\nVERSION 2\r\nREADER\r\nLIST ACTIVE NEWSGROUPS HEADERS OVERVIEW.FMT\r\nOVER\r\nHDR\r\n.\r\n";
            for split in 1..=valid.len() {
                let mut reader = ScriptedBackend::new(valid, &[split, 1]);
                let mut count = 0;
                let result =
                    read_backend_capabilities_reply_counting(&mut reader, &pool, &mut count)
                        .await
                        .unwrap();
                assert_eq!(
                    result,
                    BackendCapabilitiesProbeOutcome::Definitive {
                        over: true,
                        hdr: true
                    }
                );
                assert_eq!(count, valid.len() as u64);
            }
            for (wire, first, reason) in [
                (b"101 bad\n".as_slice(), 1, "invalid CAPABILITIES status"),
                (b"XYZ bad\r\n", 1, "invalid status code"),
                (b"101 list\r\nVERSION 2\r\n.\r", 1, "closed connection"),
                (b"101 list\r\nVERSION 2\r\n.\r\nextra", 10, "trailing bytes"),
                (
                    b"101 list\r\nVERSION 2\r\nbad\0label\r\n.\r\n",
                    10,
                    "malformed 101",
                ),
                (
                    b"101 list\r\nVERSION 2\r\nbad\0label\r\n.\r\n",
                    128,
                    "malformed 101",
                ),
            ] {
                let mut reader = ScriptedBackend::new(wire, &[first, wire.len()]);
                let mut count = 0;
                let err = read_backend_capabilities_reply_counting(&mut reader, &pool, &mut count)
                    .await
                    .unwrap_err();
                assert!(err.to_string().contains(reason), "{err}");
                assert_eq!(count, wire.len() as u64);
            }
            let mut wire = b"101 list\r\nVERSION 2\r\n".to_vec();
            wire.resize(MAX_BACKEND_CAPABILITIES_REPLY_BYTES + 1, b'x');
            let mut count = 0;
            let error =
                read_backend_capabilities_reply_counting(&mut wire.as_slice(), &pool, &mut count)
                    .await
                    .unwrap_err();
            assert!(error.to_string().contains("exceeded"));
            assert_eq!(count, wire.len() as u64);

            let (mut writer, mut reader) = tokio::io::duplex(256);
            let partial = &valid[..valid.len() - 1];
            writer.write_all(partial).await.unwrap();
            let err = read_backend_capabilities_reply(&mut reader, &pool)
                .await
                .unwrap_err();
            assert_eq!(status_line_bytes_read(&err), partial.len() as u64);
            assert_eq!(
                find_status_line_timeout(&err).unwrap().timeout,
                crate::constants::timeout::BACKEND_READ
            );
        }

        #[tokio::test]
        async fn partial_status_failures_retain_the_exact_byte_count() {
            let reply = Reply::single(b"STAT <a@example>\r\n", b"223 0 <a@example>\r\n");
            let request = crate::protocol::RequestContext::parse(reply.command).unwrap();
            let pool = pool(512);
            for split in 0..reply.wire.len() {
                for failure in [None, Some(io::ErrorKind::ConnectionReset)] {
                    let mut reader = ScriptedBackend::new(&reply.wire[..split], &[1, 3]);
                    reader.error = failure;
                    let err =
                        ClassifiedResponse::read_for_test(&mut reader, &request, pool.acquire())
                            .await
                            .err()
                            .expect("truncated status")
                            .context("backend");
                    assert_eq!(status_line_bytes_read(&err), split as u64);
                    assert_eq!(
                        err.downcast_ref::<crate::session::response_transfer::StatusLineReadError>(
                        )
                        .unwrap()
                        .source
                        .downcast_ref::<io::Error>()
                        .map(io::Error::kind),
                        failure
                    );
                    assert!(find_status_line_timeout(&err).is_none());
                }
            }
            let mut truncated_long = b"223 0 <a@example> ".to_vec();
            truncated_long.resize(511, b'x');
            let err = ClassifiedResponse::read_for_test(
                &mut truncated_long.as_slice(),
                &request,
                self::pool(256).acquire(),
            )
            .await
            .err()
            .expect("truncated 511-byte status line must report EOF");
            assert_eq!(status_line_bytes_read(&err), 511);
            assert!(err.root_cause().to_string().contains("EOF"));
        }

        #[tokio::test]
        async fn retained_prefix_eof_and_large_tail_preserve_delivery_progress() {
            use crate::session::response_transfer::TransferProgress;
            let reply = large_body();
            let request = crate::protocol::RequestContext::parse(reply.command).unwrap();
            let pool = pool(32768);
            for len in [16384, 16385] {
                let mut input = pool.acquire();
                let end = input.capacity();
                let mut bytes = vec![b'x'; end - len];
                bytes.extend_from_slice(&reply.wire[..len]);
                input.copy_from_slice(&bytes);
                input.expose_initialized_range_without_copying(end - len..end);
                let mut conn =
                    crate::stream::ConnectionStream::for_test(ScriptedBackend::new(&[], &[]));
                let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, input)
                    .await
                    .unwrap();
                let mut stream = classified
                    .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
                    .unwrap();
                let mut writer = RecordingWriter::default();
                let mut progress = TransferProgress::default();
                let err = stream
                    .write_with_progress(&mut writer, &mut progress)
                    .await
                    .unwrap_err();
                assert_eq!(progress.backend_bytes_read.as_u64(), len as u64);
                let eof = match err {
                    ResponseTransferError::DeliveredPrefix(source) => {
                        assert_eq!(len, 16385);
                        assert_eq!(writer.bytes, reply.wire[..len]);
                        *source
                    }
                    other => {
                        assert_eq!(len, 16384);
                        assert!(writer.bytes.is_empty());
                        other
                    }
                };
                assert_eq!(
                    progress.client_bytes_written.as_u64(),
                    writer.bytes.len() as u64
                );
                assert!(
                    matches!(eof, ResponseTransferError::BackendEof { bytes_received, .. } if bytes_received == len as u64)
                );
            }
        }

        #[test]
        fn progress_at_the_deadline_depends_on_completion_and_bytes_received() {
            use crate::constants::timeout::{
                BACKEND_BODY_MIN_PROGRESS_BYTES, BACKEND_BODY_PROGRESS_WINDOW,
            };
            let id = crate::types::BackendId::from_index(0);
            for completed in [false, true] {
                for read_bytes in [
                    0usize,
                    usize::try_from(BACKEND_BODY_MIN_PROGRESS_BYTES).unwrap(),
                ] {
                    let mut progress = BodyReadProgress {
                        active_read_wait_in_window: BACKEND_BODY_PROGRESS_WINDOW,
                        bytes_in_window: 0,
                    };
                    let result = progress.record_chunk_progress(
                        read_bytes,
                        completed,
                        id,
                        read_bytes as u64,
                    );
                    assert_eq!(
                        result.is_ok(),
                        completed || (read_bytes as u64) >= BACKEND_BODY_MIN_PROGRESS_BYTES
                    );
                    if (read_bytes as u64) >= BACKEND_BODY_MIN_PROGRESS_BYTES {
                        assert_eq!(progress.bytes_in_window, 0);
                        assert_eq!(
                            progress.active_read_wait_in_window,
                            std::time::Duration::ZERO
                        );
                    }
                }
            }
        }

        #[test]
        fn malformed_status_and_invalid_metadata_do_not_establish_a_frame() {
            let request = crate::protocol::RequestContext::parse(b"BODY <a@example>\r\n").unwrap();
            for line in [
                b"\r\n".as_slice(),
                b"000 invalid\r\n",
                b"600 invalid\r\n",
                b"99X invalid\r\n",
            ] {
                assert!(matches!(
                    ResponseFrame::parse_bytes(&request, line),
                    Err(ResponseReadError::Invalid)
                ));
            }
            assert_eq!(
                borrowed_nonzero_article_number_span(b"222 missing <a@example>\r\n"),
                None
            );
            let mut overlong = b"222 0 <a@example> ".to_vec();
            overlong.resize(511, b'x');
            overlong.extend_from_slice(b"\r\n");
            assert!(!crate::protocol::single_line::valid_status_line(&overlong));
            let mut conn =
                crate::stream::ConnectionStream::for_test(ScriptedBackend::new(&[], &[]));
            let mut input = pool(512).acquire();
            input.copy_from_slice(b"222 0 <a@example>\r\n");
            let invalid = crate::protocol::StatusLineEnd::new(input.initialized() + 1);
            assert!(matches!(
                ResponseCursor::begin_after_status_line(
                    &mut conn,
                    &mut input,
                    invalid,
                    PackedPendingBytesPolicy::Allow
                ),
                Err(FramingError::InvalidFrameMetadata)
            ));
        }

        // Keep the real TCP transport required by pool retirement. Staging
        // the read separately makes the packet layout deterministic.
        async fn guarded(
            provider: &crate::pool::DeadpoolConnectionProvider,
            input: &[u8],
        ) -> crate::pool::ConnectionGuard {
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            *conn.stream_mut() = loopback_connection_stream().await;
            conn.stream_mut().queue_pending_bytes(input).unwrap();
            conn
        }

        #[cfg(target_os = "linux")]
        #[tokio::test]
        async fn splice_fallback_preserves_pending_input_in_order() {
            use tokio::io::AsyncReadExt;
            let (port, server) = spawn_packed_test_backend().await;
            let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let pool = pool(512);
            let body = Reply::body(&[b"first".to_vec()]);
            let request = crate::protocol::RequestContext::parse(body.command).unwrap();
            for (pooled, copied) in [
                (&[][..], body.wire.as_slice()),
                (&body.wire[..8], &body.wire[8..]),
                (b"222", &[]),
                (b"bad status\r\n", &[]),
                (b"430 Missing\r\n", &[]),
                (b"223 0 <a@example>\r\n", &[]),
                (body.wire.as_slice(), &[]),
            ] {
                let mut conn = guarded(&provider, copied).await;
                if !pooled.is_empty() {
                    seed_packed_input(&mut conn, &pool, pooled);
                }
                assert!(matches!(
                    take_incomplete_pending_prefix_for_splice(&mut conn, &request),
                    PendingSplicePrefix::Fallback
                ));
                let expected = [pooled, copied].concat();
                let mut actual = vec![0; expected.len()];
                conn.stream_mut().read_exact(&mut actual).await.unwrap();
                assert_eq!(actual, expected);
                conn.fail_client();
            }
            server.abort();
        }

        #[tokio::test]
        async fn isolated_exchange_finishes_only_for_one_complete_reply() {
            use crate::session::response_transfer::{
                ResponseConnectionReuse, connection_reuse_after_response,
            };
            let (port, server) = spawn_packed_test_backend().await;
            let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let pool = pool(512);
            let id = crate::types::BackendId::from_index(0);
            let reply = Reply::body(&[b".first".to_vec(), b"last".to_vec()]);
            let single = Reply::single(b"STAT <a@example>\r\n", b"223 0 <a@example>\r\n");
            let packed = [reply.wire.as_slice(), &single.wire].concat();
            let packed_single = [single.wire.as_slice(), &reply.wire].concat();
            for (record, bytes, valid) in [
                (&reply, reply.wire.as_slice(), true),
                (&single, single.wire.as_slice(), true),
                (&reply, &reply.wire[..reply.wire.len() - 1], false),
                (&reply, &packed, false),
                (&single, &packed_single, false),
                (&reply, b"bad status\r\n", false),
            ] {
                for op in [
                    Consumer::Observe,
                    Consumer::Capture,
                    Consumer::CaptureAndWrite,
                ] {
                    let request = crate::protocol::RequestContext::parse(record.command).unwrap();
                    let conn = guarded(&provider, bytes).await;
                    let exchange =
                        read_exchange_for_already_sent_request(conn, &request, &pool, id)
                            .await
                            .unwrap();
                    exchange.log_warnings("test");
                    let (conn, result) = exchange
                        .receive(async |receiving| match op {
                            Consumer::Observe => receiving.observe_isolated().await,
                            Consumer::Capture => {
                                let mut capture = crate::pool::ChunkedResponse::default();
                                receiving
                                    .capture_isolated_chunked_optional(&mut capture)
                                    .await
                                    .map(|(n, retained)| {
                                        let retained = retained.unwrap();
                                        assert_eq!(retained.bytes().to_vec(), record.wire);
                                        assert_eq!(
                                            retained.content_end().get(),
                                            record.content_end
                                        );
                                        n
                                    })
                            }
                            Consumer::CaptureAndWrite => {
                                let mut capture = crate::pool::ChunkedResponse::default();
                                let mut progress =
                                    crate::session::response_transfer::TransferProgress::default();
                                let mut writer = RecordingWriter::default();
                                let result = receiving
                                    .capture_and_write_with_progress(
                                        &mut writer,
                                        &mut capture,
                                        &mut progress,
                                    )
                                    .await;
                                if result.is_ok() {
                                    assert_eq!(writer.bytes, record.wire);
                                    assert_eq!(
                                        progress.backend_bytes_read.as_u64(),
                                        record.wire.len() as u64
                                    );
                                } else if bytes == b"bad status\r\n" {
                                    assert!(writer.bytes.is_empty());
                                } else {
                                    assert_eq!(writer.bytes, bytes);
                                    assert!(capture.is_empty());
                                }
                                result.map(|(n, _)| n).map_err(anyhow::Error::new)
                            }
                            _ => unreachable!(),
                        })
                        .await;
                    let pipelined =
                        matches!(op, Consumer::CaptureAndWrite) && bytes.len() > record.wire.len();
                    let supported =
                        !matches!(op, Consumer::Capture) || record.content_end != record.wire.len();
                    if (valid && supported) || pipelined {
                        let n = result.unwrap();
                        assert_eq!(n, record.wire.len() as u64);
                        let reuse = connection_reuse_after_response(&conn);
                        if pipelined {
                            assert!(
                                matches!(reuse, ResponseConnectionReuse::QueuedBytes {len} if len == bytes.len()-record.wire.len())
                            );
                        } else {
                            assert!(matches!(reuse, ResponseConnectionReuse::Reusable));
                        }
                    } else {
                        let Err(_) = result else {
                            panic!("{op:?} {bytes:?}")
                        };
                        assert!(matches!(
                            connection_reuse_after_response(&conn),
                            ResponseConnectionReuse::Incomplete
                        ));
                    }
                    conn.fail_client();
                }
            }
            server.abort();
        }

        #[tokio::test]
        async fn packed_windows_obey_request_count_and_retained_buffer_thresholds() {
            let (port, server) = spawn_packed_test_backend().await;
            let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let id = crate::types::BackendId::from_index(0);
            let capacity = 32 * 1024;
            let pool = pool(capacity);
            let (command, wire) = framing_pipeline_fixture(1, capacity + 1);
            let request = crate::protocol::RequestContext::parse(&command).unwrap();
            let (_, second) = framing_pipeline_fixture(1, 5);
            let following = [second.as_slice(), second.as_slice()].concat();
            for count in 1..=3 {
                for retained in [
                    16 * 1024 - 1,
                    16 * 1024,
                    16 * 1024 + 1,
                    capacity - 1,
                    capacity,
                ] {
                    let remaining = [&wire[retained..], &following].concat();
                    let mut conn = guarded(&provider, &remaining).await;
                    let mut buf = pool.acquire();
                    let start = capacity - retained;
                    let mut full = vec![0; start];
                    full.extend_from_slice(&wire[..retained]);
                    buf.copy_from_slice(&full);
                    conn.stream_mut()
                        .queue_pooled_pending_bytes_first(buf, start..capacity)
                        .unwrap();
                    let result = read_packed_window_responses(conn, count, |_| &request, &pool, id)
                        .await
                        .unwrap();
                    let PackedWindowReadOutcome::SingleExchange(exchange) = result else {
                        panic!("the first reply alone exceeds capacity");
                    };
                    let mut delivered = Vec::new();
                    let (conn, _) = exchange.write_for_test(&mut delivered).await;
                    assert_eq!(delivered, wire);
                    let result = read_packed_window_responses(conn, count, |_| &request, &pool, id)
                        .await
                        .unwrap();
                    match result {
                        PackedWindowReadOutcome::SingleExchange(exchange) => {
                            assert_eq!(count, 1);
                            let mut delivered = Vec::new();
                            let (mut conn, _) = exchange.write_for_test(&mut delivered).await;
                            assert_eq!(delivered, second);
                            let mut last = vec![0; second.len()];
                            tokio::io::AsyncReadExt::read_exact(conn.stream_mut(), &mut last)
                                .await
                                .unwrap();
                            assert_eq!(last, second);
                            conn.fail_client();
                        }
                        PackedWindowReadOutcome::PackedBatch(batch) => {
                            assert!(count >= 2);
                            assert_eq!(batch.len(), 2);
                            assert_eq!(batch.write_bytes(), following);
                            assert!(batch.leftover_bytes().is_empty());
                            batch.fail_client();
                        }
                    }
                }
            }
            server.abort();
        }

        #[tokio::test]
        async fn packed_window_stops_before_unclassified_or_single_line_input() {
            let (port, server) = spawn_packed_test_backend().await;
            let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let pool = pool(512);
            let id = crate::types::BackendId::from_index(0);
            let first = Reply::body(&[b".".to_vec()]);
            let second = Reply::block(b"BODY <b@example>\r\n", b"222 0 <b@example>\r\n", &[]);
            let body = crate::protocol::RequestContext::parse(first.command).unwrap();
            let following = crate::protocol::RequestContext::parse(second.command).unwrap();
            let stat = crate::protocol::RequestContext::parse(b"STAT <c@example>\r\n").unwrap();
            for malformed in [b"bad status\r\n".as_slice(), b"222 invalid\n"] {
                let conn = guarded(&provider, malformed).await;
                let PackedWindowReadOutcome::SingleExchange(exchange) =
                    read_packed_window_responses(conn, 2, |_| &body, &pool, id)
                        .await
                        .unwrap()
                else {
                    panic!("malformed front must not be batched")
                };
                assert!(exchange.status_code().is_none());
                exchange.fail_backend();
            }
            let batch = [first.wire.as_slice(), &second.wire].concat();
            for tail in [
                b"22".as_slice(),
                b"bad\r\n",
                b"223 0 <c@example>\r\n",
                b"223 0 <c@example>\r\nextra",
            ] {
                let wire = [batch.as_slice(), tail].concat();
                for split in [0, 1, 4, wire.len()] {
                    let mut conn = guarded(&provider, &wire[split..]).await;
                    if split > 0 {
                        seed_packed_input(&mut conn, &pool, &wire[..split]);
                    }
                    let requests = [&body, &following, &stat];
                    let result = read_packed_window_responses(conn, 3, |i| requests[i], &pool, id)
                        .await
                        .unwrap();
                    let PackedWindowReadOutcome::PackedBatch(packed) = result else {
                        panic!("split {split}")
                    };
                    assert_eq!(packed.len(), 2);
                    assert_eq!(packed.write_bytes(), batch);
                    assert_eq!(packed.leftover_bytes(), tail);
                    packed.fail_client();
                }
            }
            server.abort();
        }

        #[tokio::test]
        async fn packed_read_eof_and_reset_never_complete_a_truncated_reply() {
            let (port, server) = spawn_packed_test_backend().await;
            let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let pool = pool(512);
            let id = crate::types::BackendId::from_index(0);
            let reply = Reply::body(&[b"last".to_vec()]);
            let request = crate::protocol::RequestContext::parse(reply.command).unwrap();
            for split in [0, 2, reply.wire.len() - 1] {
                for failure in [None, Some(io::ErrorKind::ConnectionReset)] {
                    let mut conn = guarded(&provider, &[]).await;
                    if failure.is_some() {
                        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
                            .await
                            .unwrap();
                        let (peer, _) = listener.accept().await.unwrap();
                        socket2::SockRef::from(&peer)
                            .set_linger(Some(std::time::Duration::ZERO))
                            .unwrap();
                        drop(peer);
                        *conn.stream_mut() = crate::stream::ConnectionStream::plain(client);
                    }
                    if split > 0 {
                        seed_packed_input(&mut conn, &pool, &reply.wire[..split]);
                    }
                    let result =
                        read_packed_window_responses(conn, 2, |_| &request, &pool, id).await;
                    let Err(error) = result else {
                        panic!("incomplete packed read at {split}")
                    };
                    if let Some(kind) = failure {
                        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), kind);
                    } else {
                        assert!(error.to_string().contains("closed unexpectedly"));
                    }
                }
            }
            let conn = guarded(&provider, &[]).await;
            assert!(
                read_exchange_for_already_sent_request(conn, &request, &pool, id)
                    .await
                    .is_err()
            );
            server.abort();
        }

        #[tokio::test]
        async fn nonconforming_nul_in_body_does_not_hide_the_next_reply() {
            // A transparent proxy still needs to preserve synchronization
            // when a peer violates RFC 3977 §3.1.1.
            let records = [
                Reply::body(&[b"before\0after".to_vec(), b".\0".to_vec()]),
                Reply::single(b"STAT <b@example>\r\n", b"223 0 <b@example>\r\n"),
            ];
            let wire = [records[0].wire.as_slice(), &records[1].wire].concat();
            for size in [1, wire.len()] {
                let mut conn =
                    crate::stream::ConnectionStream::for_test(ScriptedBackend::new(&wire, &[size]));
                consume_remaining(&records, &mut conn, &pool(512), Consumer::Write).await;
            }
        }

        #[tokio::test]
        async fn exhaustive_plain_and_yenc_octets_survive_every_split_and_reject_early_eof() {
            let following = Reply::single(b"STAT <b@example>\r\n", b"223 0 <b@example>\r\n");
            let pool = pool(512);
            let mut tested = 0;
            for byte in 0..=u8::MAX {
                // The yEnc transformation applies before NNTP dot-stuffing.
                // Escape whitespace too because it is the entire encoded line.
                let shifted = byte.wrapping_add(42);
                let line = match shifted {
                    0 | b'\t' | b'\n' | b'\r' | b' ' | b'=' => vec![b'=', shifted.wrapping_add(64)],
                    _ => vec![shifted],
                };
                let encoded = Reply::body(&[
                    b"=ybegin line=128 size=1 name=x".to_vec(),
                    line,
                    b"=yend size=1".to_vec(),
                ]);
                let article = crate::protocol::Article::parse_with_yenc(
                    &encoded.wire[..encoded.content_end],
                    crate::protocol::YencValidation::Enabled,
                )
                .unwrap();
                assert_eq!(article.decode().unwrap(), [byte]);
                // RFC 3977 section 3.1.1 permits these other 253 octets
                // directly in a data line, including bytes above 0x7f.
                let plain =
                    (!matches!(byte, 0 | b'\n' | b'\r')).then(|| Reply::body(&[vec![byte]]));
                for first in std::iter::once(encoded).chain(plain) {
                    let wire = [first.wire.as_slice(), &following.wire].concat();
                    for split in 0..=first.wire.len() {
                        if split < first.wire.len() {
                            let mut conn = crate::stream::ConnectionStream::for_test(
                                ScriptedBackend::new(&[], &[1]),
                            );
                            let mut input = pool.acquire();
                            input.copy_from_slice(&wire[..split]);
                            assert!(
                                consume(Consumer::Observe, &first, &mut conn, &pool, input)
                                    .await
                                    .is_err(),
                                "byte={byte} EOF={split}"
                            );
                        }
                        for op in CONSUMERS {
                            let mut conn = crate::stream::ConnectionStream::for_test(
                                ScriptedBackend::new(&wire[split..], &[wire.len()]),
                            );
                            let mut input = pool.acquire();
                            input.copy_from_slice(&wire[..split]);
                            consume(op, &first, &mut conn, &pool, input)
                                .await
                                .unwrap_or_else(|e| {
                                    panic!("{op:?} byte={byte} split={split}: {e}")
                                });
                            consume_remaining(
                                std::slice::from_ref(&following),
                                &mut conn,
                                &pool,
                                Consumer::Write,
                            )
                            .await;
                        }
                    }
                    tested += 1;
                }
            }
            assert_eq!(tested, 256 + 253);
        }

        #[tokio::test]
        async fn rfc_minimal_replies_at_every_split() {
            let header = b"Message-ID: <a@example>".to_vec();
            let following = Reply::single(b"STAT <b@example>\r\n", b"223 0 <b@example>\r\n");
            // Logical yEnc ".*" encodes [4, 0]. Dot-stuffing adds one dot
            // in transit and the article decoder removes it exactly once.
            let encoded = Reply::body(&[
                b"=ybegin line=128 size=2 name=x".to_vec(),
                b".*".to_vec(),
                b"=yend size=2".to_vec(),
            ]);
            let article = crate::protocol::Article::parse_with_yenc(
                &encoded.wire[..encoded.content_end],
                crate::protocol::YencValidation::Enabled,
            )
            .unwrap();
            assert_eq!(article.decode().unwrap(), [4, 0]);
            let pool = pool(512);
            for first in [
                Reply::single(b"GROUP example\r\n", b"211 1 1 1 example\r\n"),
                Reply::block(
                    b"LISTGROUP example\r\n",
                    b"211 1 1 1 example\r\n",
                    &[b"1".to_vec()],
                ),
                Reply::single(b"BODY <missing@example>\r\n", b"430 missing\r\n"),
                Reply::block(
                    b"ARTICLE <a@example>\r\n",
                    b"220 0 <a@example>\r\n",
                    &[header.clone(), vec![]],
                ),
                Reply::block(b"HEAD <a@example>\r\n", b"221 0 <a@example>\r\n", &[header]),
                Reply::body(&[]),
                Reply::body(&[vec![], b".".to_vec(), b"..".to_vec(), vec![0xff]]),
                encoded,
            ] {
                let wire = [first.wire.as_slice(), &following.wire].concat();
                for split in 0..=wire.len() {
                    for op in CONSUMERS {
                        let mut conn = crate::stream::ConnectionStream::for_test(
                            ScriptedBackend::new(&wire[split..], &[wire.len()]),
                        );
                        let mut input = pool.acquire();
                        input.copy_from_slice(&wire[..split]);
                        consume(op, &first, &mut conn, &pool, input)
                            .await
                            .unwrap_or_else(|e| panic!("{op:?} {first:?} split={split}: {e}"));
                        consume_remaining(
                            std::slice::from_ref(&following),
                            &mut conn,
                            &pool,
                            Consumer::Write,
                        )
                        .await;
                    }
                }
            }
        }

        fn large_body() -> Reply {
            // More than 128 KiB, with a stuffed octet on every line.
            Reply::block(
                b"BODY <b@example>\r\n",
                b"222 0 <b@example>\r\n",
                &vec![vec![b'.'; 125]; 1025],
            )
        }

        #[tokio::test]
        async fn packed_body_prefix_over_tcp_and_deflate() {
            use crate::stream::ConnectionStream;
            let first = Reply::body(&[b"first".to_vec()]);
            let second = large_body();
            let third = Reply::single(b"STAT <c@example>\r\n", b"223 0 <c@example>\r\n");
            let pool = pool(256 * 1024);
            for transport in [ConnectionStream::plain, ConnectionStream::compressed_plain] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
                    .await
                    .unwrap();
                let mut conn = transport(client);
                let mut backend = transport(listener.accept().await.unwrap().0);
                let send = async {
                    for reply in [&first, &second, &third] {
                        backend.write_all(&reply.wire).await.unwrap();
                    }
                    backend.shutdown().await.unwrap();
                };
                let receive = async {
                    // Force the same partial second reply regardless of TCP segmentation.
                    let packed = first.wire.len() + 131_073;
                    let mut input = pool.acquire();
                    let mut prefix = (&mut conn).take(packed as u64);
                    while input.initialized() < packed {
                        assert_ne!(input.read_more(&mut prefix).await.unwrap(), 0);
                    }
                    consume(Consumer::CaptureAndWrite, &first, &mut conn, &pool, input)
                        .await
                        .unwrap();
                    let next = take_queued_input_or_acquire_empty(&mut conn, &pool);
                    consume(Consumer::Write, &second, &mut conn, &pool, next)
                        .await
                        .unwrap();
                    consume_remaining(
                        std::slice::from_ref(&third),
                        &mut conn,
                        &pool,
                        Consumer::Write,
                    )
                    .await;
                };
                tokio::join!(send, receive);
            }
        }

        #[tokio::test]
        async fn packed_body_survives_the_copied_input_limit() {
            // This is a local storage threshold. RFC 3977 places no such
            // restriction on the amount of a pipelined reply in a read.
            let limit = crate::constants::buffer::MAX_PENDING_BACKEND_BYTES;
            let pool = pool(2 * limit);
            let first = Reply::body(&[b".".to_vec()]);
            let third = Reply::single(b"STAT <c@example>\r\n", b"223 0 <c@example>\r\n");
            for size in [limit - 1, limit, limit + 1] {
                let status = b"222 0 <b@example>\r\n";
                let data = size - status.len() - b".\r\n".len();
                let mut lines = vec![vec![b'x'; 126]; (data - 2) / 128];
                lines.push(vec![b'y'; (data - 2) % 128]);
                let second = Reply::block(b"BODY <b@example>\r\n", status, &lines);
                assert_eq!(second.wire.len(), size);
                let combined = [first.wire.as_slice(), &second.wire].concat();
                for split in [combined.len(), first.wire.len() - 1] {
                    for op in CONSUMERS {
                        for queued in [false, true] {
                            let mut conn = crate::stream::ConnectionStream::for_test(
                                ScriptedBackend::new(&[], &[]),
                            );
                            if queued {
                                conn.queue_pending_bytes(&third.wire).unwrap();
                            }
                            if split < combined.len() {
                                let mut next = pool.acquire();
                                next.copy_from_slice(&combined[split..]);
                                conn.queue_pooled_pending_bytes_first(
                                    next,
                                    0..combined.len() - split,
                                )
                                .unwrap();
                            }
                            let mut input = pool.acquire();
                            input.copy_from_slice(&combined[..split]);
                            consume(op, &first, &mut conn, &pool, input)
                                .await
                                .unwrap_or_else(|error| {
                                    panic!(
                                        "{op:?} size={size} split={split} queued={queued}: {error}"
                                    )
                                });
                            assert_eq!(
                                conn.pending_bytes_len(),
                                size + if queued { third.wire.len() } else { 0 }
                            );
                            let input = take_queued_input_or_acquire_empty(&mut conn, &pool);
                            consume(Consumer::Write, &second, &mut conn, &pool, input)
                                .await
                                .unwrap();
                            let remaining = if queued {
                                std::slice::from_ref(&third)
                            } else {
                                &[]
                            };
                            consume_remaining(remaining, &mut conn, &pool, Consumer::Write).await;
                        }
                    }
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]
            #[test]
            fn large_body_eof_never_completes_a_partial_capture(
                sizes in prop::collection::vec(512usize..65536, 1..8),
                missing in prop_oneof![1usize..=3, 4usize..131072],
            ) {
                runtime().block_on(async {
                    let reply = large_body();
                    let pool = pool(65536);
                    let prefix = &reply.wire[..reply.wire.len() - missing];
                    let request = crate::protocol::RequestContext::parse(reply.command).unwrap();
                    let mut conn = crate::stream::ConnectionStream::for_test(ScriptedBackend::new(prefix, &sizes));
                    let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, pool.acquire()).await.unwrap();
                    let mut stream = classified.stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0)).unwrap();
                    let mut writer = RecordingWriter::default();
                    let mut captured = crate::pool::ChunkedResponse::default();
                    let result = stream.capture_and_write(&mut writer, &mut captured, reply.wire.len()).await;
                    assert!(matches!(
                        result,
                        Err(ResponseTransferError::DeliveredPrefix(ref inner))
                            if matches!(
                                inner.as_ref(),
                                ResponseTransferError::BackendEof { bytes_received, .. }
                                    if *bytes_received == prefix.len() as u64
                            )
                    ));
                    assert_eq!(writer.bytes, prefix);
                    assert!(captured.is_empty());
                    assert!(!conn.has_pending_bytes());
                });
            }

            #[test]
            fn rfc_transcript_survives_all_consumers(
                records in replies(),
                sizes in prop::collection::vec(1usize..1024, 1..12),
            ) {
                runtime().block_on(async {
                    let pool = pool(512);
                    let wire = records.iter().flat_map(|r| r.wire.iter().copied()).collect::<Vec<_>>();
                    for op in CONSUMERS {
                        let mut conn = crate::stream::ConnectionStream::for_test(ScriptedBackend::new(&wire, &sizes));
                        consume_remaining(&records, &mut conn, &pool, op).await;
                    }
                });
            }

            #[test]
            fn retained_append_and_packed_reuse_compose_coordinates(
                seed in 0usize..256,
                extra in 1usize..128,
                records in 2usize..5,
                sizes in prop::collection::vec(1usize..96, 1..10),
                quotas in prop::collection::vec(1usize..40, 1..8),
            ) {
                runtime().block_on(async {
                    for layout in 0..3 {
                        let pool = pool(512);
                        let records = (0..records).map(|index| framing_pipeline_fixture(1, if index == 0 { if layout == 2 { 768 + extra } else { 32 + extra % 32 } } else { 1 + seed % 60 })).collect::<Vec<_>>();
                        let stream = records.iter().flat_map(|(_, wire)| wire.iter().copied()).collect::<Vec<_>>();
                        let status_len = b"222 0 <test@example.com>\r\n".len();
                        let initial_len = if layout == 2 { 512 } else { status_len + 1 + seed % 20 };
                        let mut buffer = pool.acquire();
                        let discarded = match layout { 0 => 1 + seed % 40, _ => buffer.capacity() - initial_len };
                        let physical = [vec![b'!'; discarded], stream[..initial_len].to_vec()].concat();
                        buffer.copy_from_slice(&physical);
                        let allocation = buffer.allocation_ptr() as usize;
                        if discarded > 0 { buffer.expose_initialized_range_without_copying(discarded..physical.len()); }
                        let mut conn = crate::stream::ConnectionStream::for_test(ScriptedBackend::new(&stream[initial_len..], &sizes));
                        for (index, (command, expected)) in records.iter().enumerate() {
                            if index > 0 { buffer = take_queued_input_or_acquire_empty(&mut conn, &pool); }
                            let borrowed_allocation = buffer.allocation_ptr() as usize;
                            let borrowed_capacity = buffer.capacity();
                            let request = crate::protocol::RequestContext::parse(command).unwrap();
                            let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, buffer).await.unwrap();
                            let mut writer = QuotaWriter::new(quotas.clone(), None);
                            let stats = classified.stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0)).unwrap().write(&mut writer).await.unwrap();
                            assert_eq!(&writer.bytes, expected, "layout={layout}, record={index}");
                            assert_eq!(stats.bytes_written_u64() as usize, expected.len());
                            assert!(writer.addresses[0].0 >= borrowed_allocation && writer.addresses[0].0 < borrowed_allocation + borrowed_capacity);
                            if index == 0 {
                                let expected_start = allocation + if layout == 1 { 0 } else { discarded };
                                assert_eq!(writer.addresses[0].0, expected_start, "retained pass-through must borrow its allocation");
                            }
                            buffer = pool.acquire();
                        }
                        assert_backend_eof(&mut conn).await;
                    }
                });
            }

            #[test]
            fn scripted_partial_writes_preserve_next_response_and_drain_ownership(
                body_len in 1usize..256,
                split_seed in any::<usize>(),
                accepted_seed in any::<usize>(),
                sizes in prop::collection::vec(1usize..64, 1..8),
                quotas in prop::collection::vec(1usize..32, 1..8),
            ) {
                runtime().block_on(async {
                    let (command, wire) = framing_pipeline_fixture(1, body_len);
                    let (_, next) = framing_pipeline_fixture(2, 3);
                    let status_len = b"222 0 <test@example.com>\r\n".len();
                    let all_bytes = [wire.clone(), next.clone()].concat();
                    for split in [all_bytes.len(), wire.len(), status_len + split_seed % (wire.len() - status_len)] {
                        for failure in [None, Some(WriteFailure::BrokenPipe), Some(WriteFailure::Zero)] {
                            let pool = pool(512);
                            let packed = all_bytes[split..].to_vec();
                            let mut conn = crate::stream::ConnectionStream::for_test(ScriptedBackend::new(&packed, &sizes));
                            let mut buffer = pool.acquire(); buffer.copy_from_slice(&all_bytes[..split]);
                            let request = crate::protocol::RequestContext::parse(&command).unwrap();
                            let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, buffer).await.unwrap();
                            let accepted = accepted_seed % wire.len();
                            let mut writer = QuotaWriter::new(quotas.clone(), failure.map(|f| (accepted, f)));
                            let result = classified.stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0)).unwrap().write(&mut writer).await;
                            match failure {
                                None => { assert_eq!(result.unwrap().bytes_written_u64() as usize, wire.len()); assert_eq!(writer.bytes, wire); }
                                Some(WriteFailure::BrokenPipe) => {
                                    assert!(matches!(
                                        result,
                                        Err(ResponseTransferError::ClientDisconnect(ref error))
                                            if error.kind() == io::ErrorKind::BrokenPipe
                                    ));
                                    assert_eq!(writer.bytes, wire[..accepted]);
                                    assert!(writer.failed);
                                }
                                Some(WriteFailure::Zero) => {
                                    assert!(matches!(
                                        result,
                                        Err(ResponseTransferError::ClientWrite(ref error))
                                            if error.kind() == io::ErrorKind::WriteZero
                                    ));
                                    assert_eq!(writer.bytes, wire[..accepted]);
                                    assert!(writer.failed);
                                }
                            }
                            assert_eq!(writer.writes_after_failure, 0);
                            let remaining = read_following_response(&mut conn, &pool, 2).await;
                            assert_eq!(remaining, next);
                            assert_backend_eof(&mut conn).await;
                        }
                    }
                    for write_failure in [WriteFailure::BrokenPipe, WriteFailure::Zero] {
                        let expected_kind = match &write_failure {
                            WriteFailure::BrokenPipe => io::ErrorKind::BrokenPipe,
                            WriteFailure::Zero => io::ErrorKind::WriteZero,
                        };
                        for backend_error in [None, Some(io::ErrorKind::ConnectionReset)] {
                            let pool = pool(512);
                            let cut = status_len + 1;
                            let mut backend = ScriptedBackend::new(&wire[cut..wire.len()-1], &sizes);
                            backend.error = backend_error;
                            let mut conn = crate::stream::ConnectionStream::for_test(backend);
                            let mut buffer = pool.acquire(); buffer.copy_from_slice(&wire[..cut]);
                            let request = crate::protocol::RequestContext::parse(&command).unwrap();
                            let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, buffer).await.unwrap();
                            let accepted = accepted_seed % cut;
                            let mut writer = QuotaWriter::new(quotas.clone(), Some((accepted, write_failure)));
                            let result = classified.stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0)).unwrap().write(&mut writer).await;
                            assert_eq!(writer.bytes, wire[..accepted]);
                            assert_eq!(writer.writes_after_failure, 0);
                            assert!(
                                matches!(
                                    result,
                                    Err(ResponseTransferError::ClientWriteUnpreserved(ref error))
                                        if error.kind() == expected_kind
                                ),
                                "backend {backend_error:?} during drain replaced the client write: {result:?}"
                            );
                        }
                    }
                });
            }

            #[test]
            fn capture_limit_transitions_after_retained_chunks(
                body_len in 0usize..512,
                chunk in 8usize..40,
                quotas in prop::collection::vec(1usize..20, 1..6),
                failure_seed in any::<usize>(),
            ) {
                runtime().block_on(async {
                    let (command, wire) = framing_pipeline_fixture(0, body_len);
                    let (_, next) = framing_pipeline_fixture(1, 5);
                    let first_len = b"220 0 <test@example.com>\r\n".len();
                    let mut limits = vec![0, first_len - 1, wire.len()-1, wire.len(), wire.len()+1];
                    limits.extend((first_len..wire.len()).step_by(chunk));
                    for limit in limits {
                        for fail in [false, true] {
                            let pool = pool(512);
                            let mut conn = crate::stream::ConnectionStream::for_test(ScriptedBackend::new(&[wire[first_len..].to_vec(), next.clone()].concat(), &[chunk]));
                            let mut buffer = pool.acquire(); buffer.copy_from_slice(&wire[..first_len]);
                            let request = crate::protocol::RequestContext::parse(&command).unwrap();
                            let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, buffer).await.unwrap();
                            let accepted = failure_seed % first_len;
                            let mut writer = QuotaWriter::new(quotas.clone(), fail.then_some((accepted, WriteFailure::BrokenPipe)));
                            let mut captured = crate::pool::ChunkedResponse::default();
                            let result = classified.stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0)).unwrap().capture_and_write(&mut writer, &mut captured, limit).await;
                            if fail {
                                assert!(matches!(result, Err(ResponseTransferError::ClientDisconnect(_))));
                                assert_eq!(writer.bytes, wire[..accepted]);
                                assert_eq!(writer.writes_after_failure, 0);
                            } else {
                                let (written, retained) = result.unwrap();
                                assert_eq!(written as usize, wire.len()); assert_eq!(writer.bytes, wire);
                                assert_eq!(retained.is_some(), wire.len() <= limit);
                                if let Some(retained) = retained { assert_eq!(retained.bytes().to_vec(), wire); }
                                assert!(captured.is_empty());
                            }
                            let remaining = read_following_response(&mut conn, &pool, 1).await;
                            assert_eq!(remaining, next);
                            assert_backend_eof(&mut conn).await;
                        }
                        let pool = pool(512);
                        let mut conn = crate::stream::ConnectionStream::for_test(ScriptedBackend::new(&wire[first_len..], &[chunk]));
                        let mut buffer = pool.acquire(); buffer.copy_from_slice(&wire[..first_len]);
                        let mut captured = crate::pool::ChunkedResponse::default();
                        let (wire_len, retained) = StreamingResponse::isolated_for_test(&mut conn, &mut buffer, &pool).unwrap().capture_chunked_optional(&mut captured, limit).await.unwrap();
                        assert_eq!(wire_len as usize, wire.len());
                        assert_eq!(retained.is_some(), wire.len() <= limit);
                        if retained.is_some() { assert_eq!(captured.to_vec(), wire); } else { assert!(captured.is_empty()); }
                        assert_backend_eof(&mut conn).await;
                    }
                });
            }

            #[test]
            fn captured_semantic_sections_round_trip_through_cache(
                subject in "[a-zA-Z0-9 ]{0,32}",
                include_subject in any::<bool>(),
                lines in body_lines(),
                sizes in prop::collection::vec(1usize..48, 1..8),
                quotas in prop::collection::vec(1usize..20, 1..8),
            ) {
                runtime().block_on(async {
                    use crate::protocol::RequestKind;
                    let mut headers = b"Message-ID: <test@example.com>\r\n".to_vec();
                    if include_subject { headers.extend_from_slice(format!("Subject: {subject}\r\n").as_bytes()); }
                    let body = body(&lines);
                    for (kind, code, verb) in [(RequestKind::Article, 220, "ARTICLE"), (RequestKind::Head, 221, "HEAD"), (RequestKind::Body, 222, "BODY")] {
                        let status = format!("{code} 0 <test@example.com>\r\n").into_bytes();
                        let payload = match kind {
                            RequestKind::Article => [headers.clone(), b"\r\n".to_vec(), body.clone()].concat(),
                            RequestKind::Head => headers.clone(),
                            RequestKind::Body => body.clone(),
                            _ => unreachable!(),
                        };
                        let wire = [status.clone(), payload, b".\r\n".to_vec()].concat();
                        let (_, next) = framing_pipeline_fixture(1, 7);
                        let pool = pool(512);
                        let mut conn = crate::stream::ConnectionStream::for_test(ScriptedBackend::new(&[wire.clone(), next.clone()].concat(), &sizes));
                        let mut buffer = pool.acquire(); buffer.read_from(&mut conn).await.unwrap();
                        let request = crate::protocol::RequestContext::parse(format!("{verb} <test@example.com>\r\n").as_bytes()).unwrap();
                        let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, buffer).await.unwrap();
                        let mut captured = crate::pool::ChunkedResponse::default();
                        let mut writer = QuotaWriter::new(quotas.clone(), None);
                        let (written, retained) = classified.stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0)).unwrap().capture_and_write(&mut writer, &mut captured, wire.len()).await.unwrap();
                        assert_eq!(written as usize, wire.len()); assert_eq!(writer.bytes, wire);
                        let retained = retained.unwrap();
                        assert_eq!(retained.kind(), kind);
                        assert_eq!(retained.status(), crate::protocol::StatusCode::new(code));
                        let entry = crate::cache::CachedArticle::from_unframed_ingest_for_test(crate::cache::CacheIngestResponse::FramedChunked(retained.into_cache_ingest()), crate::cache::ttl::CacheTier::new(0));
                        let contiguous = crate::cache::CachedArticle::from_unframed_ingest_for_test(
                            wire.clone(), crate::cache::ttl::CacheTier::new(0));
                        for entry in [entry, contiguous] {
                        let variants = match kind { RequestKind::Article => vec![RequestKind::Article, RequestKind::Head, RequestKind::Body], _ => vec![kind] };
                        for variant in variants {
                            let (code, payload) = match variant {
                                RequestKind::Article => (220, [headers.clone(), b"\r\n".to_vec(), body.clone()].concat()),
                                RequestKind::Head => (221, headers.clone()),
                                RequestKind::Body => (222, body.clone()),
                                _ => unreachable!(),
                            };
                            let expected = [format!("{code} 0 <test@example.com>\r\n").into_bytes(), payload, b".\r\n".to_vec()].concat();
                            let response = entry.cached_response_for(variant, "<test@example.com>").expect("captured section should render");
                            let mut actual = Vec::new(); response.write_to(&mut actual).await.unwrap();
                            assert_eq!(actual, expected, "source={kind:?}, target={variant:?}");
                        }
                        }
                        let remaining = read_following_response(&mut conn, &pool, 1).await; assert_eq!(remaining, next);
                        assert_backend_eof(&mut conn).await;
                    }
                });
            }

            #[test]
            fn capture_and_write_bounds_retained_capacity_across_chunk_schedules(
                lines in prop::collection::vec(
                    prop::collection::vec(prop_oneof![Just(b'.'), b'a'..=b'z'], 0..64),
                    0..160,
                ),
                packed_suffix in any::<bool>(),
                over_limit in any::<bool>(),
                schedule_kind in 0u8..4,
                chunk_seed in prop::collection::vec(1usize..128, 1..12),
                quotas in prop::collection::vec(1usize..64, 1..8),
            ) {
                runtime().block_on(async {
                    let pool = crate::pool::BufferPool::new(BufferSize::try_new(4096).unwrap(), 16)
                        .with_capture_pool(4096, 16);
                    let status = b"222 0 <cap@example.com>\r\n";
                    let wire = [status.as_slice(), &body(&lines), b".\r\n"].concat();
                    let next = framing_pipeline_fixture(1, 5).1;
                    let full_stream = if packed_suffix {
                        [wire.clone(), next.clone()].concat()
                    } else {
                        wire.clone()
                    };
                    let sizes: Vec<usize> = match schedule_kind {
                        0 => chunk_seed.iter().map(|s| 1 + (s % 29)).collect(),
                        1 => chunk_seed.iter().map(|s| 16 + (s % 240)).collect(),
                        2 => vec![3200, 4096, 2600],
                        _ => vec![13, 3000, 7, 4096, 29, 2400],
                    };
                    let retention_limit = if over_limit && wire.len() > 32 {
                        wire.len() - 1 - (chunk_seed[0] % (wire.len() / 2))
                    } else {
                        wire.len() + 512
                    };

                    let mut conn = crate::stream::ConnectionStream::for_test(
                        ScriptedBackend::new(&full_stream, &sizes),
                    );
                    let mut io_buffer = pool.acquire();
                    io_buffer.read_from(&mut conn).await.unwrap();
                    let request =
                        crate::protocol::RequestContext::parse(b"BODY <cap@example.com>\r\n")
                            .unwrap();
                    let mut classified =
                        ClassifiedResponse::read_for_test(&mut conn, &request, io_buffer)
                            .await
                            .unwrap();
                    let mut captured = crate::pool::ChunkedResponse::default();
                    let mut writer = QuotaWriter::new(quotas, None);
                    let (written, retained) = classified
                        .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
                        .unwrap()
                        .capture_and_write(&mut writer, &mut captured, retention_limit)
                        .await
                        .unwrap();

                    assert_eq!(written as usize, wire.len());
                    assert_eq!(writer.bytes, wire);
                    assert!(captured.is_empty());
                    if wire.len() <= retention_limit {
                        let retained = retained.expect("within retention limit");
                        assert_eq!(retained.bytes().to_vec(), wire);
                        assert!(
                            retained.bytes().total_capacity() <= 2 * wire.len() + 4096,
                            "schedule_kind={schedule_kind}, wire_len={}, total_cap={}",
                            wire.len(),
                            retained.bytes().total_capacity()
                        );
                    } else {
                        assert!(retained.is_none());
                    }

                    drop(classified);
                    if packed_suffix {
                        let remaining = read_following_response(&mut conn, &pool, 1).await;
                        assert_eq!(remaining, next);
                    }
                    assert_backend_eof(&mut conn).await;
                    drop(conn);
                    assert_eq!(pool.buffers_in_use(), 0);
                    assert_eq!(pool.capture_buffers_in_use(), 0);
                });
            }

            #[test]
            fn capture_and_write_moves_dense_buffers_zero_copy(
                chunk_count in 1usize..4,
                extra_bytes in 0usize..1500,
                packed_suffix in any::<bool>(),
            ) {
                runtime().block_on(async {
                    let regular_size = 4096usize;
                    let pool =
                        crate::pool::BufferPool::new(BufferSize::try_new(regular_size).unwrap(), 16)
                            .with_capture_pool(4096, 16);
                    let per_chunk_target = 2560 + (extra_bytes % 1500);
                    let target_total = chunk_count * per_chunk_target;
                    let mut wire = b"222 0 <dense@example.com>\r\n".to_vec();
                    while wire.len() + b".\r\n".len() < target_total {
                        let line_len = (target_total - wire.len() - b".\r\n".len()).min(120);
                        let fill = line_len.saturating_sub(2);
                        wire.extend(std::iter::repeat_n(b'd', fill));
                        wire.extend_from_slice(b"\r\n");
                    }
                    wire.extend_from_slice(b".\r\n");

                    let mut chunk_sizes = Vec::with_capacity(chunk_count);
                    let base = wire.len() / chunk_count;
                    let rem = wire.len() % chunk_count;
                    for i in 0..chunk_count {
                        let sz = base + usize::from(i == chunk_count - 1) * rem;
                        assert!(sz * 2 >= regular_size);
                        chunk_sizes.push(sz);
                    }

                    let next = framing_pipeline_fixture(1, 5).1;
                    let full_stream = if packed_suffix {
                        [wire.clone(), next.clone()].concat()
                    } else {
                        wire.clone()
                    };
                    let mut conn = crate::stream::ConnectionStream::for_test(
                        ScriptedBackend::new(&full_stream, &chunk_sizes),
                    );
                    let mut io_buffer = pool.acquire();
                    let read = io_buffer.read_from(&mut conn).await.unwrap();
                    assert!(read * 2 >= io_buffer.read_limit());
                    let initial_ptr = io_buffer.as_ptr() as usize;

                    let request =
                        crate::protocol::RequestContext::parse(b"BODY <dense@example.com>\r\n")
                            .unwrap();
                    let mut classified =
                        ClassifiedResponse::read_for_test(&mut conn, &request, io_buffer)
                            .await
                            .unwrap();
                    let mut captured = crate::pool::ChunkedResponse::default();
                    let mut writer = RecordingWriter::default();
                    let (written, retained) = classified
                        .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
                        .unwrap()
                        .capture_and_write(&mut writer, &mut captured, wire.len())
                        .await
                        .unwrap();

                    assert_eq!(written as usize, wire.len());
                    assert_eq!(writer.bytes, wire);
                    let retained = retained.expect("dense response fits retention limit");
                    assert_eq!(retained.bytes().to_vec(), wire);
                    assert_eq!(pool.capture_buffers_in_use(), 0);
                    assert!(pool.buffers_in_use() >= chunk_count);
                    if chunk_count == 1 && !packed_suffix {
                        assert_eq!(retained.bytes().chunk_ptrs(), vec![initial_ptr]);
                    }

                    drop(retained);
                    drop(classified);
                    if packed_suffix {
                        let remaining = read_following_response(&mut conn, &pool, 1).await;
                        assert_eq!(remaining, next);
                    }
                    assert_backend_eof(&mut conn).await;
                    drop(conn);
                    assert_eq!(pool.buffers_in_use(), 0);
                    assert_eq!(pool.capture_buffers_in_use(), 0);
                });
            }

            // Legacy and server-defined extension replies are deliberately
            // separate from the RFC 3977 core transcript.
            #[test]
            fn extension_blocks_preserve_the_following_core_reply(
                sizes in prop::collection::vec(1usize..512, 1..8),
                lines in body_lines(),
            ) {
                runtime().block_on(async {
                    let records = [
                        Reply::single(b"GROUP example\r\n", b"211 1 1 1 example\r\n"),
                        Reply::block(b"XHDR Subject 1-1\r\n", b"221 headers\r\n", &[b"1 test".to_vec()]),
                        Reply::block(b"XOVER 1-1\r\n", b"224 overview\r\n",
                            &[b"1\ttest\ta@example\t1 Jan 2026 00:00:00 +0000\t<a@example>\t\t123\t1".to_vec()]),
                        Reply::block(b"XEXT\r\n", b"282 extension list\r\n", &lines),
                        Reply::single(b"STAT <a@example>\r\n", b"223 0 <a@example>\r\n"),
                    ];
                    let wire = records.iter().flat_map(|r| r.wire.iter().copied()).collect::<Vec<_>>();
                    let mut conn = crate::stream::ConnectionStream::for_test(ScriptedBackend::new(&wire, &sizes));
                    consume_remaining(&records, &mut conn, &pool(512), Consumer::Write).await;
                });
            }

            #[test]
            fn malformed_status_stops_at_the_expected_record(
                mut records in replies(),
                index in any::<usize>(),
                invalid in prop_oneof![
                    Just(b"99Xbadline\r\n".to_vec()),
                    Just(b"222 0 <a@example> bad\0comment\r\n".to_vec()),
                    Just([vec![b'X'; 513], b"\r\n".to_vec()].concat()),
                ],
                split_points in prop::collection::vec(any::<usize>(), 1..32),
            ) {
                // Containment policy for a broken peer, separate from valid transcripts.
                let stop = index % records.len();
                records.insert(stop, Reply::single(b"BODY <a@example>\r\n", &invalid));
                let wire = records.iter().flat_map(|r| r.wire.iter().copied()).collect::<Vec<_>>();
                let every_byte = (0..=wire.len()).collect::<Vec<_>>();
                for cuts in [&[][..], &every_byte, &split_points] {
                    let mut tracker = BackendResponseOrder::default();
                    for record in &records {
                        tracker.push_request(crate::protocol::RequestContext::parse(record.command).unwrap().kind());
                    }
                    let mut completed = 0;
                    let mut current = Vec::new();
                    for chunk in super::transcript::fragments(&wire, cuts) {
                        for piece in tracker.client_writes_for_backend_read(chunk) {
                            match piece {
                                OrderedClientWrite::Local(_) => panic!("unexpected local reply"),
                                OrderedClientWrite::Backend { bytes, completed: true } => {
                                    current.extend_from_slice(bytes);
                                    prop_assert!(completed <= stop);
                                    prop_assert_eq!(&current, &records[completed].wire);
                                    current.clear();
                                    completed += 1;
                                }
                                OrderedClientWrite::Backend { bytes, completed: false } => current.extend_from_slice(bytes),
                            }
                        }
                    }
                    prop_assert!(tracker.has_malformed_reply());
                    prop_assert_eq!(completed, stop + 1);
                    prop_assert!(current.is_empty());
                }
            }

            #[test]
            fn status_line_deadline_trips_once_without_resetting_on_partial_fragments(
                fragment_delays_ms in prop::collection::vec(100u64..8000u64, 1..5),
                complete_before_deadline in any::<bool>(),
            ) {
                struct TrickleStatusBackend {
                    steps: std::collections::VecDeque<(std::time::Duration, Vec<u8>)>,
                    sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
                    stall_forever: bool,
                }

                impl TrickleStatusBackend {
                    fn new(
                        steps: std::collections::VecDeque<(std::time::Duration, Vec<u8>)>,
                        stall_forever: bool,
                    ) -> Self {
                        Self {
                            steps,
                            sleep: None,
                            stall_forever,
                        }
                    }
                }

                impl tokio::io::AsyncRead for TrickleStatusBackend {
                    fn poll_read(
                        mut self: Pin<&mut Self>,
                        cx: &mut Context<'_>,
                        buf: &mut tokio::io::ReadBuf<'_>,
                    ) -> Poll<io::Result<()>> {
                        loop {
                            if let Some(sleep) = self.sleep.as_mut() {
                                match sleep.as_mut().poll(cx) {
                                    Poll::Pending => return Poll::Pending,
                                    Poll::Ready(()) => self.sleep = None,
                                }
                            }
                            let Some((delay, bytes)) = self.steps.front_mut() else {
                                return if self.stall_forever {
                                    Poll::Pending
                                } else {
                                    Poll::Ready(Ok(()))
                                };
                            };
                            if !delay.is_zero() {
                                let d = std::mem::take(delay);
                                self.sleep = Some(Box::pin(tokio::time::sleep(d)));
                                continue;
                            }
                            let take = bytes.len().min(buf.remaining());
                            buf.put_slice(&bytes[..take]);
                            bytes.drain(..take);
                            if bytes.is_empty() {
                                self.steps.pop_front();
                            }
                            return Poll::Ready(Ok(()));
                        }
                    }
                }

                impl AsyncWrite for TrickleStatusBackend {
                    fn poll_write(
                        self: Pin<&mut Self>,
                        _cx: &mut Context<'_>,
                        buf: &[u8],
                    ) -> Poll<io::Result<usize>> {
                        Poll::Ready(Ok(buf.len()))
                    }
                    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                        Poll::Ready(Ok(()))
                    }
                    fn poll_shutdown(
                        self: Pin<&mut Self>,
                        _cx: &mut Context<'_>,
                    ) -> Poll<io::Result<()>> {
                        Poll::Ready(Ok(()))
                    }
                }

                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .start_paused(true)
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let deadline_dur = crate::constants::timeout::BACKEND_READ;
                    let max_total_ms = (deadline_dur.as_millis() as u64).saturating_sub(2_000);
                    let mut remaining_ms = max_total_ms / 2;
                    let full_line = b"223 0 <test@host>\r\n";
                    let partial_prefix = &full_line[..full_line.len() - 2];
                    let mut steps = std::collections::VecDeque::new();
                    let mut offset = 0usize;
                    for delay_ms in fragment_delays_ms {
                        let d = delay_ms.min(remaining_ms);
                        if d == 0 || offset >= partial_prefix.len() {
                            break;
                        }
                        remaining_ms -= d;
                        let end = (offset + 3).min(partial_prefix.len());
                        steps.push_back((
                            std::time::Duration::from_millis(d),
                            partial_prefix[offset..end].to_vec(),
                        ));
                        offset = end;
                    }
                    if complete_before_deadline {
                        steps.push_back((
                            std::time::Duration::from_millis(50),
                            full_line[offset..].to_vec(),
                        ));
                    }

                    let pool = pool(512);
                    let buffer = pool.acquire();
                    let request =
                        crate::protocol::RequestContext::parse(b"STAT <test@host>\r\n").unwrap();
                    let mut conn = crate::stream::ConnectionStream::for_test(
                        TrickleStatusBackend::new(steps, !complete_before_deadline),
                    );
                    let started = tokio::time::Instant::now();
                    let safety_limit = deadline_dur + std::time::Duration::from_secs(10);
                    let result = tokio::time::timeout(
                        safety_limit,
                        ClassifiedResponse::read_for_test(&mut conn, &request, buffer),
                    )
                    .await;
                    let elapsed = started.elapsed();

                    if complete_before_deadline {
                        let inner = result.expect("should finish before safety limit").unwrap();
                        assert_eq!(
                            inner.status_code(),
                            Some(crate::protocol::StatusCode::new(223))
                        );
                        assert!(elapsed < deadline_dur);
                    } else {
                        let inner = result.expect(
                            "stalled status line must trip at BACKEND_READ without hanging",
                        );
                        assert!(inner.is_err(), "stalled partial status line must error");
                        assert!(
                            elapsed >= deadline_dur
                                && elapsed <= deadline_dur + std::time::Duration::from_millis(50),
                            "status-line deadline must fire once at BACKEND_READ ({deadline_dur:?}), not reset on partial fragments (elapsed={elapsed:?})"
                        );
                    }
                });
            }
        }

        #[tokio::test]
        async fn packed_large_retained_prefix_compacts_and_completes_cleanly() {
            let pool = pool(16 * 1024);
            let (_, first_wire) = framing_pipeline_fixture(1, 8000);
            let (second_cmd, second_wire) = framing_pipeline_fixture(2, 12000);
            let (third_cmd, third_wire) = framing_pipeline_fixture(3, 512);
            assert!(first_wire.len() < 16 * 1024);
            let packed_second_prefix_len = 16 * 1024 - first_wire.len();
            assert!(
                packed_second_prefix_len > 4096,
                "packed second response prefix ({packed_second_prefix_len}) should exceed 4 KiB"
            );

            let mut full_stream = Vec::new();
            full_stream.extend_from_slice(&first_wire);
            full_stream.extend_from_slice(&second_wire);
            full_stream.extend_from_slice(&third_wire);

            let mut initial_buf = pool.acquire();
            initial_buf.copy_from_slice(&full_stream[..16 * 1024]);
            let mut conn = crate::stream::ConnectionStream::for_test(ScriptedBackend::new(
                &full_stream[16 * 1024..],
                &[4096, 4096, 4096, 4096],
            ));

            let first_req =
                crate::protocol::RequestContext::parse(b"BODY <first@example.com>\r\n").unwrap();
            let mut first_classified =
                ClassifiedResponse::read_for_test(&mut conn, &first_req, initial_buf)
                    .await
                    .unwrap();
            let mut first_writer = Vec::new();
            first_classified
                .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
                .unwrap()
                .write(&mut first_writer)
                .await
                .unwrap();
            assert_eq!(first_writer, first_wire);

            let second_buf = take_queued_input_or_acquire_empty(&mut conn, &pool);
            assert_eq!(second_buf.initialized(), packed_second_prefix_len);
            let second_req = crate::protocol::RequestContext::parse(&second_cmd).unwrap();
            let mut second_classified =
                ClassifiedResponse::read_for_test(&mut conn, &second_req, second_buf)
                    .await
                    .unwrap();
            assert!(
                second_classified.buffer.retained_append_permit().is_some(),
                "large full-tail retained prefix must still permit compaction to coalesce reads"
            );
            let mut second_writer = Vec::new();
            second_classified
                .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
                .unwrap()
                .write(&mut second_writer)
                .await
                .unwrap();
            assert_eq!(second_writer, second_wire);

            let third_buf = take_queued_input_or_acquire_empty(&mut conn, &pool);
            let third_req = crate::protocol::RequestContext::parse(&third_cmd).unwrap();
            let mut third_classified =
                ClassifiedResponse::read_for_test(&mut conn, &third_req, third_buf)
                    .await
                    .unwrap();
            let mut third_writer = Vec::new();
            third_classified
                .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
                .unwrap()
                .write(&mut third_writer)
                .await
                .unwrap();
            assert_eq!(third_writer, third_wire);
            assert_backend_eof(&mut conn).await;
        }
    }

    struct FailingWriter;

    #[derive(Default)]
    struct RecordingWriter {
        bytes: Vec<u8>,
        scalar_writes: usize,
        vectored_writes: usize,
    }

    #[test]
    fn captured_response_limit_allows_boundary_and_rejects_excess() {
        assert!(ensure_capture_len(MAX_CAPTURED_MULTILINE_RESPONSE_BYTES).is_ok());
        assert_eq!(
            ensure_capture_len(MAX_CAPTURED_MULTILINE_RESPONSE_BYTES + 1),
            Err(FramingError::CapturedResponseTooLarge {
                bytes: MAX_CAPTURED_MULTILINE_RESPONSE_BYTES + 1,
                max: MAX_CAPTURED_MULTILINE_RESPONSE_BYTES,
            })
        );
    }

    impl AsyncWrite for FailingWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "client closed",
            )))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for RecordingWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.scalar_writes += 1;
            self.bytes.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[io::IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            self.vectored_writes += 1;
            let written = bufs.iter().map(|buf| buf.len()).sum();
            for buf in bufs {
                self.bytes.extend_from_slice(buf);
            }
            Poll::Ready(Ok(written))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn make_pool() -> crate::pool::BufferPool {
        crate::pool::BufferPool::new(BufferSize::try_new(65536).unwrap(), 2)
    }

    #[test]
    fn shared_response_contract_cases_match_production_tracker() {
        for case in contract_fixtures::CASES {
            let mut packed = case.response.to_vec();
            packed.extend_from_slice(case.suffix);

            for chunk_bytes in 1..=packed.len() {
                let mut tracker = BackendResponseOrder::default();
                tracker.push_request(request_kind(case.request));
                if let Some(next_request) = case.suffix_request {
                    tracker.push_request(request_kind(next_request));
                }

                let mut forwarded = Vec::new();
                let mut completed_count = 0;
                for chunk in packed.chunks(chunk_bytes) {
                    for output in tracker.client_writes_for_backend_read(chunk) {
                        match output {
                            OrderedClientWrite::Local(_) => panic!("unexpected local reply"),
                            OrderedClientWrite::Backend {
                                bytes,
                                completed: true,
                            } => {
                                completed_count += 1;
                                forwarded.extend_from_slice(bytes);
                            }
                            OrderedClientWrite::Backend {
                                bytes,
                                completed: false,
                            } => {
                                forwarded.extend_from_slice(bytes);
                            }
                        }
                    }
                }

                match case.disposition {
                    contract_fixtures::Disposition::Complete => {
                        assert_eq!(
                            forwarded, packed,
                            "{} at chunk size {chunk_bytes}",
                            case.name
                        );
                        assert_eq!(
                            completed_count,
                            1 + usize::from(case.suffix_request.is_some()),
                            "{} completion count at chunk size {chunk_bytes}",
                            case.name
                        );
                    }
                    contract_fixtures::Disposition::MalformedStatus => {
                        assert_eq!(
                            forwarded, case.response,
                            "{} at chunk size {chunk_bytes}",
                            case.name
                        );
                    }
                }
            }
        }
    }

    proptest::proptest! {
        #[test]
        fn multiline_framer_handles_generated_sequences_and_arbitrary_fragments(
            responses in multiline_response_sequences(),
            chunk_sizes in proptest::collection::vec(1usize..128, 1..128),
        ) {
            use proptest::prelude::*;

            let expected_stream = responses.concat();
            for first_chunk_size in [64, 1] {
                let mut stream_offset = 0;
                let mut chunk_index = 0;
                let mut response_index = 0;
                let mut current_response = Vec::new();
                let mut assembled = Vec::new();
                let mut framer = MultilineFramer::default();

                while stream_offset < expected_stream.len() {
                    let chunk_size = if chunk_index == 0 {
                        first_chunk_size
                    } else {
                        chunk_sizes[(chunk_index - 1) % chunk_sizes.len()]
                    };
                    let chunk_end = (stream_offset + chunk_size).min(expected_stream.len());
                    let chunk = &expected_stream[stream_offset..chunk_end];
                    let mut chunk_offset = 0;

                    while chunk_offset < chunk.len() {
                        let remaining = &chunk[chunk_offset..];
                        match framer
                            .split_chunk(remaining, PackedPendingBytesPolicy::Allow)
                            .expect("allowing packed status prefixes cannot reject generated input")
                        {
                            ChunkProgress::Incomplete => {
                                current_response.extend_from_slice(remaining);
                                chunk_offset = chunk.len();
                            }
                            ChunkProgress::Complete(complete) => {
                                let consumed = complete.consumed.0;
                                prop_assert!(consumed > 0, "a completion must consume input bytes");
                                prop_assert!(consumed <= remaining.len());
                                current_response.extend_from_slice(&remaining[..consumed]);
                                prop_assert_eq!(
                                    &current_response,
                                    &responses[response_index],
                                "response {} must end at its generated record boundary",
                                response_index
                                );
                                assembled.extend_from_slice(&current_response);
                                current_response.clear();
                                response_index += 1;
                                chunk_offset += consumed;
                                framer = MultilineFramer::default();
                            }
                        }
                    }

                    stream_offset = chunk_end;
                    chunk_index += 1;
                }

                prop_assert_eq!(response_index, responses.len());
                prop_assert!(current_response.is_empty(), "the final generated response must complete");
                prop_assert_eq!(&assembled, &expected_stream);
            }
        }
    }

    #[tokio::test]
    async fn isolated_single_line_reply_rejects_a_packed_next_response() {
        let pool = make_pool();
        let request = crate::protocol::RequestContext::from_verb_args(b"STAT", b"<first>");
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"223 0 <first>\r\n223 0 <next>\r\n");
        let response = ClassifiedResponse::read_for_test(&mut tokio::io::empty(), &request, buffer)
            .await
            .unwrap();
        assert_eq!(
            response.single_line_bytes(),
            Some(b"223 0 <first>\r\n".as_slice())
        );
        assert!(
            response.require_isolated_single_line().is_err(),
            "an isolated request must not authorize reuse with a following reply in its buffer"
        );
    }

    #[tokio::test]
    async fn classified_forwarding_preserves_shape_and_suffix_at_every_split() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"STAT <first>\r\n", b"223 0 <first>\r\n"),
            (b"BODY <first>\r\n", b"430 not found\r\n"),
            (b"BODY <first>\r\n", b"222 0 <first>\r\n.\r\n"),
            (
                b"BODY <first>\r\n",
                b"222 0 <first>\r\n..dot\r\nbody\r\n.\r\n",
            ),
            (
                b"HEAD <first>\r\n",
                b"221 0 <first>\r\nSubject: folded\r\n continuation\r\n.\r\n",
            ),
            (b"GROUP alt.test\r\n", b"211 1 1 1 alt.test\r\n"),
            (
                b"LISTGROUP alt.test\r\n",
                b"211 1 1 1 alt.test\r\n1\r\n.\r\n",
            ),
        ];
        let next = b"223 0 <next>\r\n";
        for &(command, wire) in cases {
            let request = crate::protocol::RequestContext::parse(command).unwrap();
            for split in 0..=wire.len() {
                let pool = make_pool();
                let mut buffer = pool.acquire();
                buffer.copy_from_slice(&wire[..split]);
                let tail = [wire[split..].as_ref(), next.as_slice()].concat();
                let mut conn = mock_backend_conn(vec![tail]).await;
                let mut response = ClassifiedResponse::read_for_test(&mut conn, &request, buffer)
                    .await
                    .unwrap();
                let mut writer = RecordingWriter::default();
                let bytes = response
                    .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
                    .unwrap()
                    .write(&mut writer)
                    .await
                    .unwrap()
                    .bytes_written_u64();
                assert_eq!(
                    bytes,
                    wire.len() as u64,
                    "command={command:?}, split={split}"
                );
                assert_eq!(writer.bytes, wire, "command={command:?}, split={split}");
                let mut following = [0; 14];
                conn.read_exact(&mut following).await.unwrap();
                assert_eq!(&following, next, "command={command:?}, split={split}");
            }
        }
    }

    async fn loopback_connection_stream() -> crate::stream::ConnectionStream {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("loopback addr");
        let client = tokio::spawn(async move {
            tokio::net::TcpStream::connect(addr)
                .await
                .expect("connect loopback client")
        });
        let (server, _) = listener.accept().await.expect("accept loopback client");
        let _client = client.await.expect("client task");
        crate::stream::ConnectionStream::plain(server)
    }

    async fn capture_response_for_test(
        conn: &mut crate::stream::ConnectionStream,
        first_chunk: &[u8],
        request_line: &[u8],
        pool: &crate::pool::BufferPool,
    ) -> Result<crate::pool::ChunkedResponse, ResponseTransferError> {
        let request = crate::protocol::RequestContext::parse(request_line)
            .expect("test request should parse");
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(first_chunk);
        let mut captured = crate::pool::ChunkedResponse::default();
        capture_response(
            &request,
            io_buffer,
            conn,
            &mut captured,
            pool,
            crate::types::BackendId::from_index(1),
        )
        .await?;
        Ok(captured)
    }

    #[tokio::test]
    async fn capture_and_write_streams_without_retention_after_limit() {
        let first = b"220 Article follows\r\n1234567890\r\n";
        let rest = b"tail\r\n.\r\n";
        let expected = [first.as_slice(), rest.as_slice()].concat();
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![rest.to_vec()]).await;
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(first);
        let mut captured = crate::pool::ChunkedResponse::default();
        let mut writer = RecordingWriter::default();

        let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, io_buffer)
            .await
            .unwrap();
        let (bytes_written, retained) = classified
            .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(1))
            .unwrap()
            .capture_and_write(&mut writer, &mut captured, first.len() - 1)
            .await
            .expect("oversized retained response should stream through");

        assert_eq!(bytes_written as usize, expected.len());
        assert!(retained.is_none());
        assert!(captured.is_empty());
        assert_eq!(writer.bytes, expected);
    }

    #[tokio::test]
    async fn capture_and_write_streams_initial_bytes_before_response_completes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let first = b"220 0 <stream-cache@example>\r\nfirst-chunk\r\n";
        let second = b"second-chunk\r\n.\r\n";
        let expected = [first.as_slice(), second.as_slice()].concat();

        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = release_rx.await;
            stream.write_all(second).await.unwrap();
            stream.flush().await.unwrap();
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut conn = crate::stream::ConnectionStream::plain(tcp);
        let pool = make_pool();
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <stream-cache@example>\r\n")
            .expect("valid request");
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(first);
        let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, io_buffer)
            .await
            .unwrap();

        let (mut client_writer, mut client_reader) = tokio::io::duplex(4096);
        let transfer_task = tokio::spawn(async move {
            let mut captured = crate::pool::ChunkedResponse::default();
            let result = classified
                .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
                .unwrap()
                .capture_and_write(&mut client_writer, &mut captured, 4 * 1024 * 1024)
                .await;
            (result, captured)
        });

        let mut got_first = vec![0u8; first.len()];
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client_reader.read_exact(&mut got_first),
        )
        .await
        .expect("status line and first chunk must stream immediately while caching")
        .unwrap();
        assert_eq!(got_first, first);

        release_tx.send(()).unwrap();
        let mut got_second = vec![0u8; second.len()];
        client_reader.read_exact(&mut got_second).await.unwrap();
        assert_eq!(got_second, second);

        let (result, captured) = transfer_task.await.unwrap();
        let (written, retained) = result.expect("streaming cache transfer must succeed");
        assert_eq!(written as usize, expected.len());
        assert!(captured.is_empty());
        assert_eq!(retained.expect("within limit").bytes().to_vec(), expected);
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn capture_and_write_drops_cache_mid_stream_when_exceeding_limit_without_resending() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let first = b"220 0 <drop-mid@example>\r\nchunk-1\r\n";
        let second = b"chunk-2\r\n";
        let third = b"chunk-3-pushes-over-limit\r\n.\r\n";
        let expected = [first.as_slice(), second.as_slice(), third.as_slice()].concat();
        let limit = first.len() + second.len();

        let (tx2, rx2) = tokio::sync::oneshot::channel::<()>();
        let (tx3, rx3) = tokio::sync::oneshot::channel::<()>();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = rx2.await;
            stream.write_all(second).await.unwrap();
            stream.flush().await.unwrap();
            let _ = rx3.await;
            stream.write_all(third).await.unwrap();
            stream.flush().await.unwrap();
        });

        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut conn = crate::stream::ConnectionStream::plain(tcp);
        let pool = make_pool();
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <drop-mid@example>\r\n")
            .expect("valid request");
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(first);
        let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, io_buffer)
            .await
            .unwrap();

        let (mut client_writer, mut client_reader) = tokio::io::duplex(4096);
        let transfer_task = tokio::spawn(async move {
            let mut captured = crate::pool::ChunkedResponse::default();
            let result = classified
                .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
                .unwrap()
                .capture_and_write(&mut client_writer, &mut captured, limit)
                .await;
            (result, captured)
        });

        let mut got = vec![0u8; first.len()];
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client_reader.read_exact(&mut got),
        )
        .await
        .expect("first chunk must stream immediately")
        .unwrap();
        assert_eq!(got, first);

        tx2.send(()).unwrap();
        let mut got2 = vec![0u8; second.len()];
        tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client_reader.read_exact(&mut got2),
        )
        .await
        .expect("second chunk must stream immediately while still retaining")
        .unwrap();
        assert_eq!(got2, second);

        tx3.send(()).unwrap();
        let mut got3 = vec![0u8; third.len()];
        client_reader.read_exact(&mut got3).await.unwrap();
        assert_eq!(got3, third);

        let (result, captured) = transfer_task.await.unwrap();
        let (written, retained) = result.expect("overflowing transfer must stream cleanly");
        assert_eq!(written as usize, expected.len());
        assert!(retained.is_none());
        assert!(captured.is_empty());
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn small_configured_buffer_pool_still_reads_max_512_byte_status_line() {
        let pool = crate::pool::BufferPool::new(BufferSize::try_new(128).unwrap(), 1);
        let request = crate::protocol::RequestContext::parse(b"STAT <a@example>\r\n").unwrap();
        let mut status_line = b"223 0 <a@example> ".to_vec();
        status_line.resize(crate::constants::buffer::COMMAND - 2, b'x');
        status_line.extend_from_slice(b"\r\n");
        assert_eq!(status_line.len(), crate::constants::buffer::COMMAND);

        let classified = ClassifiedResponse::read_for_test(
            &mut status_line.as_slice(),
            &request,
            pool.acquire(),
        )
        .await
        .expect("small configured BufferPool must still accept a 512-byte RFC 3977 status line");
        assert_eq!(
            classified.status_code(),
            Some(crate::protocol::StatusCode::new(223))
        );
        assert_eq!(classified.single_line_bytes(), Some(status_line.as_slice()));
    }

    #[tokio::test]
    async fn capture_and_write_complete_oversized_response_is_not_retained() {
        let response = b"220 Article follows\r\n1234567890\r\n.\r\n";
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(response);
        let mut captured = crate::pool::ChunkedResponse::default();
        let mut writer = RecordingWriter::default();

        let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, io_buffer)
            .await
            .unwrap();
        let (bytes_written, retained) = classified
            .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(1))
            .unwrap()
            .capture_and_write(&mut writer, &mut captured, response.len() - 1)
            .await
            .expect("complete oversized retained response should still write");

        assert_eq!(bytes_written as usize, response.len());
        assert!(retained.is_none());
        assert!(captured.is_empty());
        assert_eq!(writer.bytes, response);
    }

    #[tokio::test]
    async fn capture_and_write_returns_framer_bound_cache_payload_end() {
        let response = b"222 0 <test@example.com>\r\nBody\r\n.\r\n";
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;
        let request = crate::protocol::RequestContext::parse(b"BODY <test@example.com>\r\n")
            .expect("valid request");
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(response);
        let mut captured = crate::pool::ChunkedResponse::default();
        let mut writer = RecordingWriter::default();

        let mut classified = ClassifiedResponse::read_for_test(&mut conn, &request, io_buffer)
            .await
            .unwrap();
        let (bytes_written, captured_response) = classified
            .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(0))
            .unwrap()
            .capture_and_write(&mut writer, &mut captured, response.len())
            .await
            .expect("response should be retained");

        assert_eq!(bytes_written as usize, response.len());
        let cache_input = captured_response
            .expect("retained response")
            .into_cache_ingest();
        let entry = crate::cache::CachedArticle::from_unframed_ingest_for_test(
            crate::cache::CacheIngestResponse::FramedChunked(cache_input),
            crate::cache::ttl::CacheTier::new(0),
        );
        assert_eq!(entry.status_code(), crate::protocol::StatusCode::new(222));
        let rendered = entry
            .cached_response_for(crate::protocol::RequestKind::Body, "<test@example.com>")
            .expect("cached body");
        let mut output = Vec::new();
        rendered.write_to(&mut output).await.unwrap();
        assert_eq!(output, response);
    }

    #[tokio::test(start_paused = true)]
    async fn isolated_body_capture_stops_when_the_backend_stalls() {
        let pool = make_pool();
        let (_peer, reader) = tokio::io::duplex(4096);
        let mut conn = crate::stream::ConnectionStream::for_test(reader);
        let mut buf = pool.acquire();
        buf.copy_from_slice(b"222 0 <a@example>\r\npartial");
        let mut capture = pool.acquire_capture();
        let timeout = crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW;
        let result = tokio::time::timeout(
            timeout + std::time::Duration::from_secs(1),
            capture_isolated_multiline_response(&mut conn, &mut buf, &mut capture),
        )
        .await
        .expect("capture never stopped")
        .unwrap_err();
        assert_eq!(
            result.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::TimedOut
        );
    }

    #[tokio::test]
    async fn isolated_capture_enforces_max_response_size_cap() {
        let response = b"220 Article follows\r\n1234567890\r\n.\r\n";
        let pool = make_pool();

        // Exact limit succeeds.
        let mut conn = mock_backend_conn(vec![]).await;
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(response);
        let mut capture = pool.acquire_capture();
        StreamingResponse::isolated_for_test(&mut conn, &mut io_buffer, &pool)
            .expect("valid response")
            .capture_into(&mut capture, response.len())
            .await
            .expect("response at exact max_bytes cap must succeed");
        assert_eq!(&capture[..], response.as_slice());

        // One byte over the limit fails cleanly and clears partial capture bytes.
        let mut conn = mock_backend_conn(vec![b"rest\r\n.\r\n".to_vec()]).await;
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(b"220 Article follows\r\n1234567890\r\n");
        let mut capture = pool.acquire_capture();
        let err = StreamingResponse::isolated_for_test(&mut conn, &mut io_buffer, &pool)
            .expect("valid initial chunk")
            .capture_into(&mut capture, response.len() - 1)
            .await
            .expect_err("response exceeding max_bytes cap must fail");
        assert!(
            matches!(
                err.downcast_ref::<FramingError>(),
                Some(FramingError::CapturedResponseTooLarge { .. })
            ),
            "expected CapturedResponseTooLarge, got: {err:#}"
        );
        assert!(capture.is_empty());
    }

    #[tokio::test]
    async fn isolated_optional_chunked_capture_drains_after_limit_without_retention() {
        let first = b"220 Article follows\r\n1234567890\r\n";
        let rest = b"tail\r\n.\r\n";
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![rest.to_vec()]).await;
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(first);
        let mut captured = crate::pool::ChunkedResponse::default();

        let (wire_len, retained) =
            StreamingResponse::isolated_for_test(&mut conn, &mut io_buffer, &pool)
                .expect("valid initial response")
                .capture_chunked_optional(&mut captured, first.len() - 1)
                .await
                .expect("oversized isolated response should drain cleanly");

        assert_eq!(wire_len as usize, first.len() + rest.len());
        assert!(retained.is_none());
        assert!(captured.is_empty());
        assert!(!conn.has_pending_bytes());
    }

    #[tokio::test]
    async fn isolated_cursor_rejects_a_packed_multiline_suffix() {
        let packed = b"220 Article follows\r\nbody\r\n.\r\n223 1 <next@test> exists\r\n";
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(packed);

        assert!(matches!(
            StreamingResponse::isolated_for_test(&mut conn, &mut io_buffer, &pool),
            Err(FramingError::UnexpectedTrailingResponseBytes)
        ));
    }

    #[tokio::test]
    async fn isolated_optional_chunked_capture_retains_exact_limit_response() {
        let response = b"220 Article follows\r\n1234567890\r\n.\r\n";
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(response);
        let mut captured = crate::pool::ChunkedResponse::default();

        let (wire_len, retained) =
            StreamingResponse::isolated_for_test(&mut conn, &mut io_buffer, &pool)
                .expect("valid initial response")
                .capture_chunked_optional(&mut captured, response.len())
                .await
                .expect("boundary-sized isolated response should capture cleanly");

        assert_eq!(wire_len as usize, response.len());
        assert!(retained.is_some());
        assert_eq!(captured.to_vec(), response);
        assert!(!conn.has_pending_bytes());
    }

    #[tokio::test]
    async fn isolated_optional_chunked_capture_complete_oversized_response_is_not_retained() {
        let response = b"220 Article follows\r\n1234567890\r\n.\r\n";
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(response);
        let mut captured = crate::pool::ChunkedResponse::default();

        let (wire_len, retained) =
            StreamingResponse::isolated_for_test(&mut conn, &mut io_buffer, &pool)
                .expect("valid initial response")
                .capture_chunked_optional(&mut captured, response.len() - 1)
                .await
                .expect("complete oversized isolated response should drain cleanly");

        assert_eq!(wire_len as usize, response.len());
        assert!(retained.is_none());
        assert!(captured.is_empty());
        assert!(!conn.has_pending_bytes());
    }

    async fn mock_backend_conn(chunks: Vec<Vec<u8>>) -> crate::stream::ConnectionStream {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            for chunk in chunks {
                stream.write_all(&chunk).await.unwrap();
            }
            stream.shutdown().await.unwrap();
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        crate::stream::ConnectionStream::plain(stream)
    }

    #[tokio::test]
    async fn isolated_payload_capture_excludes_terminator_at_every_split() {
        use crate::protocol::RequestKind;
        for (kind, content, expected) in [
            // Compatibility with headerless input, separate from the RFC corpus.
            (
                RequestKind::Article,
                "220 0 <a@example>\r\n\r\n",
                "220 0 <a@example>\r\n\r\n",
            ),
            (
                RequestKind::Article,
                "220 0 <a@example>\r\nSubject: test\r\n\r\nbody\r\n",
                "220 0 <a@example>\r\nSubject: test\r\n\r\nbody",
            ),
            (
                RequestKind::Article,
                "220 0 <a@example>\r\nSubject: test\r\n\r\n",
                "220 0 <a@example>\r\nSubject: test\r\n\r\n",
            ),
            (
                RequestKind::Article,
                "220 0 <a@example>\r\nSubject: test\r\n\r\nbody\r\n\r\n",
                "220 0 <a@example>\r\nSubject: test\r\n\r\nbody\r\n",
            ),
            (
                RequestKind::Body,
                "222 0 <a@example>\r\n",
                "222 0 <a@example>\r\n",
            ),
            (
                RequestKind::Head,
                "221 0 <a@example>\r\nSubject: test\r\n",
                "221 0 <a@example>\r\nSubject: test",
            ),
        ] {
            let wire = format!("{content}.\r\n");
            assert_isolated_payload_capture_at_every_split(
                kind,
                wire.as_bytes(),
                expected.as_bytes(),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn isolated_payload_capture_rejects_invalid_status_line_end() {
        let response = b"222 Body follows\r\nbody\r\n.\r\n";
        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(response);
        let mut capture = pool.acquire_capture();
        let mut conn = mock_backend_conn(vec![]).await;

        let error = StreamingResponse::isolated_for_test(&mut conn, &mut io_buffer, &pool)
            .unwrap()
            .capture_payload_into(
                &mut capture,
                crate::protocol::RequestKind::Body,
                crate::protocol::StatusLineEnd::new(response.len() + 1),
                crate::constants::buffer::STANDALONE_CAPTURE_MAX,
            )
            .await
            .unwrap_err();

        assert!(error.to_string().contains("metadata"));
    }

    async fn assert_isolated_payload_capture_at_every_split(
        kind: crate::protocol::RequestKind,
        response: &[u8],
        expected: &[u8],
    ) {
        for split in 0..=response.len() {
            let pool = make_pool();
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(&response[..split]);
            let mut capture = pool.acquire_capture();
            let mut conn = mock_backend_conn(vec![response[split..].to_vec()]).await;

            StreamingResponse::isolated_for_test(&mut conn, &mut io_buffer, &pool)
                .unwrap()
                .capture_payload_into(
                    &mut capture,
                    kind,
                    crate::protocol::StatusLineEnd::new(status_line_len(response).unwrap()),
                    crate::constants::buffer::STANDALONE_CAPTURE_MAX,
                )
                .await
                .unwrap();

            assert_eq!(&capture[..], expected, "split={split}");
        }
    }

    #[tokio::test]
    async fn capture_response_returns_complete_multiline_response() {
        let response = b"220 Article follows\r\nLine 1\r\nLine 2\r\n.\r\n";
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;

        let captured =
            capture_response_for_test(&mut conn, response, b"ARTICLE <test@example>\r\n", &pool)
                .await
                .unwrap();

        assert_eq!(captured.to_vec(), response);
    }

    #[tokio::test]
    async fn capture_response_handles_empty_multiline_body() {
        let response = b"220 0 Article follows\r\n.\r\n";
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;

        let captured =
            capture_response_for_test(&mut conn, response, b"ARTICLE <test@example>\r\n", &pool)
                .await
                .unwrap();

        assert_eq!(captured.to_vec(), response);
    }

    #[tokio::test]
    async fn capture_response_preserves_queued_next_reply_from_same_read() {
        let first_response = b"220 Article follows\r\nLine 1\r\n.\r\n";
        let next_reply = b"223 0 <next@example>\r\n";
        let mut combined = Vec::from(first_response.as_slice());
        combined.extend_from_slice(next_reply);

        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;

        let captured =
            capture_response_for_test(&mut conn, &combined, b"ARTICLE <test@example>\r\n", &pool)
                .await
                .unwrap();

        assert_eq!(captured.to_vec(), first_response);
        assert!(conn.has_pending_bytes());
        assert_eq!(conn.pending_bytes_len(), next_reply.len());
    }

    #[tokio::test]
    async fn capture_response_preserves_queued_next_reply_from_later_read() {
        let first_chunk = b"220 Article follows\r\nLine 1\r\n";
        let tail_chunk = b".\r\n223 0 <next@example>\r\n".to_vec();

        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![tail_chunk]).await;

        let captured =
            capture_response_for_test(&mut conn, first_chunk, b"ARTICLE <test@example>\r\n", &pool)
                .await
                .unwrap();

        assert_eq!(captured.to_vec(), b"220 Article follows\r\nLine 1\r\n.\r\n");
        assert!(conn.has_pending_bytes());
    }

    #[tokio::test]
    async fn capture_response_handles_large_article_across_chunks() {
        let header = b"220 Article follows\r\n";
        let mut body = Vec::new();
        for i in 0..1000 {
            body.extend_from_slice(format!("Line {i}\r\n").as_bytes());
        }

        let mut expected_response = Vec::new();
        expected_response.extend_from_slice(header);
        expected_response.extend_from_slice(&body);
        expected_response.extend_from_slice(b".\r\n");

        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![expected_response[header.len()..].to_vec()]).await;

        let captured =
            capture_response_for_test(&mut conn, header, b"ARTICLE <test@example>\r\n", &pool)
                .await
                .expect("large multiline response should capture successfully");

        assert_eq!(captured.to_vec(), expected_response);
    }

    #[tokio::test]
    async fn capture_response_moves_scratch_buffers_across_chunks() {
        let header = b"220 Article follows\r\n";
        let mut body_chunk = vec![b'x'; 798];
        body_chunk.extend_from_slice(b"\r\n");
        let mut expected_response = Vec::new();
        expected_response.extend_from_slice(header);
        expected_response.extend_from_slice(&body_chunk);
        expected_response.extend_from_slice(b".\r\n");

        let pool = crate::pool::BufferPool::new(
            BufferSize::try_new(crate::pool::BufferPool::MIN_BUFFER_SIZE).unwrap(),
            2,
        )
        .with_capture_pool(crate::pool::BufferPool::MIN_BUFFER_SIZE, 4);
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(header);
        let mut captured = crate::pool::ChunkedResponse::default();
        let mut conn = mock_backend_conn(vec![body_chunk.clone(), b".\r\n".to_vec()]).await;
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");

        capture_response(
            &request,
            io_buffer,
            &mut conn,
            &mut captured,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect("multiline response capture should succeed");

        assert_eq!(captured.to_vec(), expected_response);
        assert_eq!(
            pool.available_buffers(),
            0,
            "captured multiline response should hold pooled read buffers instead of copying into capture buffers"
        );
    }

    #[tokio::test]
    async fn capture_preserves_first_response_before_a_full_buffer_of_bad_status_bytes() {
        let first_chunk = b"220 Article follows\r\nLong body content here";
        let expected_tail = b" more body\r\n.\r\n";
        let mut second_chunk = expected_tail.to_vec();
        second_chunk.resize(4096, b'X');

        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(4096).unwrap(), 2);
        let mut conn = mock_backend_conn(vec![second_chunk]).await;

        let captured =
            capture_response_for_test(&mut conn, first_chunk, b"ARTICLE <test@example>\r\n", &pool)
                .await
                .unwrap();

        assert_eq!(
            captured.to_vec(),
            [first_chunk.as_slice(), expected_tail].concat()
        );
        assert!(conn.has_pending_bytes());
    }

    #[tokio::test]
    async fn capture_response_completes_request_context() {
        let response = b"223 0 <test@example>\r\n";
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;
        let backend_id = crate::types::BackendId::from_index(1);
        let mut request = crate::protocol::RequestContext::parse(b"STAT <test@example>\r\n")
            .expect("valid request line");

        let captured =
            capture_response_for_test(&mut conn, response, b"STAT <test@example>\r\n", &pool)
                .await
                .unwrap();
        request.complete_backend_response(
            backend_id,
            crate::protocol::StatusCode::new(223),
            captured,
        );

        assert_eq!(
            request.response_status(),
            Some(crate::protocol::StatusCode::new(223))
        );
        assert_eq!(request.backend_id(), Some(backend_id));
        assert_eq!(request.response_payload_eq(response), Some(true));
    }

    #[tokio::test]
    async fn capture_response_errors_on_truncated_multiline_response() {
        let partial = b"220 Article follows\r\nIncomplete body\r\n";
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;

        let result =
            capture_response_for_test(&mut conn, partial, b"ARTICLE <test@example>\r\n", &pool)
                .await;

        assert!(matches!(
            result,
            Err(ResponseTransferError::BackendEof { .. })
        ));
    }

    #[tokio::test]
    async fn article_430_response_is_captured_as_single_line() {
        let pool = make_pool();
        let combined = b"430 No article with that message-id\r\n223 0 <next@example>\r\n";
        let mut conn = mock_backend_conn(vec![]).await;

        let captured =
            capture_response_for_test(&mut conn, combined, b"ARTICLE <test@example>\r\n", &pool)
                .await
                .expect("430 article miss should stay single-line");

        assert_eq!(
            captured.to_vec(),
            b"430 No article with that message-id\r\n"
        );
        assert!(conn.has_pending_bytes());
        assert_eq!(conn.pending_bytes_len(), b"223 0 <next@example>\r\n".len());
    }

    #[tokio::test]
    async fn capture_response_handles_complete_article_with_queued_pending_bytes() {
        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![]).await;

        let result = capture_response_for_test(
            &mut conn,
            b"220 Article follows\r\nbody\r\n.\r\n223 0 <next@example>\r\n",
            b"ARTICLE <test@example>\r\n",
            &pool,
        )
        .await;

        assert!(result.is_ok());
        assert!(conn.has_pending_bytes());
    }

    #[tokio::test]
    async fn single_line_capture_preserves_next_reply() {
        let pool = make_pool();
        let combined = b"223 0 <test@example>\r\n430 No article with that message-id\r\n";
        let mut conn = mock_backend_conn(vec![]).await;

        let captured =
            capture_response_for_test(&mut conn, combined, b"STAT <test@example>\r\n", &pool)
                .await
                .expect("single-line response should capture cleanly");

        assert_eq!(captured.to_vec(), b"223 0 <test@example>\r\n");
        assert!(conn.has_pending_bytes());
        assert_eq!(
            conn.pending_bytes_len(),
            b"430 No article with that message-id\r\n".len()
        );
    }

    #[tokio::test]
    async fn capture_response_retains_only_the_queued_input_buffer_until_disconnect() {
        let pool = crate::pool::BufferPool::new(crate::types::BufferSize::try_new(64).unwrap(), 2);
        assert_eq!(pool.stats(), (0, 0, 2));

        {
            let combined = b"223 0 <test@example>\r\n430 No article with that message-id\r\n";
            let mut conn = mock_backend_conn(vec![]).await;

            let captured =
                capture_response_for_test(&mut conn, combined, b"STAT <test@example>\r\n", &pool)
                    .await
                    .expect("single-line response should capture cleanly");

            assert_eq!(captured.to_vec(), b"223 0 <test@example>\r\n");
            drop(captured);
            assert!(conn.has_pending_bytes());
            assert_eq!(pool.stats(), (1, 1, 2));
        }

        assert_eq!(pool.stats(), (2, 0, 2));
    }

    #[tokio::test]
    async fn capture_response_preserves_queued_next_reply_across_boundary() {
        let first_chunk = b"220 Article follows\r\nLine 1\r\n.";
        let second_response = b"220 Next follows\r\nLine 2\r\n.\r\n";
        let mut later_chunk = b"\r\n".to_vec();
        later_chunk.extend_from_slice(second_response);

        let pool = make_pool();
        let mut conn = mock_backend_conn(vec![later_chunk]).await;

        let captured =
            capture_response_for_test(&mut conn, first_chunk, b"ARTICLE <test@example>\r\n", &pool)
                .await
                .unwrap();

        assert_eq!(captured.to_vec(), b"220 Article follows\r\nLine 1\r\n.\r\n");
        assert!(conn.has_pending_bytes());
    }

    #[tokio::test]
    async fn complete_multiline_write_queues_packed_suffix_without_copying_bytes() {
        crate::pool::buffer::reset_hot_path_allocation_metrics();
        let chunk = b"220 article\r\nbody\r\n.\r\n223 0 <next>\r\n";
        let response_len = b"220 article\r\nbody\r\n.\r\n".len();
        let mut framed = CompleteResponseWindow {
            response: 0..response_len,
            next_response_input: response_len..chunk.len(),
        };
        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(chunk);
        let mut conn = loopback_connection_stream().await;
        let mut writer = Vec::new();

        let mut progress = crate::session::response_transfer::TransferProgress::default();
        let written = framed
            .write_from(&mut writer, &mut io_buffer, &mut conn, &pool, &mut progress)
            .await
            .expect("complete response should write");

        assert_eq!(written.bytes_written_u64(), response_len as u64);
        assert_eq!(progress.client_bytes_written.as_u64(), response_len as u64);
        assert_eq!(writer, &chunk[..response_len]);
        assert_eq!(conn.pending_bytes_len(), b"223 0 <next>\r\n".len());
        let metrics = crate::pool::buffer::hot_path_allocation_metrics_snapshot();
        assert_eq!(metrics.pending_backend_byte_heap_fallbacks, 0);
    }

    #[tokio::test]
    async fn single_line_write_queues_packed_suffix_without_copying_bytes() {
        crate::pool::buffer::reset_hot_path_allocation_metrics();
        let chunk = b"223 0 <first>\r\n223 0 <next>\r\n";
        let response_len = b"223 0 <first>\r\n".len();
        let request =
            crate::protocol::RequestContext::parse(b"STAT <first>\r\n").expect("valid request");
        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(chunk);
        let mut conn = loopback_connection_stream().await;
        let mut writer = Vec::new();

        let written = write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect("single-line response should write");

        assert_eq!(written, response_len as u64);
        assert_eq!(writer, &chunk[..response_len]);
        assert_eq!(conn.pending_bytes_len(), b"223 0 <next>\r\n".len());
        let metrics = crate::pool::buffer::hot_path_allocation_metrics_snapshot();
        assert_eq!(metrics.pending_backend_byte_heap_fallbacks, 0);
    }

    #[tokio::test]
    async fn complete_multiline_write_client_error_preserves_packed_suffix() {
        let chunk = b"220 article\r\nbody\r\n.\r\n223 0 <next>\r\n";
        let response_len = b"220 article\r\nbody\r\n.\r\n".len();
        let mut framed = CompleteResponseWindow {
            response: 0..response_len,
            next_response_input: response_len..chunk.len(),
        };
        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(chunk);
        let mut conn = loopback_connection_stream().await;
        let mut writer = FailingWriter;

        let mut progress = crate::session::response_transfer::TransferProgress::default();
        let err = framed
            .write_from(&mut writer, &mut io_buffer, &mut conn, &pool, &mut progress)
            .await;

        assert!(matches!(
            err,
            Err(ResponseTransferError::ClientDisconnect(_))
        ));
        assert_eq!(progress.client_bytes_written.as_u64(), 0);
        assert_eq!(conn.pending_bytes_len(), b"223 0 <next>\r\n".len());
    }

    #[tokio::test]
    async fn single_line_write_client_error_preserves_packed_suffix() {
        let chunk = b"223 0 <first>\r\n223 0 <next>\r\n";
        let request =
            crate::protocol::RequestContext::parse(b"STAT <first>\r\n").expect("valid request");
        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(chunk);
        let mut conn = loopback_connection_stream().await;
        let mut writer = FailingWriter;

        let err = write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await;

        assert!(matches!(
            err,
            Err(ResponseTransferError::ClientDisconnect(_))
        ));
        assert_eq!(conn.pending_bytes_len(), b"223 0 <next>\r\n".len());
    }

    #[tokio::test]
    async fn complete_multiline_split_boundaries_preserve_packed_suffix_on_write_error() {
        let first_response = b"220 article\r\nbody\r\n.\r\n";
        let next_response = b"223 0 <next>\r\n";
        let pool = make_pool();

        for split in 1..first_response.len() {
            let initial = &first_response[..split];
            let mut continuation = Vec::from(&first_response[split..]);
            continuation.extend_from_slice(next_response);
            let mut framer = MultilineFramer::default();
            match framer.frame_multiline_chunk(initial) {
                ResponseWindow::Incomplete(_) => {}
                ResponseWindow::Complete(_) => panic!("split={split} unexpectedly complete"),
            };
            let mut complete = match framer.frame_multiline_chunk(&continuation) {
                ResponseWindow::Complete(complete) => complete,
                ResponseWindow::Incomplete(_) => {
                    panic!("split={split} did not complete on continuation")
                }
            };

            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(&continuation);
            let mut conn = loopback_connection_stream().await;
            let mut writer = FailingWriter;

            let mut progress = crate::session::response_transfer::TransferProgress::default();
            let err = complete
                .write_from(&mut writer, &mut io_buffer, &mut conn, &pool, &mut progress)
                .await;

            assert!(matches!(
                err,
                Err(ResponseTransferError::ClientDisconnect(_))
            ));
            assert_eq!(progress.client_bytes_written.as_u64(), 0);
            assert_eq!(
                conn.pending_bytes_len(),
                next_response.len(),
                "split={split}"
            );
        }
    }

    #[tokio::test]
    async fn write_response_complete_multiline_queues_packed_suffix_as_pooled_input() {
        let first_response = b"220 article\r\nbody\r\n.\r\n";
        let next_response = b"223 0 <next>\r\n";
        let mut chunk = Vec::from(first_response.as_slice());
        chunk.extend_from_slice(next_response);

        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(&chunk);
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");
        let mut conn = loopback_connection_stream().await;
        let mut writer = Vec::new();

        let written = write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect("complete multiline response should write");

        assert_eq!(written, first_response.len() as u64);
        assert_eq!(writer, first_response);
        assert_eq!(conn.pending_bytes_len(), next_response.len());
        assert_eq!(
            pool.available_buffers(),
            1,
            "the consumed response returns its replacement scratch buffer; the packed suffix retains the original"
        );

        let mut pending = vec![0; next_response.len()];
        conn.read_exact(&mut pending).await.unwrap();
        assert_eq!(pending, next_response);
        assert_eq!(
            pool.available_buffers(),
            2,
            "draining pooled pending input also returns the original buffer"
        );
    }

    #[tokio::test]
    async fn ordered_response_reuses_packed_suffix_buffer_without_copying() {
        let first_response = b"220 article\r\nbody\r\n.\r\n";
        let next_response = b"223 0 <next>\r\n";
        let mut chunk = Vec::from(first_response.as_slice());
        chunk.extend_from_slice(next_response);

        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(&chunk);
        let packed_buffer_ptr = io_buffer.allocation_ptr();
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");
        let mut conn = loopback_connection_stream().await;
        let mut writer = Vec::new();

        write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect("complete multiline response should write");

        let next_buffer = take_queued_input_or_acquire_empty(&mut conn, &pool);

        assert_eq!(next_buffer.allocation_ptr(), packed_buffer_ptr);
        assert_eq!(next_buffer.as_ref(), next_response);
        assert!(!conn.has_pending_bytes());
    }

    #[tokio::test]
    async fn repeated_packed_responses_keep_reusing_the_original_buffer() {
        let first_response = b"220 first\r\nfirst body\r\n.\r\n";
        let second_response = b"220 second\r\nsecond body\r\n.\r\n";
        let third_response = b"223 0 <third>\r\n";
        let mut chunk = Vec::from(first_response.as_slice());
        chunk.extend_from_slice(second_response);
        chunk.extend_from_slice(third_response);

        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(&chunk);
        let original_allocation = io_buffer.allocation_ptr();
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");
        let mut conn = loopback_connection_stream().await;
        let mut writer = Vec::new();

        write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect("first response should write");

        let second_buffer = take_queued_input_or_acquire_empty(&mut conn, &pool);
        assert_eq!(second_buffer.allocation_ptr(), original_allocation);
        assert_eq!(second_buffer.as_ref(), &chunk[first_response.len()..]);
        writer.clear();
        write_response(
            &request,
            second_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect("second response should write");
        assert_eq!(writer, second_response);

        let third_buffer = take_queued_input_or_acquire_empty(&mut conn, &pool);
        assert_eq!(third_buffer.allocation_ptr(), original_allocation);
        assert_eq!(third_buffer.as_ref(), third_response);
        assert!(!conn.has_pending_bytes());
    }

    #[tokio::test]
    async fn forwarding_a_dot_stuffed_body_preserves_a_malformed_second_reply() {
        let first = b"222 0 <a@test>\r\n..\r\nbody A\r\n.\r\n";
        let second = b"222\t0 <b@test>\r\nbody B\r\n.\r\n";
        let packed = [first.as_slice(), second].concat();
        let request = crate::protocol::RequestContext::parse(b"BODY <a@test>\r\n").unwrap();
        let pool = make_pool();
        for split in b"222 0 <a@test>\r\n".len()..=packed.len() {
            let mut buffer = pool.acquire();
            buffer.copy_from_slice(&packed[..split]);
            let mut conn = mock_backend_conn(vec![packed[split..].to_vec()]).await;
            let mut writer = Vec::new();
            let sent = write_response(
                &request,
                buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .unwrap();
            assert_eq!(sent, first.len() as u64, "split={split}");
            assert_eq!(writer, first, "split={split}");
            let mut remaining = vec![0; second.len()];
            conn.read_exact(&mut remaining).await.unwrap();
            assert_eq!(remaining.as_slice(), second, "split={split}");
        }
    }

    #[tokio::test]
    async fn packed_multiline_prefix_and_completion_use_one_contiguous_write_at_every_split() {
        let response = b"220 article\r\nbody\r\n.\r\n";
        let next_response = b"223 0 <next>\r\n";
        let status_line_len = b"220 article\r\n".len();
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");

        for split in status_line_len..response.len() {
            let pool = make_pool();
            let mut packed = b"discard".to_vec();
            packed.extend_from_slice(&response[..split]);
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(&packed);
            io_buffer.expose_initialized_range_without_copying(7..packed.len());
            let mut continuation = response[split..].to_vec();
            continuation.extend_from_slice(next_response);
            let mut conn = mock_backend_conn(vec![continuation]).await;
            let mut writer = RecordingWriter::default();

            let written = write_response(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(1),
            )
            .await
            .unwrap_or_else(|error| panic!("split={split}: {error}"));

            assert_eq!(written, response.len() as u64, "split={split}");
            assert_eq!(writer.bytes, response, "split={split}");
            assert_eq!(writer.scalar_writes, 1, "split={split}");
            assert_eq!(writer.vectored_writes, 0, "split={split}");
            let mut pending = vec![0; next_response.len()];
            conn.read_exact(&mut pending).await.unwrap();
            assert_eq!(pending, next_response, "split={split}");
        }
    }

    #[tokio::test]
    async fn packed_contiguous_write_failure_preserves_the_next_response_at_every_split() {
        let response = b"220 article\r\nbody\r\n.\r\n";
        let next_response = b"223 0 <next>\r\n";
        let status_line_len = b"220 article\r\n".len();
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");

        for split in status_line_len..response.len() {
            let pool = make_pool();
            let mut packed = b"discard".to_vec();
            packed.extend_from_slice(&response[..split]);
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(&packed);
            io_buffer.expose_initialized_range_without_copying(7..packed.len());
            let mut continuation = response[split..].to_vec();
            continuation.extend_from_slice(next_response);
            let mut conn = mock_backend_conn(vec![continuation]).await;
            let mut writer = FailingWriter;

            let error = write_response(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(1),
            )
            .await;

            assert!(
                matches!(error, Err(ResponseTransferError::ClientDisconnect(_))),
                "split={split}"
            );
            let mut pending = vec![0; next_response.len()];
            conn.read_exact(&mut pending).await.unwrap();
            assert_eq!(pending, next_response, "split={split}");
        }
    }

    #[tokio::test]
    async fn ordinary_incomplete_multiline_response_keeps_streaming_scalar_writes() {
        let first = b"220 article\r\nbody";
        let rest = b"\r\n.\r\n";
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");
        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(first);
        let mut conn = mock_backend_conn(vec![rest.to_vec()]).await;
        let mut writer = RecordingWriter::default();

        write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect("ordinary streaming response should write");

        assert_eq!(writer.bytes, [first.as_slice(), rest.as_slice()].concat());
        assert_eq!(writer.scalar_writes, 2);
        assert_eq!(writer.vectored_writes, 0);
    }

    #[tokio::test]
    async fn borrowed_stateful_multidigit_multiline_streams_first_chunk_without_retained_read() {
        use tokio::io::AsyncReadExt;

        let first = b"220 12345 <test@example>\r\nbody";
        let rest = b"\r\n.\r\n";
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");
        let pool = make_pool();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let release_rest = std::sync::Arc::new(tokio::sync::Notify::new());
        let release_rest_task = std::sync::Arc::clone(&release_rest);

        let backend = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(first).await.unwrap();
            release_rest_task.notified().await;
            stream.write_all(rest).await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut conn = crate::stream::ConnectionStream::plain(stream);

        let mut response = ClassifiedResponse::read_for_test(&mut conn, &request, pool.acquire())
            .await
            .expect("initial multiline chunk should classify");
        response.finalize_borrowed_stateful(&request);

        assert!(
            response.buffer.retained_append_permit().is_none(),
            "multi-digit article normalization must not mark a fresh buffer as retained"
        );

        let (mut client_read, mut client_write) = tokio::io::duplex(256);
        let write_task = tokio::spawn(async move {
            let mut streaming = response
                .stream_for_test(&mut conn, &pool, crate::types::BackendId::from_index(1))
                .expect("classified response should stream");
            streaming.write(&mut client_write).await
        });

        let expected_first = b"220 0 <test@example>\r\nbody";
        let mut first_buf = vec![0_u8; expected_first.len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client_read.read_exact(&mut first_buf),
        )
        .await
        .expect("first normalized chunk must stream before backend sends the rest")
        .unwrap();
        assert_eq!(&first_buf, expected_first);

        release_rest.notify_one();
        let mut rest_buf = vec![0_u8; rest.len()];
        client_read.read_exact(&mut rest_buf).await.unwrap();
        assert_eq!(&rest_buf, rest);

        let stats = write_task.await.unwrap().expect("write should succeed");
        assert_eq!(stats.bytes_written, expected_first.len() + rest.len());
        backend.await.unwrap();
    }

    #[tokio::test]
    async fn write_response_single_line_queues_packed_suffix_as_pooled_input() {
        let first_response = b"223 0 <first>\r\n";
        let next_response = b"223 0 <next>\r\n";
        let mut chunk = Vec::from(first_response.as_slice());
        chunk.extend_from_slice(next_response);

        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(&chunk);
        let request = crate::protocol::RequestContext::parse(b"STAT <test@example>\r\n")
            .expect("valid request");
        let mut conn = loopback_connection_stream().await;
        let mut writer = Vec::new();

        let written = write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect("single-line response should write");

        assert_eq!(written, first_response.len() as u64);
        assert_eq!(writer, first_response);
        assert_eq!(conn.pending_bytes_len(), next_response.len());
        assert_eq!(
            pool.available_buffers(),
            1,
            "the consumed response returns its replacement scratch buffer; the packed suffix retains the original"
        );

        let mut pending = vec![0; next_response.len()];
        conn.read_exact(&mut pending).await.unwrap();
        assert_eq!(pending, next_response);
        assert_eq!(
            pool.available_buffers(),
            2,
            "draining pooled pending input also returns the original buffer"
        );
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn write_response_single_line_records_response_write_metrics() {
        let _guard = crate::pool::buffer::response_write_metrics_test_guard();
        crate::pool::buffer::reset_response_write_metrics();
        crate::pool::buffer::set_response_write_metrics_enabled(true);

        let response = b"223 0 <first>\r\n";
        let request = crate::protocol::RequestContext::parse(b"STAT <test@example>\r\n")
            .expect("valid request");
        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(response);
        let mut conn = loopback_connection_stream().await;
        let mut writer = Vec::new();

        let written = write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect("single-line response should write");

        let metrics = crate::pool::buffer::response_write_metrics_snapshot();
        assert_eq!(written, response.len() as u64);
        assert_eq!(metrics.responses, 1);
        assert_eq!(metrics.single_chunk_responses, 1);
        assert_eq!(metrics.multi_chunk_responses, 0);
        assert_eq!(metrics.chunks_written, 1);
        assert_eq!(metrics.bytes_written, response.len());
        assert_eq!(metrics.tiny_chunks, 1);
        assert_eq!(metrics.tiny_chunk_bytes, response.len());
        assert_eq!(metrics.small_chunks, 1);
        assert_eq!(metrics.small_chunk_bytes, response.len());
        assert_eq!(metrics.max_chunks_per_response, 1);

        crate::pool::buffer::set_response_write_metrics_enabled(false);
        crate::pool::buffer::reset_response_write_metrics();
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn write_response_multiline_records_multi_chunk_response_write_metrics() {
        let _guard = crate::pool::buffer::response_write_metrics_test_guard();
        crate::pool::buffer::reset_response_write_metrics();
        crate::pool::buffer::set_response_write_metrics_enabled(true);

        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");
        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(b"220 article\r\n");
        let mut conn = mock_backend_conn(vec![b"body\r\n.\r\n".to_vec()]).await;
        let mut writer = Vec::new();

        let written = write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect("multiline response should write");

        let metrics = crate::pool::buffer::response_write_metrics_snapshot();
        let expected = b"220 article\r\nbody\r\n.\r\n";
        assert_eq!(written, expected.len() as u64);
        assert_eq!(writer, expected);
        assert_eq!(metrics.responses, 1);
        assert_eq!(metrics.single_chunk_responses, 0);
        assert_eq!(metrics.multi_chunk_responses, 1);
        assert_eq!(metrics.chunks_written, 2);
        assert_eq!(metrics.bytes_written, expected.len());
        assert_eq!(metrics.tiny_chunks, 2);
        assert_eq!(metrics.tiny_chunk_bytes, expected.len());
        assert_eq!(metrics.small_chunks, 2);
        assert_eq!(metrics.small_chunk_bytes, expected.len());
        assert_eq!(metrics.max_chunks_per_response, 2);

        crate::pool::buffer::set_response_write_metrics_enabled(false);
        crate::pool::buffer::reset_response_write_metrics();
    }

    #[tokio::test]
    async fn backend_eof_after_a_written_prefix_stops_another_response() {
        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(b"220 article\r\n");
        let mut conn = mock_backend_conn(vec![b"partial".to_vec()]).await;
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");
        let mut writer = Vec::new();

        let error = write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await
        .expect_err("backend closed after the client received a prefix");

        assert_eq!(writer, b"220 article\r\npartial");
        assert!(matches!(
            error,
            ResponseTransferError::DeliveredPrefix(ref inner)
                if matches!(inner.as_ref(), ResponseTransferError::BackendEof { .. })
        ));
        let session = crate::session::session_error::SessionError::from(error);
        assert!(session.blocks_another_response());
        assert!(!session.is_failed_client_write());
    }

    #[tokio::test]
    async fn incomplete_multiline_client_error_consumes_backend_response_boundary() {
        let pool = make_pool();
        let mut io_buffer = pool.acquire();
        io_buffer.copy_from_slice(b"220 article\r\n");
        let mut conn = mock_backend_conn(vec![b"body\r\n.\r\n223 0 <next>\r\n".to_vec()]).await;
        let request = crate::protocol::RequestContext::parse(b"ARTICLE <test@example>\r\n")
            .expect("valid request");
        let mut writer = FailingWriter;

        let err = write_response(
            &request,
            io_buffer,
            &mut conn,
            &mut writer,
            &pool,
            crate::types::BackendId::from_index(1),
        )
        .await;

        assert!(matches!(
            err,
            Err(ResponseTransferError::ClientDisconnect(_))
        ));
        assert_eq!(conn.pending_bytes_len(), b"223 0 <next>\r\n".len());
    }

    #[test]
    fn backend_response_order_releases_deferred_reply_after_tracked_reply() {
        let request = crate::protocol::RequestContext::parse(b"DATE\r\n").expect("valid request");
        let mut order = BackendResponseOrder::default();
        order.push_request(request.kind());
        order.push_deferred_reply(b"205 Goodbye\r\n");

        assert!(order.has_pending_backend_replies());
        assert!(order.has_deferred_replies());
        assert!(order.should_drain_backend_replies());

        let writes = order.client_writes_for_backend_read(b"111 20260520120000\r\n");

        assert_eq!(writes.len(), 2);
        assert_eq!(writes[0].as_bytes(), b"111 20260520120000\r\n");
        assert_eq!(writes[1].as_bytes(), b"205 Goodbye\r\n");
        assert!(!order.has_pending_backend_replies());
        assert!(!order.has_deferred_replies());
    }

    #[test]
    fn xhdr_221_response_completes_when_fragmented_before_deferred_reply() {
        let request = crate::protocol::RequestContext::parse(b"XHDR Subject 1-10\r\n")
            .expect("valid request");
        let mut order = BackendResponseOrder::default();
        order.push_request(request.kind());
        order.push_deferred_reply(b"205 Goodbye\r\n");

        let first = order.client_writes_for_backend_read(b"221 1 Subject\r\nvalue\r\n");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].as_bytes(), b"221 1 Subject\r\nvalue\r\n");

        let second = order.client_writes_for_backend_read(b".\r\n");
        assert_eq!(second.len(), 2);
        assert_eq!(second[0].as_bytes(), b".\r\n");
        assert_eq!(second[1].as_bytes(), b"205 Goodbye\r\n");
        assert!(!order.has_pending_backend_replies());
        assert!(!order.has_deferred_replies());
    }

    #[test]
    fn backend_response_order_keeps_common_writes_inline_and_borrowed() {
        let request = crate::protocol::RequestContext::parse(b"DATE\r\n").expect("valid request");
        let mut order = BackendResponseOrder::default();
        order.push_request(request.kind());
        order.push_deferred_reply(b"205 Goodbye\r\n");

        let writes = order.client_writes_for_backend_read(b"111 20260520120000\r\n");

        assert!(
            !writes.spilled(),
            "normal ordered backend reads should not allocate a heap writes vec"
        );
        assert!(matches!(
            writes[0],
            OrderedClientWrite::Backend {
                completed: true,
                ..
            }
        ));
        assert!(matches!(writes[1], OrderedClientWrite::Local(_)));
        assert_eq!(writes[0].as_bytes(), b"111 20260520120000\r\n");
        assert_eq!(writes[1].as_bytes(), b"205 Goodbye\r\n");
    }

    #[test]
    fn backend_response_order_preserves_backend_byte_sum_with_interleaved_local_replies() {
        let article = crate::protocol::RequestContext::parse(b"ARTICLE <a@test>\r\n").unwrap();
        let date = crate::protocol::RequestContext::parse(b"DATE\r\n").unwrap();
        let mut order = BackendResponseOrder::default();

        // Pre-existing ready deferred reply before any backend bytes arrive, plus
        // deferred 281 and 205 interleaved between pipelined backend replies.
        order.push_deferred_reply(b"200 Ready\r\n");
        order.push_request(article.kind());
        order.push_deferred_reply(b"281 Authentication accepted\r\n");
        order.push_request(date.kind());
        order.push_deferred_reply(b"205 Goodbye\r\n");

        let backend_read = b"220 0 <a@test>\r\nbody\r\n.\r\n111 20260520120000\r\n";
        let writes = order.client_writes_for_backend_read(backend_read);

        assert_eq!(
            writes.as_slice(),
            [
                OrderedClientWrite::Local(b"200 Ready\r\n"),
                OrderedClientWrite::Backend {
                    bytes: b"220 0 <a@test>\r\nbody\r\n.\r\n",
                    completed: true,
                },
                OrderedClientWrite::Local(b"281 Authentication accepted\r\n"),
                OrderedClientWrite::Backend {
                    bytes: b"111 20260520120000\r\n",
                    completed: true,
                },
                OrderedClientWrite::Local(b"205 Goodbye\r\n"),
            ]
        );

        let backend_bytes: Vec<u8> = writes
            .iter()
            .filter_map(|write| match write {
                OrderedClientWrite::Backend { bytes, .. } => Some(*bytes),
                OrderedClientWrite::Local(_) => None,
            })
            .flatten()
            .copied()
            .collect();
        assert_eq!(backend_bytes, backend_read);
    }

    #[test]
    fn backend_response_order_marks_partial_chunks_incomplete_until_terminator() {
        let article = crate::protocol::RequestContext::parse(b"ARTICLE <a@test>\r\n").unwrap();
        let mut order = BackendResponseOrder::default();
        order.push_request(article.kind());

        let first = b"220 0 <a@test>\r\nfirst chunk\r\n";
        let first_writes = order.client_writes_for_backend_read(first);
        assert_eq!(
            first_writes.as_slice(),
            [OrderedClientWrite::Backend {
                bytes: first,
                completed: false,
            }]
        );

        let second = b"second chunk\r\n.\r\n";
        let second_writes = order.client_writes_for_backend_read(second);
        assert_eq!(
            second_writes.as_slice(),
            [OrderedClientWrite::Backend {
                bytes: second,
                completed: true,
            }]
        );
    }

    #[test]
    fn backend_response_order_splits_packed_multiline_and_single_line_replies() {
        let help = crate::protocol::RequestContext::parse(b"HELP\r\n").expect("valid request");
        let date = crate::protocol::RequestContext::parse(b"DATE\r\n").expect("valid request");
        let mut order = BackendResponseOrder::default();
        order.push_request(help.kind());
        order.push_request(date.kind());

        let backend_read = b"100 Help follows\r\nfirst line\r\n.\r\n111 20260520120000\r\n";
        let writes = order.client_writes_for_backend_read(backend_read);

        assert_eq!(writes.len(), 2);
        assert_eq!(
            writes[0].as_bytes(),
            b"100 Help follows\r\nfirst line\r\n.\r\n"
        );
        assert_eq!(writes[1].as_bytes(), b"111 20260520120000\r\n");
        assert!(!order.has_pending_backend_replies());
    }

    fn for_each_critical_byte_sequence(max_len: usize, f: &mut impl FnMut(&[u8])) {
        let mut data = Vec::with_capacity(max_len);
        f(&data);

        fn recurse(data: &mut Vec<u8>, max_len: usize, f: &mut impl FnMut(&[u8])) {
            if data.len() == max_len {
                return;
            }

            for byte in EXHAUSTIVE_BYTES {
                data.push(byte);
                f(data);
                recurse(data, max_len, f);
                data.pop();
            }
        }

        recurse(&mut data, max_len, f);
    }

    fn run_streaming_detection(data: &[u8], boundary_mask: u32) -> Option<usize> {
        if data.is_empty() {
            return None;
        }

        let mut framer = MultilineFramer::default();
        let mut chunk_start = 0usize;

        for idx in 0..data.len() {
            let is_last = idx + 1 == data.len();
            let split_after = !is_last && ((boundary_mask >> idx) & 1) == 1;
            if !is_last && !split_after {
                continue;
            }

            let chunk_end = idx + 1;
            if let Some(pos) = framer.advance_to_next_terminator_end(&data[chunk_start..chunk_end])
            {
                return Some(chunk_start + pos);
            }
            chunk_start = chunk_end;
        }

        None
    }

    #[test]
    fn production_callers_do_not_reintroduce_raw_boundary_scanners() {
        const FORBIDDEN: &[&str] = &[
            "find_terminator",
            "next_terminator",
            "advance_to_next",
            "complete_multiline_payload",
            "payload_without_multiline",
            "chunked_multiline_payload",
            "MultilineChunkSplit",
            "CompleteMultiline",
            "PackedPendingBytesPolicy",
            "TERMINATOR_TAIL_SIZE",
            "terminator_ends",
            "write_multiline_from",
            "extend_isolated_multiline_capture",
            "observe_isolated_multiline_chunk",
            "push_isolated_multiline_buffer",
            "push_multiline_from_buffer",
            "push_multiline_from_shared",
            "MultilineFramer",
            "PendingRequestFramer",
            "FramedBackendBytes",
            "frame_backend_bytes",
            "observe_backend_bytes",
            "response_framer",
            "cached_response_end",
            "framed_payload_body",
            "chunked_framed_payload_end",
            "cached_payload_completion",
            "cache_payload_body",
            "cached_response_completion_len",
            "cache_payload_body_len",
            "parse_payload_chunked_response",
            "from_chunked_ingest_with_tier",
            "chunked_status_line_end",
            "chunked_cache_payload_body_end",
            "payload_for_chunked_status",
            "find_sequence_in_chunked_range",
            "copy_chunked_range",
            "PrefetchedMultiline",
            "PrefetchedResponse",
            "from_prefetched",
            "response_buffer",
            "response_transfer::CAPABILITIES",
            "response_transfer::cached_response_completion",
            "response_transfer::complete_response_body",
            "single_line_response_bytes",
            "complete_single_line_response_bytes",
            "backend_response_bytes",
            "ResponseCapture::",
            "IsolatedMultilineResponse",
            "BackendReplyTracker",
            "BackendReplyBytes",
            "OrderedResponse",
            "capture_prefetched_multiline_source",
            "stash_leftover",
            "pop_leftover",
            "push_front_leftover",
            "has_leftover",
            "leftover_len",
            "clear_leftover",
            "packed_suffix",
            "PackedSuffix",
            "suffix_range",
            "record_packed_suffix",
            "read_ahead",
            "ReadAhead",
            "stash_read_ahead",
            "pop_read_ahead",
            "push_front_read_ahead",
            "record_read_ahead",
        ];

        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let framing_file = src_dir.join("session").join("multiline_framing.rs");
        let mut stack = vec![src_dir];
        let mut violations = Vec::new();

        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read src directory") {
                let entry = entry.expect("read src entry");
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path == framing_file
                    || path.extension().and_then(|ext| ext.to_str()) != Some("rs")
                {
                    continue;
                }

                let content = std::fs::read_to_string(&path).expect("read Rust source");
                for forbidden in FORBIDDEN {
                    if content.contains(forbidden) {
                        violations.push(format!("{} contains {forbidden}", path.display()));
                    }
                }
            }
        }

        assert!(
            violations.is_empty(),
            "raw multiline boundary scanner shapes escaped multiline_framing.rs:\n{}",
            violations.join("\n")
        );
    }

    #[test]
    fn update_preserves_rolling_tail() {
        let mut framer = MultilineFramer::default();
        framer.update(b"\r\n");
        assert_eq!(&framer.data, b"\0\0\r\n");

        framer.update(b".");
        assert_eq!(&framer.data, b"\0\r\n.");

        framer.update(b"\r\n");
        assert_eq!(&framer.data, b"\n.\r\n");
    }

    #[test]
    fn update_ignores_empty_chunks() {
        let mut framer = MultilineFramer::default();
        framer.update(b"initial");
        let snapshot = framer.data;
        framer.update(b"");
        assert_eq!(framer.data, snapshot);
    }

    #[test]
    fn response_tally_is_empty_only_when_all_counters_are_zero() {
        for mask in 0..32u64 {
            let tally = ResponseTally {
                articles: mask & 1,
                article_bytes: mask & 2,
                article_missing: mask & 4,
                errors_4xx: mask & 8,
                errors_5xx: mask & 16,
            };
            assert_eq!(tally.is_empty(), mask == 0);
        }
    }

    #[test]
    fn spanning_offsets_cover_all_split_points() {
        for split in 0..=TERMINATOR.len() {
            let (tail, current) = TERMINATOR.split_at(split);
            let crosses = !tail.is_empty() && !current.is_empty();
            let mut framer = MultilineFramer::default();
            framer.update(tail);
            assert_eq!(
                framer.find_spanning_terminator(current),
                crosses.then_some(current.len())
            );
        }
        let splits = [
            (b"\r".as_slice(), b"\n.\r\n".as_slice(), 4),
            (b"\r\n".as_slice(), b".\r\n".as_slice(), 3),
            (b"\r\n.".as_slice(), b"\r\n".as_slice(), 2),
            (b"\r\n.\r".as_slice(), b"\n".as_slice(), 1),
        ];

        for (tail, chunk, expected) in splits {
            let mut framer = MultilineFramer::default();
            framer.update(tail);
            assert_eq!(framer.find_spanning_terminator(chunk), Some(expected));
            assert_eq!(framer.next_terminator_end(chunk), Some(expected));
        }
    }

    #[test]
    fn spanning_overlapping_terminator_returns_earliest_offset() {
        let mut framer = MultilineFramer::default();
        framer.update(b"\r\n.\r");
        // Both offset 1 (\n) and offset 4 (\n.\r\n) match; earliest touching offset is 1.
        assert_eq!(framer.find_spanning_terminator(b"\n.\r\n"), Some(1));
        assert_eq!(framer.next_terminator_end(b"\n.\r\n"), Some(1));
        assert_eq!(
            framer.split_chunk(b"\n.\r\n", PackedPendingBytesPolicy::Reject),
            Err(FramingError::UnexpectedTrailingResponseBytes)
        );
    }

    #[test]
    fn packed_overlapping_terminators_preserve_the_first_boundary() {
        let first = b"220 0\r\n.\r\n";
        let wire = b"220 0\r\n.\r\n.\r\n.\r\n223 0 <next>\r\n";
        for split in 0..first.len() {
            let mut framer = MultilineFramer::default();
            let policy = PackedPendingBytesPolicy::Allow;
            assert_eq!(
                framer.split_chunk(&wire[..split], policy),
                Ok(ChunkProgress::Incomplete)
            );
            assert_eq!(
                framer.split_chunk(&wire[split..], policy),
                Ok(ChunkProgress::Complete(CompleteChunk {
                    consumed: ChunkConsumed(first.len() - split),
                }))
            );
        }
    }

    #[test]
    fn session_loop_state_pipelined_handles_overlapping_terminator_splits() {
        let stream = b"220 0 <a@test>\r\nbody\r\n.\r\n.\r\n111 20260520120000\r\n";
        let run_stream = |splits: &[usize]| -> Vec<Vec<u8>> {
            let mut state = crate::session::state::SessionLoopState::new(false);
            state.mark_backend_request_sent(crate::protocol::RequestKind::Article);
            state.mark_backend_request_sent(crate::protocol::RequestKind::Date);

            let mut completed_replies = Vec::new();
            let mut current = Vec::new();
            let mut offset = 0usize;
            for &end in splits {
                let chunk = &stream[offset..end];
                for write in state.client_writes_for_backend_read(chunk) {
                    if let OrderedClientWrite::Backend { bytes, completed } = write {
                        current.extend_from_slice(bytes);
                        if completed {
                            completed_replies.push(std::mem::take(&mut current));
                        }
                    }
                }
                offset = end;
            }
            if !current.is_empty() {
                completed_replies.push(current);
            }
            completed_replies
        };

        let whole = run_stream(&[stream.len()]);
        assert_eq!(whole[0], b"220 0 <a@test>\r\nbody\r\n.\r\n");
        let one_byte_splits: Vec<usize> = (1..=stream.len()).collect();
        assert_eq!(run_stream(&one_byte_splits), whole);

        for cut in 1..stream.len() {
            assert_eq!(run_stream(&[cut, stream.len()]), whole, "cut={cut}");
        }
    }

    proptest::proptest! {
        #[test]
        fn partition_independent_earliest_terminator_under_reject_and_reply_tracker(
            body in proptest::collection::vec(
                proptest::prop_oneof![
                    proptest::strategy::Just(b'\r'),
                    proptest::strategy::Just(b'\n'),
                    proptest::strategy::Just(b'.'),
                    proptest::strategy::Just(b'x'),
                ],
                0..48
            ),
            split_positions in proptest::collection::vec(1usize..64, 1..24),
        ) {
            let mut full_payload = b"220 0 <prop@test>\r\n".to_vec();
            full_payload.extend_from_slice(&body);
            full_payload.extend_from_slice(b"\r\n.\r\n");

            let expected_end = TERMINATOR_FINDER
                .find(&full_payload)
                .map(|start| start + TERMINATOR.len())
                .expect("payload ends with terminator");

            // 1. PackedPendingBytesPolicy::Reject across whole, 1-byte, and random partitions.
            let run_reject = |cuts: &[usize]| -> usize {
                let mut framer = MultilineFramer::default();
                let mut start = 0usize;
                for &end in cuts {
                    let end = end.min(full_payload.len());
                    if end <= start {
                        continue;
                    }
                    match framer.split_chunk(&full_payload[start..end], PackedPendingBytesPolicy::Reject) {
                        Ok(ChunkProgress::Complete(c)) => return start + c.consumed.0,
                        Err(FramingError::UnexpectedTrailingResponseBytes) => {
                            return start + framer
                                .next_terminator_end(&full_payload[start..end])
                                .expect("Reject only triggers on a found terminator");
                        }
                        Ok(ChunkProgress::Incomplete) => start = end,
                        Err(err) => panic!("unexpected framing error: {err:?}"),
                    }
                }
                panic!("stream never terminated")
            };

            let whole_cuts = [full_payload.len()];
            let one_byte_cuts: Vec<usize> = (1..=full_payload.len()).collect();
            let mut random_cuts: Vec<usize> = split_positions
                .iter()
                .map(|p| *p % full_payload.len())
                .filter(|&p| p > 0)
                .collect();
            random_cuts.sort_unstable();
            random_cuts.dedup();
            random_cuts.push(full_payload.len());

            proptest::prop_assert_eq!(run_reject(&whole_cuts), expected_end);
            proptest::prop_assert_eq!(run_reject(&one_byte_cuts), expected_end);
            proptest::prop_assert_eq!(run_reject(&random_cuts), expected_end);

            // 2. BackendResponseOrder / SessionLoopState matches whole-stream reply boundary across all cuts.
            let run_tracker = |cuts: &[usize]| -> Vec<u8> {
                let mut state = crate::session::state::SessionLoopState::new(false);
                state.mark_backend_request_sent(crate::protocol::RequestKind::Article);
                let mut first_reply = Vec::new();
                let mut start = 0usize;
                for &end in cuts {
                    let end = end.min(full_payload.len());
                    if end <= start {
                        continue;
                    }
                    for write in state.client_writes_for_backend_read(&full_payload[start..end]) {
                        if let OrderedClientWrite::Backend { bytes, completed } = write {
                            first_reply.extend_from_slice(bytes);
                            if completed {
                                return first_reply;
                            }
                        }
                    }
                    start = end;
                }
                panic!("reply tracker never completed")
            };

            proptest::prop_assert_eq!(run_tracker(&whole_cuts), &full_payload[..expected_end]);
            proptest::prop_assert_eq!(run_tracker(&one_byte_cuts), &full_payload[..expected_end]);
            proptest::prop_assert_eq!(run_tracker(&random_cuts), &full_payload[..expected_end]);
        }
    }

    #[test]
    fn parse_backend_capabilities_extensions_matches_exact_tokens_case_insensitively() {
        assert_eq!(
            parse_backend_capabilities_extensions(
                b"101 Capability list:\r\nVERSION 2\r\nover\r\nHdr\r\n.\r\n"
            ),
            Some((true, true))
        );
        assert_eq!(
            parse_backend_capabilities_extensions(
                b"101 Capability list:\r\nVERSION 2\r\nXOVER\r\nOVERVIEW\r\nOVER MSGID\r\nHDR2\r\nMYHDR\r\n.\r\n"
            ),
            Some((true, false))
        );
        assert_eq!(
            parse_backend_capabilities_extensions(b"101 Capability list:\r\n.\r\n"),
            Some((false, false))
        );
        assert_eq!(
            parse_backend_capabilities_extensions(b"200 OK\r\nOVER\r\nHDR\r\n.\r\n"),
            None
        );
        assert_eq!(
            parse_backend_capabilities_extensions(b"101 Capability list:\r\nOVER\r\n"),
            None
        );
    }

    #[tokio::test]
    async fn read_backend_capabilities_reply_classifies_split_permanent_and_transient_replies() {
        struct ChunkedCapsReader<'a>(std::collections::VecDeque<&'a [u8]>);

        impl<'a> ChunkedCapsReader<'a> {
            fn new(chunks: Vec<&'a [u8]>) -> Self {
                Self(chunks.into())
            }
        }

        impl tokio::io::AsyncRead for ChunkedCapsReader<'_> {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if let Some(chunk) = self.0.pop_front() {
                    let len = chunk.len().min(buf.remaining());
                    buf.put_slice(&chunk[..len]);
                    if len < chunk.len() {
                        self.0.push_front(&chunk[len..]);
                    }
                }
                std::task::Poll::Ready(Ok(()))
            }
        }

        let pool = crate::pool::BufferPool::new(BufferSize::try_new(4096).unwrap(), 8);

        // Split 101 multiline reply including split terminator `\r\n.\r` + `\n`.
        let mut split_101 =
            ChunkedCapsReader::new(vec![b"101 Cap", b"ability list:\r\nOVER\r\n.\r", b"\n"]);
        assert_eq!(
            read_backend_capabilities_reply(&mut split_101, &pool)
                .await
                .unwrap(),
            BackendCapabilitiesProbeOutcome::Definitive {
                over: true,
                hdr: false,
            }
        );

        // Empty 101 capability list.
        let mut empty_101 = ChunkedCapsReader::new(vec![b"101 Capability list:\r\n.\r\n"]);
        assert_eq!(
            read_backend_capabilities_reply(&mut empty_101, &pool)
                .await
                .unwrap(),
            BackendCapabilitiesProbeOutcome::Definitive {
                over: false,
                hdr: false,
            }
        );

        // Permanent rejections (500/501/503) are definitive unsupported.
        for reply in [
            b"500 Unknown command\r\n".as_slice(),
            b"501 Syntax error\r\n".as_slice(),
            b"503 Not supported\r\n".as_slice(),
        ] {
            let mut stream = ChunkedCapsReader::new(vec![reply]);
            assert_eq!(
                read_backend_capabilities_reply(&mut stream, &pool)
                    .await
                    .unwrap(),
                BackendCapabilitiesProbeOutcome::Definitive {
                    over: false,
                    hdr: false,
                }
            );
        }

        // Unexpected/transient single-line replies must not be cached permanently.
        for reply in [
            b"200 OK\r\n".as_slice(),
            b"403 Temporary failure\r\n".as_slice(),
        ] {
            let mut stream = ChunkedCapsReader::new(vec![reply]);
            assert_eq!(
                read_backend_capabilities_reply(&mut stream, &pool)
                    .await
                    .unwrap(),
                BackendCapabilitiesProbeOutcome::Transient
            );
        }

        // Session-fatal replies must error with typed StatusCode so callers retire the connection.
        for (reply, expected_code) in [
            (b"400 Bye\r\n".as_slice(), 400),
            (b"480 Authentication required\r\n".as_slice(), 480),
            (b"502 Permission denied\r\n".as_slice(), 502),
        ] {
            let mut stream = ChunkedCapsReader::new(vec![reply]);
            let err = read_backend_capabilities_reply(&mut stream, &pool)
                .await
                .expect_err("expected error for session-fatal reply");
            let fatal = err
                .chain()
                .find_map(|cause| {
                    cause.downcast_ref::<crate::session::session_error::SessionFatalStatusError>()
                })
                .expect("expected SessionFatalStatusError in error chain");
            assert_eq!(fatal.status.as_u16(), expected_code);
        }

        // Trailing packed bytes must be rejected.
        let mut packed =
            ChunkedCapsReader::new(vec![b"101 Capability list:\r\n.\r\n200 extra\r\n"]);
        assert!(
            read_backend_capabilities_reply(&mut packed, &pool)
                .await
                .is_err()
        );

        let mut packed_non_101 = ChunkedCapsReader::new(vec![b"200 OK\r\n205 Bye\r\n"]);
        assert!(
            read_backend_capabilities_reply(&mut packed_non_101, &pool)
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn status_line_deadline_captures_clamped_timeout() {
        let clamped = std::time::Duration::from_millis(750);
        let mut deadline =
            StatusLineDeadline::from_now_within(Some(tokio::time::Instant::now() + clamped));
        assert!(deadline.is_limited_by_outer_deadline());
        assert_eq!(deadline.effective_timeout(), clamped);
        let _ = deadline.resolve();
        assert_eq!(deadline.effective_timeout(), clamped);

        let err = StatusLineTimeout {
            buffered_bytes: 14,
            timeout: deadline.effective_timeout(),
        };
        assert!(err.to_string().contains("750ms"));
        assert!(err.to_string().contains("14 bytes buffered"));
    }

    #[test]
    fn spanning_offset_handles_large_chunk() {
        let mut framer = MultilineFramer::default();
        framer.update(b"text\r\n");

        let mut chunk = b".\r\n".to_vec();
        chunk.extend(vec![b'X'; 8000]);

        assert_eq!(framer.next_terminator_end(&chunk), Some(3));
    }

    #[test]
    fn advance_to_next_terminator_end_updates_only_on_miss() {
        let mut framer = MultilineFramer::default();
        assert_eq!(
            framer.advance_to_next_terminator_end(b"body line\r\n"),
            None
        );
        assert_eq!(&framer.data, b"ne\r\n");

        let snapshot = framer.data;
        assert_eq!(framer.advance_to_next_terminator_end(b".\r\n"), Some(3));
        assert_eq!(framer.data, snapshot);
    }

    #[test]
    fn split_chunk_returns_complete_response_without_suffix() {
        let mut framer = MultilineFramer::default();

        let split = framer.split_chunk(
            b"220 article\r\nbody\r\n.\r\n",
            PackedPendingBytesPolicy::Reject,
        );

        assert_eq!(
            split,
            Ok(ChunkProgress::Complete(CompleteChunk {
                consumed: ChunkConsumed(b"220 article\r\nbody\r\n.\r\n".len()),
            }))
        );
    }

    #[test]
    fn split_chunk_returns_complete_response_with_allowed_suffix() {
        let mut framer = MultilineFramer::default();
        let chunk = b"220 article\r\nbody\r\n.\r\n223 0 <next>\r\n";

        let split = framer.split_chunk(chunk, PackedPendingBytesPolicy::Allow);

        assert_eq!(
            split,
            Ok(ChunkProgress::Complete(CompleteChunk {
                consumed: ChunkConsumed(b"220 article\r\nbody\r\n.\r\n".len()),
            }))
        );
    }

    #[test]
    fn split_chunk_rejects_packed_pending_bytes_when_forbidden() {
        let mut framer = MultilineFramer::default();
        let chunk = b"220 article\r\nbody\r\n.\r\n223 0 <next>\r\n";

        let split = framer.split_chunk(chunk, PackedPendingBytesPolicy::Reject);

        assert_eq!(split, Err(FramingError::UnexpectedTrailingResponseBytes));
    }

    #[test]
    fn status_limits_apply_before_selecting_a_forwarding_path() {
        let request = crate::protocol::RequestContext::parse(b"BODY <a@test>\r\n").unwrap();
        let mut line = b"222 ".to_vec();
        line.resize(510, b'x');
        line.extend_from_slice(b"\r\n");
        assert!(ResponseFrame::parse_bytes(&request, &line).is_ok());
        line.insert(5, b'x');
        for invalid in [&line[..], &line[..512], b"222 x\ry\r\n", b"222 x\0y\r\n"] {
            assert!(matches!(
                ResponseFrame::parse_bytes(&request, invalid),
                Err(ResponseReadError::Invalid)
            ));
        }
    }

    proptest::proptest! {
        // Guards against terminator demotion: under Allow, the first dot-only
        // line terminates response 1 regardless of whether the next pipelined
        // reply is valid, malformed, or split at arbitrary TCP boundaries.
        #[test]
        fn prop_first_body_is_independent_of_next_reply_and_read_split(
            body_lines in proptest::collection::vec(
                proptest::prop_oneof![
                    proptest::strategy::Just(b"..".to_vec()),
                    proptest::strategy::Just(b"..dot".to_vec()),
                    proptest::strategy::Just(b"body A".to_vec()),
                    proptest::strategy::Just(Vec::new()),
                ],
                0..=5,
            ),
            next in proptest::prop_oneof![
                proptest::strategy::Just(b"222 0 <b@test>\r\nbody B\r\n.\r\n".to_vec()),
                proptest::strategy::Just(b"222\t0 <b@test>\r\nbody B\r\n.\r\n".to_vec()),
                proptest::strategy::Just(b"bad status\r\n222 0 <c@test>\r\nbody C\r\n.\r\n".to_vec()),
                proptest::strategy::Just(b"400 unavailable\r\n".to_vec()),
                proptest::collection::vec(proptest::prelude::any::<u8>(), 1..32),
            ],
            split_positions in proptest::collection::vec(0usize..128, 1..8),
        ) {
            let mut first = b"222 0 <a@test>\r\n".to_vec();
            for line in body_lines {
                first.extend_from_slice(&line);
                first.extend_from_slice(b"\r\n");
            }
            first.extend_from_slice(b".\r\n");
            let wire = [first.as_slice(), next.as_slice()].concat();
            let mut cuts: Vec<usize> = split_positions
                .into_iter()
                .map(|p| p % (wire.len() + 1))
                .collect();
            cuts.sort_unstable();
            cuts.dedup();
            cuts.push(wire.len());

            let mut framer = MultilineFramer::default();
            let mut start = 0usize;
            let mut total = 0usize;
            for end in cuts {
                if end <= start {
                    continue;
                }
                match framer
                    .split_chunk(&wire[start..end], PackedPendingBytesPolicy::Allow)
                    .unwrap()
                {
                    ChunkProgress::Complete(done) => {
                        total += done.consumed.0;
                        break;
                    }
                    ChunkProgress::Incomplete => total += end - start,
                }
                start = end;
            }
            proptest::prop_assert_eq!(total, first.len(), "next={:?}", next);
            proptest::prop_assert_eq!(&wire[total..], next.as_slice());
        }
    }

    #[test]
    fn captured_article_payload_sections_keeps_header_only_separator() {
        let payload = b"Subject: hi\r\n\r\n";
        let (headers, body) = captured_article_payload_sections(payload).unwrap();
        assert_eq!(&payload[headers], b"Subject: hi\r\n");
        assert!(body.is_empty());
    }

    #[test]
    fn captured_article_payload_sections_splits_at_first_separator() {
        let payload = b"Subject: hi\r\n\r\n\r\nbody\r\n";
        let (headers, body) = captured_article_payload_sections(payload).unwrap();
        assert_eq!(&payload[headers], b"Subject: hi\r\n");
        assert_eq!(&payload[body], b"\r\nbody\r\n");
    }

    #[test]
    fn captured_article_payload_sections_keeps_headerless_blank_line() {
        let payload = b"\r\nbody\r\n";
        let (headers, body) = captured_article_payload_sections(payload).unwrap();
        assert!(headers.is_empty());
        assert_eq!(&payload[body], b"body\r\n");
    }

    #[test]
    fn captured_article_payload_sections_rejects_separator_less_content() {
        assert!(captured_article_payload_sections(b"").is_none());
        assert!(captured_article_payload_sections(b"Subject: hi\r\n").is_none());
        assert!(captured_article_payload_sections(b"not-a-header\r\n").is_none());
    }

    #[test]
    fn trim_captured_head_trailing_blank_lines_strips_every_separator() {
        assert_eq!(
            trim_captured_head_trailing_blank_line(b"Subject: hi\r\n\r\n"),
            b"Subject: hi\r\n"
        );
        assert_eq!(
            trim_captured_head_trailing_blank_line(b"Subject: hi\r\n\r\n\r\n"),
            b"Subject: hi\r\n"
        );
        assert_eq!(
            trim_captured_head_trailing_blank_line(b"Subject: hi\r\n"),
            b"Subject: hi\r\n"
        );
        assert_eq!(trim_captured_head_trailing_blank_line(b"\r\n"), b"");
        assert_eq!(trim_captured_head_trailing_blank_line(b"\r\n\r\n"), b"");
        assert_eq!(trim_captured_head_trailing_blank_line(b"\r\n\r\n\r\n"), b"");
        assert_eq!(
            trim_captured_head_trailing_blank_line(b"\r\nnot-a-header\r\n"),
            b""
        );
        assert_eq!(
            trim_captured_head_trailing_blank_line(b"Subject: hi\r\n\r\nignored\r\n"),
            b"Subject: hi\r\n"
        );
        assert_eq!(trim_captured_head_trailing_blank_line(b""), b"");
    }

    #[test]
    fn borrowed_nonzero_article_number_span_requires_ascii_space_delimiters() {
        assert_eq!(
            borrowed_nonzero_article_number_span(b"220 42 <a@b>\r\n"),
            Some(4..6)
        );
        assert_eq!(
            borrowed_nonzero_article_number_span(b"220  42 <a@b>\r\n"),
            Some(5..7)
        );
        assert_eq!(
            borrowed_nonzero_article_number_span(b"220\t42 <a@b>\r\n"),
            None
        );
        assert_eq!(
            borrowed_nonzero_article_number_span(b"220 42\t<a@b>\r\n"),
            None
        );
        assert_eq!(borrowed_nonzero_article_number_span(b"220 123\r\n"), None);
        assert_eq!(borrowed_nonzero_article_number_span(b"220 123\n"), None);
        assert_eq!(
            borrowed_nonzero_article_number_span(b"220 0 <a@b>\r\n"),
            None
        );
    }

    #[test]
    fn split_chunk_returns_complete_response_for_spanning_terminator() {
        let mut framer = MultilineFramer::default();
        let _ = framer.split_chunk(b"220 article\r\nbody\r\n", PackedPendingBytesPolicy::Reject);

        let split = framer.split_chunk(b".\r\n", PackedPendingBytesPolicy::Reject);

        assert_eq!(
            split,
            Ok(ChunkProgress::Complete(CompleteChunk {
                consumed: ChunkConsumed(b".\r\n".len()),
            }))
        );
    }

    #[test]
    fn incremental_framer_matches_rescan_for_every_two_push_split() {
        let response = b"220 article\r\nbody line\r\n.\r\n";
        let expected = response.len();

        for split in 0..=response.len() {
            let mut framer = MultilineFramer::default();
            let first = framer
                .split_chunk(&response[..split], PackedPendingBytesPolicy::Allow)
                .expect("first push should not reject a valid response");
            let actual = match first {
                ChunkProgress::Complete(complete) => Some(complete.consumed.0),
                ChunkProgress::Incomplete => framer
                    .split_chunk(&response[split..], PackedPendingBytesPolicy::Allow)
                    .ok()
                    .and_then(|result| match result {
                        ChunkProgress::Complete(complete) => Some(split + complete.consumed.0),
                        ChunkProgress::Incomplete => None,
                    }),
            };

            assert_eq!(actual, Some(expected), "split={split}");

            let mut stateless = MultilineFramer::default();
            let rescanned_end = stateless
                .split_chunk(response, PackedPendingBytesPolicy::Allow)
                .expect("rescan should accept a valid response");
            let ChunkProgress::Complete(rescanned) = rescanned_end else {
                panic!("rescan did not complete for split={split}");
            };
            assert_eq!(actual, Some(rescanned.consumed.0), "split={split}");
        }
    }

    #[test]
    fn backend_reply_tracker_consumes_invalid_status_line() {
        let mut tracker = BackendResponseOrder::default();
        tracker.push_request(crate::protocol::RequestKind::Article);

        let output = tracker.client_writes_for_backend_read(b"not-a-status\r\n");

        assert_eq!(
            output.as_slice(),
            &[OrderedClientWrite::Backend {
                bytes: b"not-a-status\r\n",
                completed: true
            }]
        );
        assert!(tracker.pending.is_empty());
    }

    #[test]
    fn complete_multiline_payload_body_returns_content_without_dot_terminator() {
        assert_eq!(complete_multiline_payload_body(b".\r\n"), Some(&b""[..]));
        assert_eq!(
            complete_multiline_payload_body(b"body\r\n.\r\n"),
            Some(&b"body\r\n"[..])
        );
        assert_eq!(complete_multiline_payload_body(b"body\r\n.\r\nextra"), None);
    }

    #[test]
    fn complete_multiline_payload_split_returns_body_and_terminator_ranges() {
        let payload = b"body\r\n.\r\n";

        let split = complete_multiline_payload_split(payload).expect("complete payload");

        assert_eq!(&payload[split.body()], b"body\r\n");
        assert_eq!(&payload[split.terminator()], b".\r\n");
    }

    #[test]
    fn find_terminator_end_finds_first_complete_terminator() {
        let data = b"222 1 <a@b>\r\nbody-1\r\n.\r\n222 2 <c@d>\r\nbody-2\r\n.\r\n";
        let end = find_terminator_end(data).expect("first terminator should be found");

        assert_eq!(end, b"222 1 <a@b>\r\nbody-1\r\n.\r\n".len());
        assert_eq!(&data[end - 5..end], TERMINATOR);
        assert!(end < data.len());
    }

    #[test]
    fn find_terminator_end_must_not_prefer_buffer_suffix() {
        const BUFFER_LEN: usize = 4096;
        let first_terminator_start = (BUFFER_LEN - TERMINATOR.len()) / 2;
        let suffix_terminator_start = BUFFER_LEN - TERMINATOR.len();
        let mut data = vec![b'x'; BUFFER_LEN];

        data[first_terminator_start..first_terminator_start + TERMINATOR.len()]
            .copy_from_slice(TERMINATOR);
        data[suffix_terminator_start..].copy_from_slice(TERMINATOR);

        assert_eq!(
            find_terminator_end(&data),
            Some(first_terminator_start + TERMINATOR.len()),
            "terminator detection must scan for the first terminator, not only check the end of the read buffer"
        );
        assert_ne!(
            find_terminator_end(&data),
            Some(BUFFER_LEN),
            "a suffix-only check would incorrectly return the terminator at the end of the buffer"
        );
    }

    #[test]
    fn find_terminator_end_rejects_false_positives() {
        assert_eq!(find_terminator_end(b""), None);
        assert_eq!(find_terminator_end(b"line\r\n."), None);
        assert_eq!(find_terminator_end(b"data with \r\n but no dot"), None);
    }

    #[test]
    fn exhaustive_single_chunk_detection_matches_reference() {
        for_each_critical_byte_sequence(8, &mut |data| {
            let expected =
                memchr::memmem::find(data, TERMINATOR).map(|start| start + TERMINATOR.len());
            assert_eq!(
                find_terminator_end(data),
                expected,
                "single-chunk mismatch for {:?}",
                data
            );
        });
    }

    #[test]
    fn exhaustive_streaming_detection_matches_reference_for_all_chunkings() {
        for_each_critical_byte_sequence(7, &mut |data| {
            let expected =
                memchr::memmem::find(data, TERMINATOR).map(|start| start + TERMINATOR.len());
            let boundary_variants = 1u32 << data.len().saturating_sub(1);

            for boundary_mask in 0..boundary_variants {
                assert_eq!(
                    run_streaming_detection(data, boundary_mask),
                    expected,
                    "streaming mismatch for {:?} with boundary mask {:b}",
                    data,
                    boundary_mask
                );
            }
        });
    }

    #[tokio::test]
    async fn borrowed_article_number_is_normalized_to_zero_for_message_id_requests() {
        let pool = crate::pool::BufferPool::new(BufferSize::try_new(4096).unwrap(), 4);

        for (cmd, wire, expected) in [
            (
                b"ARTICLE <a@b>\r\n".as_slice(),
                b"220 42 <a@b>\r\nSubject: test\r\n\r\nhello\r\n.\r\n".as_slice(),
                b"220 0 <a@b>\r\nSubject: test\r\n\r\nhello\r\n.\r\n".as_slice(),
            ),
            (
                b"HEAD <a@b>\r\n".as_slice(),
                b"221 98765 <a@b>\r\nSubject: test\r\n.\r\n".as_slice(),
                b"221 0 <a@b>\r\nSubject: test\r\n.\r\n".as_slice(),
            ),
            (
                b"BODY <a@b>\r\n".as_slice(),
                b"222 7 <a@b>\r\nhello\r\n.\r\n".as_slice(),
                b"222 0 <a@b>\r\nhello\r\n.\r\n".as_slice(),
            ),
            (
                b"STAT <a@b>\r\n".as_slice(),
                b"223 42 <a@b>\r\n".as_slice(),
                b"223 0 <a@b>\r\n".as_slice(),
            ),
            (
                b"ARTICLE <a@b>\r\n".as_slice(),
                b"220 0 <a@b>\r\nBody\r\n.\r\n".as_slice(),
                b"220 0 <a@b>\r\nBody\r\n.\r\n".as_slice(),
            ),
            (
                b"DATE\r\n".as_slice(),
                b"111 20260520120000\r\n".as_slice(),
                b"111 20260520120000\r\n".as_slice(),
            ),
            (
                b"ARTICLE 42\r\n".as_slice(),
                b"220 42 <a@b>\r\nBody\r\n.\r\n".as_slice(),
                b"220 42 <a@b>\r\nBody\r\n.\r\n".as_slice(),
            ),
        ] {
            let request = crate::protocol::RequestContext::parse(cmd).expect("valid request");
            let mut cursor = std::io::Cursor::new(wire);
            let mut response =
                ClassifiedResponse::read_for_test(&mut cursor, &request, pool.acquire())
                    .await
                    .expect("classified response");
            response.finalize_borrowed_stateful(&request);

            let rendered = response.single_line_bytes().unwrap_or(&response.buffer);
            assert_eq!(rendered, expected, "cmd={}", String::from_utf8_lossy(cmd));
            if let Ok(ResponseFrame::Multiline {
                status_line_end, ..
            }) = &response.frame
            {
                let first_crlf = expected
                    .windows(2)
                    .position(|w| w == b"\r\n")
                    .map(|idx| idx + 2)
                    .unwrap();
                assert_eq!(status_line_end.get(), first_crlf);
            }
        }
    }

    #[test]
    fn backend_response_order_flags_malformed_status_lines() {
        let mut valid_order = BackendResponseOrder::default();
        valid_order.push_request(crate::protocol::RequestKind::Date);
        let _ = valid_order.client_writes_for_backend_read(b"111 20260520120000\r\n");
        assert!(!valid_order.has_malformed_reply());

        let mut malformed_order = BackendResponseOrder::default();
        malformed_order.push_request(crate::protocol::RequestKind::Date);
        let _ = malformed_order.client_writes_for_backend_read(b"NOT_A_CODE\r\n");
        assert!(malformed_order.has_malformed_reply());

        let mut bad_separator = BackendResponseOrder::default();
        bad_separator.push_request(crate::protocol::RequestKind::Date);
        let _ = bad_separator.client_writes_for_backend_read(b"111garbage\r\n");
        assert!(bad_separator.has_malformed_reply());

        let mut bare_cr = BackendResponseOrder::default();
        bare_cr.push_request(crate::protocol::RequestKind::Date);
        let _ = bare_cr.client_writes_for_backend_read(b"111\rgarbage\r\n");
        assert!(bare_cr.has_malformed_reply());

        let mut tab_separator = BackendResponseOrder::default();
        tab_separator.push_request(crate::protocol::RequestKind::Date);
        let _ = tab_separator.client_writes_for_backend_read(b"111\t20260520120000\r\n");
        assert!(tab_separator.has_malformed_reply());

        let mut bare_lf = BackendResponseOrder::default();
        bare_lf.push_request(crate::protocol::RequestKind::Date);
        let _ = bare_lf.client_writes_for_backend_read(b"111 20260520120000\n");
        assert!(bare_lf.has_malformed_reply());

        let mut unsolicited = BackendResponseOrder::default();
        assert!(
            unsolicited
                .client_writes_for_backend_read(b"400 unexpected\r\n")
                .is_empty()
        );
        assert!(unsolicited.has_malformed_reply());
    }

    #[tokio::test]
    async fn borrowed_invalid_status_separator_is_rejected() {
        let pool = crate::pool::BufferPool::new(BufferSize::try_new(4096).unwrap(), 4);
        let request = crate::protocol::RequestContext::parse(b"DATE\r\n").expect("valid request");

        for wire in [
            b"111\rgarbage\r\n".as_slice(),
            b"111\t20260520120000\r\n".as_slice(),
            b"111 20260520120000\n".as_slice(),
            b"111\n".as_slice(),
        ] {
            let mut invalid = std::io::Cursor::new(wire);
            let mut response =
                ClassifiedResponse::read_for_test(&mut invalid, &request, pool.acquire())
                    .await
                    .expect("classified response");
            response.finalize_borrowed_stateful(&request);
            assert_eq!(
                response.status_code(),
                None,
                "wire={:?}",
                String::from_utf8_lossy(wire)
            );
        }

        let mut valid = std::io::Cursor::new(b"111 20260520120000\r\n".as_slice());
        let mut response = ClassifiedResponse::read_for_test(&mut valid, &request, pool.acquire())
            .await
            .expect("classified response");
        response.finalize_borrowed_stateful(&request);
        assert_eq!(response.status_code().map(|s| s.as_u16()), Some(111));
    }

    #[tokio::test]
    async fn borrowed_overlong_status_lines_are_rejected_before_normalization() {
        let pool = crate::pool::BufferPool::new(BufferSize::try_new(4096).unwrap(), 4);

        let article_request =
            crate::protocol::RequestContext::parse(b"ARTICLE <a@b>\r\n").expect("valid request");
        // Prefix "220 " (4) + suffix " <a@b>\r\n" (8) = 12 bytes, so 501 digits -> 513 octets (> 512)
        // which would shrink below 512 if normalized to "220 0 <a@b>\r\n".
        let mut overlong_article = Vec::with_capacity(530);
        overlong_article.extend_from_slice(b"220 ");
        overlong_article.extend(std::iter::repeat_n(b'9', 501));
        overlong_article.extend_from_slice(b" <a@b>\r\nBody\r\n.\r\n");

        let mut cursor = std::io::Cursor::new(overlong_article);
        let mut response =
            ClassifiedResponse::read_for_test(&mut cursor, &article_request, pool.acquire())
                .await
                .expect("classified response");
        response.finalize_borrowed_stateful(&article_request);
        assert_eq!(response.status_code(), None);
        assert!(matches!(response.frame, Err(ResponseReadError::Invalid)));

        // Exact 512-octet status line remains valid and normalizes article number to 0.
        let mut boundary_article = Vec::with_capacity(530);
        boundary_article.extend_from_slice(b"220 ");
        boundary_article.extend(std::iter::repeat_n(b'9', 500));
        boundary_article.extend_from_slice(b" <a@b>\r\nBody\r\n.\r\n");
        let mut cursor = std::io::Cursor::new(boundary_article);
        let mut response =
            ClassifiedResponse::read_for_test(&mut cursor, &article_request, pool.acquire())
                .await
                .expect("classified response");
        response.finalize_borrowed_stateful(&article_request);
        assert_eq!(response.status_code().map(|s| s.as_u16()), Some(220));

        // Overlong single-line 111 status line (> 512 octets) is also rejected.
        let date_request =
            crate::protocol::RequestContext::parse(b"DATE\r\n").expect("valid request");
        let mut overlong_date = Vec::with_capacity(520);
        overlong_date.extend_from_slice(b"111 ");
        overlong_date.extend(std::iter::repeat_n(b'1', 507));
        overlong_date.extend_from_slice(b"\r\n");
        let mut cursor = std::io::Cursor::new(overlong_date);
        let mut response =
            ClassifiedResponse::read_for_test(&mut cursor, &date_request, pool.acquire())
                .await
                .expect("classified response");
        response.finalize_borrowed_stateful(&date_request);
        assert_eq!(response.status_code(), None);
        assert!(matches!(response.frame, Err(ResponseReadError::Invalid)));
    }

    #[tokio::test]
    async fn incomplete_reply_at_eof_invalidates_the_reader() {
        let (_, wire) = framing_pipeline_fixture(1, 1);
        for split in 0..wire.len() {
            let mut reader = TestResponseReader::new();
            let kind = crate::protocol::RequestKind::Body;
            let error = reader
                .read_response(&mut &wire[..split], kind)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("Unexpected EOF"),
                "{split}: {error}"
            );
            assert!(
                reader
                    .read_response(&mut wire.as_slice(), kind)
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn test_response_reader_rejects_unsolicited_trailing_bytes() {
        use tokio::io::AsyncWriteExt;

        let (mut server, mut client) = tokio::io::duplex(256);
        server
            .write_all(b"111 20260520120000\r\n400 unexpected\r\n")
            .await
            .expect("write response");
        drop(server);

        let mut reader = TestResponseReader::new();
        let err = reader
            .read_response(&mut client, crate::protocol::RequestKind::Date)
            .await
            .expect_err("unsolicited trailing bytes must fail TestResponseReader");
        assert!(
            err.to_string().contains("Malformed or unsolicited"),
            "unexpected error: {err}"
        );

        let follow_up_err = reader
            .read_response(&mut client, crate::protocol::RequestKind::Date)
            .await
            .expect_err("subsequent calls after error must fail immediately without returning stale queued replies");
        assert!(
            follow_up_err
                .to_string()
                .contains("cannot continue after a previous error"),
            "unexpected error: {follow_up_err}"
        );
    }

    #[test]
    fn backend_response_exchange_size_stays_compact() {
        let size = std::mem::size_of::<BackendResponseExchange<'_>>();
        assert!(
            size <= 600,
            "BackendResponseExchange grew to {size} bytes; keep connection and response state compact"
        );
    }

    async fn spawn_packed_test_backend() -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    if w.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        if let Some(req) = crate::protocol::RequestContext::parse(line.as_bytes()) {
                            match req.kind() {
                                crate::protocol::RequestKind::Compress => {
                                    let _ = w.write_all(b"500 Not supported\r\n").await;
                                }
                                crate::protocol::RequestKind::Mode => {
                                    let _ = w.write_all(b"200 Posting allowed\r\n").await;
                                }
                                crate::protocol::RequestKind::Date => {
                                    let _ = w.write_all(b"111 20261202000000\r\n").await;
                                }
                                crate::protocol::RequestKind::Quit => {
                                    let _ = w.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        line.clear();
                    }
                });
            }
        });
        (port, handle)
    }

    fn seed_packed_input(
        conn: &mut crate::pool::ConnectionGuard,
        pool: &crate::pool::BufferPool,
        bytes: &[u8],
    ) {
        let mut buf = pool.acquire();
        buf.copy_from_slice(bytes);
        let len = buf.initialized();
        conn.stream_mut()
            .queue_pooled_pending_bytes_first(buf, 0..len)
            .unwrap();
    }

    impl PackedWindowBatch {
        fn write_bytes(&self) -> &[u8] {
            &self.buffer[self.write_range.clone()]
        }

        fn leftover_bytes(&self) -> &[u8] {
            &self.buffer[self.leftover_range.clone()]
        }

        fn responses(&self) -> &[PackedWindowResponseMeta] {
            &self.responses
        }

        fn fail_client(self) {
            self.conn.fail_client();
        }
    }

    #[tokio::test]
    async fn read_packed_window_responses_packs_complete_2xx_and_preserves_incomplete_tail() {
        let (port, server) = spawn_packed_test_backend().await;
        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4);
        let requests: Vec<_> = (0..4)
            .map(|k| {
                crate::protocol::RequestContext::parse(
                    format!("ARTICLE <packed-{k}@example.com>\r\n").as_bytes(),
                )
                .unwrap()
            })
            .collect();
        let resp0 = b"220 0 <packed-0@example.com>\r\nSubject: zero\r\n\r\nBody 0\r\n.\r\n";
        let resp1 = b"220 0 <packed-1@example.com>\r\nSubject: one\r\n\r\nBody 1\r\n.\r\n";
        let resp2 = b"220 0 <packed-2@example.com>\r\nSubject: two\r\n\r\nBody 2\r\n.\r\n";
        let partial3 = b"220 0 <packed-3@example.com>\r\nSubject: three\r\n\r\nPartial body";

        let mut combined = Vec::new();
        combined.extend_from_slice(resp0);
        combined.extend_from_slice(resp1);
        combined.extend_from_slice(resp2);
        combined.extend_from_slice(partial3);
        seed_packed_input(&mut conn, &pool, &combined);

        let outcome = read_packed_window_responses(
            conn,
            requests.len(),
            |i| &requests[i],
            &pool,
            crate::types::BackendId::from_index(0),
        )
        .await
        .unwrap();

        let PackedWindowReadOutcome::PackedBatch(batch) = outcome else {
            panic!("expected PackedBatch");
        };

        assert_eq!(batch.len(), 3);
        assert_eq!(
            batch.responses()[0],
            PackedWindowResponseMeta {
                status_code: crate::protocol::StatusCode::new(220),
                wire_len: resp0.len(),
            }
        );
        assert_eq!(
            batch.responses()[1],
            PackedWindowResponseMeta {
                status_code: crate::protocol::StatusCode::new(220),
                wire_len: resp1.len(),
            }
        );
        assert_eq!(
            batch.responses()[2],
            PackedWindowResponseMeta {
                status_code: crate::protocol::StatusCode::new(220),
                wire_len: resp2.len(),
            }
        );
        let expected_write: Vec<u8> =
            [resp0.as_slice(), resp1.as_slice(), resp2.as_slice()].concat();
        assert_eq!(batch.write_bytes(), expected_write.as_slice());
        assert_eq!(batch.leftover_bytes(), partial3.as_slice());

        batch.fail_client();
        server.abort();
    }

    #[tokio::test]
    async fn read_packed_window_responses_stops_before_430_and_falls_back_when_430_is_first() {
        let (port, server) = spawn_packed_test_backend().await;
        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4);
        let requests: Vec<_> = (0..4)
            .map(|k| {
                crate::protocol::RequestContext::parse(
                    format!("ARTICLE <mix-{k}@example.com>\r\n").as_bytes(),
                )
                .unwrap()
            })
            .collect();
        let resp0 = b"220 0 <mix-0@example.com>\r\nBody 0\r\n.\r\n";
        let resp1 = b"220 0 <mix-1@example.com>\r\nBody 1\r\n.\r\n";
        let resp2_430 = b"430 No such article\r\n";
        let resp3 = b"220 0 <mix-3@example.com>\r\nBody 3\r\n.\r\n";

        let combined = [
            resp0.as_slice(),
            resp1.as_slice(),
            resp2_430.as_slice(),
            resp3.as_slice(),
        ]
        .concat();
        seed_packed_input(&mut conn, &pool, &combined);

        let PackedWindowReadOutcome::PackedBatch(batch) = read_packed_window_responses(
            conn,
            requests.len(),
            |i| &requests[i],
            &pool,
            crate::types::BackendId::from_index(0),
        )
        .await
        .unwrap() else {
            panic!("expected PackedBatch before 430");
        };

        assert_eq!(batch.len(), 2);
        assert_eq!(
            batch.write_bytes(),
            [resp0.as_slice(), resp1.as_slice()].concat().as_slice()
        );
        assert_eq!(
            batch.leftover_bytes(),
            [resp2_430.as_slice(), resp3.as_slice()].concat().as_slice()
        );

        let mut batch_out = Vec::new();
        let (conn, written_meta) = batch.write(&mut batch_out, requests.len()).await.unwrap();
        assert_eq!(written_meta.len(), 2);
        assert_eq!(
            batch_out,
            [resp0.as_slice(), resp1.as_slice()].concat().as_slice()
        );

        let PackedWindowReadOutcome::SingleExchange(exchange_430) = read_packed_window_responses(
            conn,
            2,
            |i| &requests[2 + i],
            &pool,
            crate::types::BackendId::from_index(0),
        )
        .await
        .unwrap() else {
            panic!("430 first must fall back to SingleExchange");
        };

        assert_eq!(
            exchange_430.status_code(),
            Some(crate::protocol::StatusCode::new(430))
        );
        let ObservedExchange { conn, wire_len: _ } =
            exchange_430.observe_and_reuse().await.unwrap();

        let exchange3 = read_exchange_for_already_sent_request(
            conn,
            &requests[3],
            &pool,
            crate::types::BackendId::from_index(0),
        )
        .await
        .unwrap();
        let mut out = Vec::new();
        let (conn, _) = exchange3.write_for_test(&mut out).await;
        assert_eq!(out, resp3);
        conn.complete_success();
        server.abort();
    }

    #[tokio::test]
    async fn packed_window_batch_write_completes_on_exact_match_and_preserves_suffix_on_write_error()
     {
        let (port, server) = spawn_packed_test_backend().await;
        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4);
        let requests: Vec<_> = (0..3)
            .map(|k| {
                crate::protocol::RequestContext::parse(
                    format!("ARTICLE <wr-{k}@example.com>\r\n").as_bytes(),
                )
                .unwrap()
            })
            .collect();
        let resp0 = b"220 0 <wr-0@example.com>\r\nBody 0\r\n.\r\n";
        let resp1 = b"220 0 <wr-1@example.com>\r\nBody 1\r\n.\r\n";
        let partial2 = b"220 0 <wr-2@example.com>\r\nPartial";

        // Exact batch completion without leftover marks connection reusable.
        {
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            seed_packed_input(
                &mut conn,
                &pool,
                &[resp0.as_slice(), resp1.as_slice()].concat(),
            );
            let PackedWindowReadOutcome::PackedBatch(batch) = read_packed_window_responses(
                conn,
                2,
                |i| &requests[i],
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .unwrap() else {
                panic!("expected PackedBatch");
            };
            let mut out = Vec::new();
            let (conn, responses) = batch.write(&mut out, 2).await.unwrap();
            assert_eq!(responses.len(), 2);
            assert_eq!(out, [resp0.as_slice(), resp1.as_slice()].concat());
            assert!(conn.response_is_complete());
            conn.complete_success();
        }

        // Write error preserves trailing suffix on the connection guard.
        {
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            seed_packed_input(
                &mut conn,
                &pool,
                &[resp0.as_slice(), resp1.as_slice(), partial2.as_slice()].concat(),
            );
            let PackedWindowReadOutcome::PackedBatch(batch) = read_packed_window_responses(
                conn,
                3,
                |i| &requests[i],
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .unwrap() else {
                panic!("expected PackedBatch");
            };
            let mut writer = FailingWriter;
            let Err(err) = batch.write(&mut writer, 3).await else {
                panic!("expected PackedWindowWriteError");
            };
            let PackedWindowWriteError::ClientWrite {
                conn,
                error,
                count,
                progress,
            } = err
            else {
                panic!("expected ClientWrite");
            };
            assert_eq!(count, 2);
            assert!(progress.backend_bytes_read.as_u64() > 0);
            assert_eq!(progress.client_bytes_written.as_u64(), 0);
            assert!(matches!(error, ResponseTransferError::ClientDisconnect(_)));
            assert!(conn.response_is_complete());
            assert_eq!(conn.pending_bytes_len(), partial2.len());
            conn.fail_client();
        }

        server.abort();
    }

    #[tokio::test]
    async fn read_packed_window_responses_falls_back_for_single_complete_or_borrowed_stateful() {
        let (port, server) = spawn_packed_test_backend().await;
        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4);
        let requests: Vec<_> = (0..2)
            .map(|k| {
                crate::protocol::RequestContext::parse(
                    format!("ARTICLE <fb-{k}@example.com>\r\n").as_bytes(),
                )
                .unwrap()
            })
            .collect();
        let resp0 = b"220 0 <fb-0@example.com>\r\nBody 0\r\n.\r\n";
        let resp1 = b"220 0 <fb-1@example.com>\r\nBody 1\r\n.\r\n";

        // Case 1: Only 1 complete response is buffered (with a partial second) ->
        // must immediately return SingleExchange without blocking on a socket read.
        {
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let partial1 = b"220 0 <fb-1@example.com>\r\nPartial";
            seed_packed_input(
                &mut conn,
                &pool,
                &[resp0.as_slice(), partial1.as_slice()].concat(),
            );

            let PackedWindowReadOutcome::SingleExchange(exchange) = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                read_packed_window_responses(
                    conn,
                    2,
                    |i| &requests[i],
                    &pool,
                    crate::types::BackendId::from_index(0),
                ),
            )
            .await
            .expect("single complete queued response must not stall waiting on socket read")
            .unwrap() else {
                panic!("single complete response must return SingleExchange");
            };
            let mut out = Vec::new();
            let (conn, _) = exchange.write_for_test(&mut out).await;
            assert_eq!(out, resp0);
            assert_eq!(conn.pending_bytes_len(), partial1.len());
            conn.fail_client();
        }

        // Case 2: Borrowed stateful connection always falls back to SingleExchange.
        {
            let owner_guard = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let mut parked = crate::pool::StatefulConnectionSession::new(owner_guard);
            parked.park();

            let mut conn = provider
                .checkout_connection_guard_for_request(&requests[0])
                .await
                .unwrap()
                .activate();
            assert!(conn.is_borrowed_stateful());
            seed_packed_input(
                &mut conn,
                &pool,
                &[resp0.as_slice(), resp1.as_slice()].concat(),
            );

            #[cfg(target_os = "linux")]
            assert!(matches!(
                take_incomplete_pending_prefix_for_splice(&mut conn, &requests[0]),
                PendingSplicePrefix::Fallback
            ));

            let PackedWindowReadOutcome::SingleExchange(exchange) = read_packed_window_responses(
                conn,
                2,
                |i| &requests[i],
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .unwrap() else {
                panic!("borrowed stateful connection must fall back to SingleExchange");
            };
            let mut out = Vec::new();
            let (conn, _) = exchange.write_for_test(&mut out).await;
            assert_eq!(out, resp0);
            let exchange1 = read_exchange_for_already_sent_request(
                conn,
                &requests[1],
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .unwrap();
            let mut out1 = Vec::new();
            let (conn, _) = exchange1.write_for_test(&mut out1).await;
            assert_eq!(out1, resp1);
            conn.complete_success();

            parked.reclaim().await.unwrap();
            parked.finish(crate::pool::StatefulExitDisposition::RetireClient);
        }

        server.abort();
    }

    #[tokio::test]
    async fn read_packed_window_responses_reads_once_to_complete_queued_partial_and_pack_batch() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send_rest_tx, send_rest_rx) = tokio::sync::oneshot::channel::<()>();
        let (wrote_rest_tx, wrote_rest_rx) = tokio::sync::oneshot::channel::<()>();

        let resp0_prefix = b"220 0 <q-0@example.com>\r\nSubject: zero\r\n\r\n";
        let resp0_suffix = b"Body 0\r\n.\r\n";
        let resp1 = b"220 0 <q-1@example.com>\r\nBody 1\r\n.\r\n";
        let resp2 = b"220 0 <q-2@example.com>\r\nBody 2\r\n.\r\n";
        let socket_tail = [resp0_suffix.as_slice(), resp1.as_slice(), resp2.as_slice()].concat();

        let server = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            w.write_all(b"200 Ready\r\n").await.unwrap();
            let mut reader = tokio::io::BufReader::new(r);
            let mut line = String::new();
            let mut send_rest_rx = std::pin::pin!(send_rest_rx);
            loop {
                tokio::select! {
                    _ = &mut send_rest_rx => {
                        w.write_all(&socket_tail).await.unwrap();
                        w.flush().await.unwrap();
                        let _ = wrote_rest_tx.send(());
                        break;
                    }
                    read_res = reader.read_line(&mut line) => {
                        if read_res.unwrap_or(0) == 0 {
                            break;
                        }
                        if let Some(req) = crate::protocol::RequestContext::parse(line.as_bytes()) {
                            match req.kind() {
                                crate::protocol::RequestKind::Compress => {
                                    let _ = w.write_all(b"500 Not supported\r\n").await;
                                }
                                crate::protocol::RequestKind::Mode => {
                                    let _ = w.write_all(b"200 Posting allowed\r\n").await;
                                }
                                crate::protocol::RequestKind::Date => {
                                    let _ = w.write_all(b"111 20261202000000\r\n").await;
                                }
                                _ => {}
                            }
                        }
                        line.clear();
                    }
                }
            }
            std::future::pending::<()>().await;
        });

        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4);
        let requests: Vec<_> = (0..3)
            .map(|k| {
                crate::protocol::RequestContext::parse(
                    format!("ARTICLE <q-{k}@example.com>\r\n").as_bytes(),
                )
                .unwrap()
            })
            .collect();

        seed_packed_input(&mut conn, &pool, resp0_prefix);
        send_rest_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), wrote_rest_rx)
            .await
            .expect("timed out waiting for backend to write response tail")
            .unwrap();

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_packed_window_responses(
                conn,
                requests.len(),
                |i| &requests[i],
                &pool,
                crate::types::BackendId::from_index(0),
            ),
        )
        .await
        .expect("timed out reading remainder of queued partial response")
        .unwrap();

        let PackedWindowReadOutcome::PackedBatch(batch) = outcome else {
            panic!("expected PackedBatch after completing queued partial response");
        };
        assert_eq!(batch.len(), 3);
        let expected_resp0 = [resp0_prefix.as_slice(), resp0_suffix.as_slice()].concat();
        assert_eq!(
            batch.responses()[0],
            PackedWindowResponseMeta {
                status_code: crate::protocol::StatusCode::new(220),
                wire_len: expected_resp0.len(),
            }
        );
        assert_eq!(
            batch.responses()[1],
            PackedWindowResponseMeta {
                status_code: crate::protocol::StatusCode::new(220),
                wire_len: resp1.len(),
            }
        );
        assert_eq!(
            batch.responses()[2],
            PackedWindowResponseMeta {
                status_code: crate::protocol::StatusCode::new(220),
                wire_len: resp2.len(),
            }
        );
        assert_eq!(
            batch.write_bytes(),
            [
                expected_resp0.as_slice(),
                resp1.as_slice(),
                resp2.as_slice(),
            ]
            .concat()
            .as_slice()
        );
        assert!(batch.leftover_bytes().is_empty());

        batch.fail_client();
        server.abort();
    }

    #[tokio::test]
    async fn read_packed_window_responses_streams_incomplete_preframed_prefix_without_second_read()
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (send_mid_tx, send_mid_rx) = tokio::sync::oneshot::channel::<()>();
        let (mid_sent_tx, mid_sent_rx) = tokio::sync::oneshot::channel::<()>();
        let (send_tail_tx, send_tail_rx) = tokio::sync::oneshot::channel::<()>();

        let resp0_prefix = b"220 0 <partial-0@example.com>\r\nSubject: zero\r\n\r\n";
        let resp0_mid = b"Body part 1\r\n.";
        let resp0_tail = b"\r\n";

        let server = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let (stream, _) = listener.accept().await.unwrap();
            let (r, mut w) = stream.into_split();
            w.write_all(b"200 Ready\r\n").await.unwrap();
            let mut reader = tokio::io::BufReader::new(r);
            let mut line = String::new();
            let mut send_mid_rx = std::pin::pin!(send_mid_rx);
            loop {
                tokio::select! {
                    _ = &mut send_mid_rx => {
                        w.write_all(resp0_mid).await.unwrap();
                        w.flush().await.unwrap();
                        let _ = mid_sent_tx.send(());
                        break;
                    }
                    read_res = reader.read_line(&mut line) => {
                        if read_res.unwrap_or(0) == 0 {
                            break;
                        }
                        if let Some(req) = crate::protocol::RequestContext::parse(line.as_bytes()) {
                            match req.kind() {
                                crate::protocol::RequestKind::Compress => {
                                    let _ = w.write_all(b"500 Not supported\r\n").await;
                                }
                                crate::protocol::RequestKind::Mode => {
                                    let _ = w.write_all(b"200 Posting allowed\r\n").await;
                                }
                                crate::protocol::RequestKind::Date => {
                                    let _ = w.write_all(b"111 20261202000000\r\n").await;
                                }
                                _ => {}
                            }
                        }
                        line.clear();
                    }
                }
            }
            if send_tail_rx.await.is_ok() {
                w.write_all(resp0_tail).await.unwrap();
                w.flush().await.unwrap();
            }
            std::future::pending::<()>().await;
        });

        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4);
        let requests = [
            crate::protocol::RequestContext::parse(b"ARTICLE <partial-0@example.com>\r\n").unwrap(),
            crate::protocol::RequestContext::parse(b"ARTICLE <partial-1@example.com>\r\n").unwrap(),
        ];

        seed_packed_input(&mut conn, &pool, resp0_prefix);
        send_mid_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), mid_sent_rx)
            .await
            .expect("timed out waiting for backend partial body")
            .unwrap();

        let outcome = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            read_packed_window_responses(
                conn,
                requests.len(),
                |i| &requests[i],
                &pool,
                crate::types::BackendId::from_index(0),
            ),
        )
        .await
        .expect("read_packed_window_responses must perform at most one read")
        .unwrap();

        let PackedWindowReadOutcome::SingleExchange(exchange) = outcome else {
            panic!("expected SingleExchange when appended response #0 remains incomplete");
        };
        assert_eq!(
            exchange.status_code(),
            Some(crate::protocol::StatusCode::new(220))
        );

        let (mut client_rx, mut client_tx) = tokio::io::duplex(4096);
        let (conn, written) = {
            let write_fut = exchange.write_for_test(&mut client_tx);
            tokio::pin!(write_fut);

            let mut buffered_prefix = vec![0u8; resp0_prefix.len() + resp0_mid.len()];
            let read_fut = client_rx.read_exact(&mut buffered_prefix);
            tokio::pin!(read_fut);

            tokio::time::timeout(std::time::Duration::from_millis(500), async {
                tokio::select! {
                    _ = &mut write_fut => {
                        panic!("write finished before backend sent terminator");
                    }
                    res = &mut read_fut => {
                        res.unwrap();
                    }
                }
            })
            .await
            .expect(
                "client must receive buffered prefix immediately without a second backend read",
            );

            assert_eq!(
                buffered_prefix,
                [resp0_prefix.as_slice(), resp0_mid.as_slice()].concat()
            );

            send_tail_tx.send(()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), write_fut)
                .await
                .expect("timed out waiting for write to finish after backend sent terminator")
        };
        let mut tail_received = vec![0u8; resp0_tail.len()];
        client_rx.read_exact(&mut tail_received).await.unwrap();
        assert_eq!(tail_received, resp0_tail);
        assert_eq!(
            written,
            (resp0_prefix.len() + resp0_mid.len() + resp0_tail.len()) as u64
        );
        conn.complete_success();
        server.abort();
    }

    #[tokio::test]
    async fn read_packed_window_responses_does_not_read_socket_for_queued_430_or_single_line() {
        let (port, server) = spawn_packed_test_backend().await;
        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(2)
            .build()
            .unwrap();
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4);

        // Case 1: Queued complete 430 response must return SingleExchange immediately
        // without blocking on a socket read.
        {
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let requests: Vec<_> = (0..3)
                .map(|k| {
                    crate::protocol::RequestContext::parse(
                        format!("ARTICLE <nr-430-{k}@example.com>\r\n").as_bytes(),
                    )
                    .unwrap()
                })
                .collect();
            let resp_430 = b"430 No such article\r\n";
            seed_packed_input(&mut conn, &pool, resp_430);

            let outcome = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                read_packed_window_responses(
                    conn,
                    requests.len(),
                    |i| &requests[i],
                    &pool,
                    crate::types::BackendId::from_index(0),
                ),
            )
            .await
            .expect("queued 430 must not stall waiting on socket read")
            .unwrap();

            let PackedWindowReadOutcome::SingleExchange(exchange) = outcome else {
                panic!("queued 430 must fall back to SingleExchange");
            };
            assert_eq!(
                exchange.status_code(),
                Some(crate::protocol::StatusCode::new(430))
            );
            let ObservedExchange { conn, wire_len: _ } =
                exchange.observe_and_reuse().await.unwrap();
            conn.complete_success();
        }

        // Case 2: Queued complete single-line 2xx (STAT -> 223) must return SingleExchange
        // immediately without blocking on a socket read.
        {
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let requests = [
                crate::protocol::RequestContext::parse(b"STAT <nr-stat@example.com>\r\n").unwrap(),
                crate::protocol::RequestContext::parse(b"ARTICLE <nr-art@example.com>\r\n")
                    .unwrap(),
            ];
            let resp_223 = b"223 0 <nr-stat@example.com>\r\n";
            seed_packed_input(&mut conn, &pool, resp_223);

            let outcome = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                read_packed_window_responses(
                    conn,
                    requests.len(),
                    |i| &requests[i],
                    &pool,
                    crate::types::BackendId::from_index(0),
                ),
            )
            .await
            .expect("queued single-line 223 must not stall waiting on socket read")
            .unwrap();

            let PackedWindowReadOutcome::SingleExchange(exchange) = outcome else {
                panic!("queued single-line response must fall back to SingleExchange");
            };
            assert_eq!(
                exchange.status_code(),
                Some(crate::protocol::StatusCode::new(223))
            );
            let mut out = Vec::new();
            let (conn, _) = exchange.write_for_test(&mut out).await;
            assert_eq!(out, resp_223);
            conn.complete_success();
        }

        server.abort();
    }

    #[cfg(target_os = "linux")]
    mod splice_tests {
        use super::*;
        use crate::pool::{BufferPool, DeadpoolConnectionProvider};
        use crate::protocol::{RequestContext, StatusCode};
        use crate::types::{BackendId, BufferSize};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::{TcpListener, TcpStream};

        async fn loopback_pair() -> (TcpStream, TcpStream) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (a, b) = tokio::join!(TcpStream::connect(addr), listener.accept());
            (a.unwrap(), b.unwrap().0)
        }

        async fn spawn_custom_response_server(
            chunks: Vec<Vec<u8>>,
            delay_between: Option<std::time::Duration>,
        ) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                w.write_all(b"200 Ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if let Some(req) = RequestContext::parse(line.as_bytes()) {
                        match req.kind() {
                            crate::protocol::RequestKind::Compress => {
                                w.write_all(b"500 Not supported\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Mode => {
                                w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Date => {
                                w.write_all(b"111 20260520000000\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Article
                            | crate::protocol::RequestKind::Body => {
                                for (idx, chunk) in chunks.iter().enumerate() {
                                    if idx > 0
                                        && let Some(d) = delay_between
                                    {
                                        tokio::time::sleep(d).await;
                                    }
                                    if w.write_all(chunk).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            crate::protocol::RequestKind::Quit => {
                                let _ = w.write_all(b"205 Goodbye\r\n").await;
                                break;
                            }
                            _ => {}
                        }
                    }
                    line.clear();
                }
            });
            port
        }

        pub(super) fn test_pool(size: usize) -> BufferPool {
            BufferPool::new(BufferSize::try_new(size).unwrap(), 8)
        }

        #[tokio::test]
        async fn denied_splice_fallback_reports_a_closed_client_before_any_bytes_are_sent() {
            let pool = test_pool(512);
            let Some(mut pipe) = pool.acquire_splice_pipe() else {
                return;
            };
            let (command, wire) = framing_pipeline_fixture(1, 8);
            let request = RequestContext::parse(&command).unwrap();
            let (tcp, mut backend) = loopback_pair().await;
            backend.write_all(&wire).await.unwrap();
            let buffered = pipe.splice_from_tcp(&tcp, wire.len()).await.unwrap();
            assert!(buffered > 0);
            let (mut client, mut peer) = loopback_pair().await;
            client.shutdown().await.unwrap();
            let target = SplicedClientContext {
                policy: crate::stream::write_idle::WritePolicy::Pipeline,
                client_tcp: &client,
                request: &request,
                pool: &pool,
                backend_id: BackendId::from_index(0),
            };
            let (sent, error) = write_pipe_prefix_fallback(&target, &mut pipe, buffered)
                .await
                .unwrap_err();
            assert!(error.is_client_write_error());
            assert_eq!(sent, 0);
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        }

        #[tokio::test]
        async fn splice_setup_failures_keep_delivery_and_retry_state_distinct() {
            use crate::stream::{ConnectionStream, PipeOp};
            use rustix::io::Errno;
            #[derive(Debug, Clone, Copy)]
            enum Fault {
                TwoSources,
                UnsupportedAtEof,
                Compressed,
                CompressedAfterPrefix,
                ClosedClient,
                RewriteWrite,
                RewriteDiscard,
            }
            let (command, wire) = framing_pipeline_fixture(1, 8);
            let request = RequestContext::parse(&command).unwrap();
            let prefix = &wire[..status_line_len(&wire).unwrap() + 1];
            for fault in [
                Fault::TwoSources,
                Fault::UnsupportedAtEof,
                Fault::Compressed,
                Fault::CompressedAfterPrefix,
                Fault::ClosedClient,
                Fault::RewriteWrite,
                Fault::RewriteDiscard,
            ] {
                let pool = test_pool(1024);
                let Some(mut pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                let (port, server) = spawn_packed_test_backend().await;
                let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .max_connections(1)
                    .build()
                    .unwrap();
                let mut parked = None;
                if matches!(fault, Fault::RewriteWrite | Fault::RewriteDiscard) {
                    let owner = provider
                        .checkout_connection_guard()
                        .await
                        .unwrap()
                        .activate();
                    let mut session = crate::pool::StatefulConnectionSession::new(owner);
                    session.park();
                    parked = Some(session);
                }
                let mut conn = provider
                    .checkout_connection_guard_for_request(&request)
                    .await
                    .unwrap()
                    .activate();
                assert_eq!(conn.is_borrowed_stateful(), parked.is_some());
                let (mut client, mut peer) = loopback_pair().await;
                let (tcp, mut backend) = loopback_pair().await;
                if matches!(fault, Fault::ClosedClient | Fault::RewriteWrite) {
                    client.shutdown().await.unwrap();
                }
                let rewritten = b"222 0 <test@example.com>\r\n";
                match fault {
                    Fault::TwoSources => {
                        backend.write_all(&wire).await.unwrap();
                        assert!(pipe.splice_from_tcp(&tcp, wire.len()).await.unwrap() > 0);
                    }
                    Fault::UnsupportedAtEof => pipe.script(PipeOp::Receive, Err(Errno::PERM)),
                    Fault::RewriteDiscard | Fault::RewriteWrite => {
                        backend
                            .write_all(b"222 123 <test@example.com>\r\nx\r\n.\r\n")
                            .await
                            .unwrap();
                        if matches!(fault, Fault::RewriteDiscard) {
                            pipe.script(PipeOp::Discard, Err(Errno::IO));
                        }
                    }
                    _ => {}
                }
                backend.shutdown().await.unwrap();
                *conn.stream_mut() =
                    if matches!(fault, Fault::Compressed | Fault::CompressedAfterPrefix) {
                        ConnectionStream::compressed_plain(tcp)
                    } else {
                        ConnectionStream::plain(tcp)
                    };
                if matches!(
                    fault,
                    Fault::TwoSources | Fault::ClosedClient | Fault::CompressedAfterPrefix
                ) {
                    seed_packed_input(&mut conn, &pool, prefix);
                }
                let result = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, SplicedBackendCursor::new(pipe)),
                    client_tcp: (&client).into(),
                    request: &request,
                    pool: &pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await;
                let Err(error) = result else {
                    panic!("unexpected success for {fault:?}")
                };
                let (progress, expected) = match *error {
                    SplicedForwardError::BeforeClientDelivery { conn, progress, .. } => {
                        assert!(matches!(
                            fault,
                            Fault::TwoSources | Fault::UnsupportedAtEof | Fault::Compressed
                        ));
                        conn.fail_client();
                        (progress, &[][..])
                    }
                    SplicedForwardError::AfterClientDelivery {
                        conn,
                        error,
                        progress,
                    } => {
                        let expected = match fault {
                            Fault::ClosedClient | Fault::RewriteWrite => {
                                assert!(error.is_client_write_error());
                                &[][..]
                            }
                            Fault::RewriteDiscard => {
                                assert!(error.is_local_pipe_error());
                                rewritten.as_slice()
                            }
                            Fault::CompressedAfterPrefix => prefix,
                            _ => panic!("unexpected delivery for {fault:?}"),
                        };
                        conn.fail_client();
                        (progress, expected)
                    }
                };
                assert_eq!(
                    progress.client_bytes_written.as_u64(),
                    expected.len() as u64
                );
                drop(client);
                let mut received = vec![0; expected.len()];
                peer.read_exact(&mut received).await.unwrap();
                assert_eq!(received, expected);
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
                drop(parked);
                server.abort();
            }
        }

        #[tokio::test]
        async fn splice_cursor_drain_handles_empty_and_zero_progress_without_losing_queued_input() {
            let pool = test_pool(512);
            for populated in [false, true] {
                let Some(mut pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                let (tcp, mut peer) = loopback_pair().await;
                let next = b"430 Missing\r\n";
                if populated {
                    peer.write_all(b"222").await.unwrap();
                    assert!(pipe.splice_from_tcp(&tcp, 3).await.unwrap() > 0);
                    pipe.script(crate::stream::PipeOp::Drain, Ok(0));
                }
                let mut conn = crate::stream::ConnectionStream::plain(tcp);
                let mut queued = pool.acquire();
                queued.copy_from_slice(next);
                conn.queue_pooled_pending_bytes_first(queued, 0..next.len())
                    .unwrap();
                let cursor = SplicedBackendCursor::new(pipe);
                if populated {
                    assert!(
                        SplicedBackendCursor::drain_pipe_into_pending_tail(
                            cursor.pipe,
                            0,
                            &mut conn,
                            &pool
                        )
                        .is_err()
                    );
                    let mut received = vec![0; next.len()];
                    conn.read_exact(&mut received).await.unwrap();
                    assert_eq!(received, next);
                } else {
                    let initial = cursor
                        .drain_into_pending_returning_initial(&mut conn, &pool)
                        .unwrap();
                    assert_eq!(&initial[..initial.initialized()], next);
                }
                assert!(!conn.has_pending_bytes());
            }
        }

        #[tokio::test]
        async fn splice_faults_report_the_exact_irreversible_prefix() {
            use crate::stream::PipeOp::{Drain, Receive, Scan, Send};
            use SplicedForwardError::{AfterClientDelivery, BeforeClientDelivery};
            use rustix::io::Errno;

            let (port, server) = spawn_packed_test_backend().await;
            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let (command, wire) = framing_pipeline_fixture(1, 17);
            let request = RequestContext::parse(&command).unwrap();
            let split = status_line_len(&wire).unwrap() + 1;
            // Seeding the pooled prefix forces a second read after delivery.
            // A failure before that prefix is sent can still be retried.
            for (prefix, script, delivered) in [
                (0, vec![(Receive, Err(Errno::IO))], 0),
                (0, vec![(Scan, Err(Errno::IO))], 0),
                (0, vec![(Scan, Err(Errno::PERM)), (Drain, Ok(0))], 0),
                (0, vec![(Send, Ok(4)), (Send, Err(Errno::PERM))], 4),
                (split, vec![(Receive, Err(Errno::IO))], split),
                (split, vec![(Scan, Err(Errno::IO))], split),
                (split, vec![(Send, Err(Errno::PERM)), (Drain, Ok(0))], split),
                (
                    split,
                    vec![(Send, Err(Errno::PERM)), (Drain, Err(Errno::IO))],
                    split,
                ),
                (
                    split,
                    vec![
                        (Send, Err(Errno::PERM)),
                        (Drain, Ok(3)),
                        (Drain, Err(Errno::IO)),
                    ],
                    split + 3,
                ),
            ] {
                let pool = test_pool(1024);
                let Some(mut pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                for &(op, result) in &script {
                    pipe.script(op, result);
                }
                let mut conn = provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let (tcp, mut backend) = loopback_pair().await;
                backend.write_all(&wire[prefix..]).await.unwrap();
                backend.shutdown().await.unwrap();
                *conn.stream_mut() = crate::stream::ConnectionStream::plain(tcp);
                if prefix != 0 {
                    seed_packed_input(&mut conn, &pool, &wire[..prefix]);
                }
                let (mut client, mut peer) = loopback_pair().await;
                let result = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, SplicedBackendCursor::new(pipe)),
                    client_tcp: (&client).into(),
                    request: &request,
                    pool: &pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await;
                let Err(error) = result else {
                    panic!("unexpected success for {script:?}")
                };
                let progress = match *error {
                    BeforeClientDelivery { conn, progress, .. } => {
                        assert_eq!(delivered, 0, "{script:?}");
                        conn.fail_client();
                        progress
                    }
                    AfterClientDelivery {
                        conn,
                        progress,
                        error,
                    } => {
                        assert!(delivered > 0, "{script:?}");
                        assert!(
                            error.is_client_write_error()
                                || matches!(error, ResponseTransferError::DeliveredPrefix(_)),
                            "{script:?} {error:?}"
                        );
                        conn.fail_client();
                        progress
                    }
                };
                assert_eq!(
                    progress.client_bytes_written.as_u64(),
                    delivered as u64,
                    "{script:?}"
                );
                assert!(
                    (delivered as u64..=wire.len() as u64)
                        .contains(&progress.backend_bytes_read.as_u64()),
                    "{script:?} {progress:?}"
                );
                client.shutdown().await.unwrap();
                let mut actual = vec![0; delivered];
                peer.read_exact(&mut actual).await.unwrap();
                assert_eq!(actual, wire[..delivered]);
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            }
            server.abort();
        }

        #[tokio::test]
        async fn splice_fallback_preserves_copied_input_and_single_lines() {
            use crate::stream::PipeOp;
            use rustix::io::Errno;
            let (port, server) = spawn_packed_test_backend().await;
            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let (command, wire) = framing_pipeline_fixture(1, 11);
            let request = RequestContext::parse(&command).unwrap();
            let stat = RequestContext::parse(b"STAT <test@example.com>\r\n").unwrap();
            for (req, input, copied, denied) in [
                (&request, wire.as_slice(), true, false),
                (&request, wire.as_slice(), false, true),
                (&stat, b"223 0 <test@example.com>\r\n", false, false),
            ] {
                let pool = test_pool(1024);
                let Some(mut pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                if denied {
                    pipe.script(PipeOp::Scan, Err(Errno::PERM));
                }
                let mut conn = provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let (tcp, mut backend) = loopback_pair().await;
                *conn.stream_mut() = crate::stream::ConnectionStream::plain(tcp);
                if copied {
                    conn.stream_mut().queue_pending_bytes(input).unwrap();
                } else {
                    backend.write_all(input).await.unwrap();
                }
                backend.shutdown().await.unwrap();
                let (mut client, mut peer) = loopback_pair().await;
                let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, SplicedBackendCursor::new(pipe)),
                    client_tcp: (&client).into(),
                    request: req,
                    pool: &pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await
                .unwrap();
                let SplicedForwardOutcome::FallbackExchange(exchange) = outcome else {
                    panic!("expected buffered replay")
                };
                assert_eq!(pool.is_splice_unsupported(), denied);
                let mut actual = Vec::new();
                let (conn, _) = exchange.write_for_test(&mut actual).await;
                assert_eq!(actual, input);
                assert!(conn.response_is_complete());
                client.shutdown().await.unwrap();
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            }
            server.abort();
        }

        #[tokio::test]
        async fn splice_drain_keeps_only_unmirrored_bytes_ahead_of_queued_input() {
            let pool = test_pool(512);
            let Some(pipe) = pool.acquire_splice_pipe() else {
                return;
            };
            let mut cursor = SplicedBackendCursor::new(pipe);
            let (tcp, mut peer) = loopback_pair().await;
            let wire = framing_pipeline_fixture(1, 2048).1;
            peer.write_all(&wire).await.unwrap();
            cursor.injected_initial_refill_error = Some(std::io::ErrorKind::Interrupted.into());
            assert_eq!(
                cursor
                    .splice_from_backend_if_empty(&tcp, wire.len())
                    .await
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::Interrupted
            );
            let read = cursor
                .splice_from_backend_if_empty(&tcp, wire.len())
                .await
                .unwrap();
            assert!(read > 0);
            assert_eq!(
                cursor
                    .splice_from_backend_if_empty(&tcp, wire.len())
                    .await
                    .unwrap(),
                read
            );
            let mut conn = crate::stream::ConnectionStream::plain(tcp);
            let next = b"430 Missing\r\n";
            peer.write_all(next).await.unwrap();
            peer.shutdown().await.unwrap();
            let mut later = vec![0; wire.len() - read + next.len()];
            conn.read_exact(&mut later).await.unwrap();
            conn.queue_pending_bytes(&later).unwrap();
            let mirrored = read.min(3);
            SplicedBackendCursor::drain_pipe_into_pending_tail(
                cursor.pipe,
                mirrored,
                &mut conn,
                &pool,
            )
            .unwrap();
            let mut rest = vec![0; wire.len() - mirrored + next.len()];
            conn.read_exact(&mut rest).await.unwrap();
            assert_eq!(rest, [&wire[mirrored..], next].concat());
            assert!(!conn.has_pending_bytes());
        }

        #[tokio::test]
        async fn spliced_passthrough_handles_split_terminator_at_all_offsets() {
            for split_at in 1..=4usize {
                let body = vec![b'y'; 4090];
                let mut full = b"220 0 <split@test>\r\n".to_vec();
                full.extend_from_slice(&body);
                full.extend_from_slice(TERMINATOR);

                let cut = full.len() - TERMINATOR.len() + split_at;
                let chunks = vec![full[..cut].to_vec(), full[cut..].to_vec()];
                let port = spawn_custom_response_server(
                    chunks,
                    Some(std::time::Duration::from_millis(15)),
                )
                .await;
                let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .max_connections(1)
                    .build()
                    .unwrap();
                let mut conn = provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let request = RequestContext::parse(b"ARTICLE <split@test>\r\n").unwrap();
                request.send_to(conn.stream_mut()).await.unwrap();

                let (client_proxy, mut client_peer) = loopback_pair().await;
                let pool = test_pool(64 * 1024);
                let Some(pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                let cursor = SplicedBackendCursor::new(pipe);

                let full_len = full.len();
                let read_task = tokio::spawn(async move {
                    let mut out = Vec::new();
                    let mut buf = [0u8; 4096];
                    while out.len() < full_len {
                        let n = client_peer.read(&mut buf).await.unwrap();
                        assert!(n > 0);
                        out.extend_from_slice(&buf[..n]);
                    }
                    out
                });

                let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, cursor),
                    client_tcp: (&client_proxy).into(),
                    request: &request,
                    pool: &pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await;
                let SplicedForwardOutcome::Forwarded {
                    conn,
                    status_code,
                    bytes_written,
                    bytes_received,
                    ..
                } = outcome.unwrap_or_else(|_| panic!("split_at={split_at} must succeed"))
                else {
                    panic!("expected Forwarded outcome");
                };

                assert_eq!(status_code, StatusCode::new(220));
                assert_eq!(bytes_written.as_u64(), full.len() as u64);
                assert_eq!(bytes_received.as_u64(), full.len() as u64);
                assert!(conn.is_empty());
                let CleanGuardOutcome::Clean(conn) = conn.into_clean_guard(&pool) else {
                    panic!("empty splice connection");
                };
                conn.complete_success();

                let received = read_task.await.unwrap();
                assert_eq!(received, full, "mismatch for split_at={split_at}");
            }
        }

        #[tokio::test]
        async fn spliced_passthrough_empty_multiline_body() {
            let full = b"220 0 <empty@test>\r\n.\r\n".to_vec();
            for chunks in [
                vec![full.clone()],
                vec![b"220 0 <empty@test>\r\n".to_vec(), b".\r\n".to_vec()],
            ] {
                let port = spawn_custom_response_server(
                    chunks,
                    Some(std::time::Duration::from_millis(10)),
                )
                .await;
                let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .max_connections(1)
                    .build()
                    .unwrap();
                let mut conn = provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let request = RequestContext::parse(b"ARTICLE <empty@test>\r\n").unwrap();
                request.send_to(conn.stream_mut()).await.unwrap();

                let (client_proxy, mut client_peer) = loopback_pair().await;
                let pool = test_pool(64 * 1024);
                let Some(pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                let cursor = SplicedBackendCursor::new(pipe);

                let expected_len = full.len();
                let read_task = tokio::spawn(async move {
                    let mut out = vec![0u8; expected_len];
                    client_peer.read_exact(&mut out).await.unwrap();
                    out
                });

                let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, cursor),
                    client_tcp: (&client_proxy).into(),
                    request: &request,
                    pool: &pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await
                .unwrap_or_else(|_| panic!("empty body must forward"));

                let SplicedForwardOutcome::Forwarded {
                    conn,
                    status_code,
                    bytes_written,
                    ..
                } = outcome
                else {
                    panic!("expected Forwarded");
                };
                assert_eq!(status_code, StatusCode::new(220));
                assert_eq!(bytes_written.as_u64(), full.len() as u64);
                assert!(conn.is_empty());
                let CleanGuardOutcome::Clean(conn) = conn.into_clean_guard(&pool) else {
                    panic!("empty splice connection");
                };
                conn.complete_success();
                assert_eq!(read_task.await.unwrap(), full);
            }
        }

        #[tokio::test]
        async fn spliced_passthrough_rewrites_nonzero_article_number_on_borrowed_stateful() {
            let body = vec![b'Z'; 768 * 1024];
            let mut raw = b"220 12345 <id@test>\r\n".to_vec();
            raw.extend_from_slice(&body);
            raw.extend_from_slice(TERMINATOR);

            let mut expected = b"220 0 <id@test>\r\n".to_vec();
            expected.extend_from_slice(&body);
            expected.extend_from_slice(TERMINATOR);

            let port = spawn_custom_response_server(vec![raw.clone()], None).await;
            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();

            // Park a stateful connection on the provider so checkout yields BorrowedStateful.
            let owner_guard = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let mut parked = crate::pool::StatefulConnectionSession::new(owner_guard);
            parked.park();

            let request = RequestContext::parse(b"ARTICLE <id@test>\r\n").unwrap();
            let mut conn = provider
                .checkout_connection_guard_for_request(&request)
                .await
                .unwrap()
                .activate();
            assert!(conn.is_borrowed_stateful());
            request.send_to(conn.stream_mut()).await.unwrap();

            let (client_proxy, mut client_peer) = loopback_pair().await;
            let pool = test_pool(1024 * 1024);
            let Some(pipe) = pool.acquire_splice_pipe() else {
                return;
            };
            let cursor = SplicedBackendCursor::new(pipe);

            let expected_len = expected.len();
            let read_task = tokio::spawn(async move {
                let mut out = vec![0u8; expected_len];
                client_peer.read_exact(&mut out).await.unwrap();
                out
            });

            let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: SplicedConnection::from_parts(conn, cursor),
                client_tcp: (&client_proxy).into(),
                request: &request,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("borrowed stateful splice must succeed"));

            let SplicedForwardOutcome::Forwarded {
                conn,
                status_code,
                bytes_written,
                bytes_received,
                ..
            } = outcome
            else {
                panic!("expected Forwarded");
            };
            assert_eq!(status_code, StatusCode::new(220));
            assert_eq!(bytes_written.as_u64(), expected.len() as u64);
            assert_eq!(bytes_received.as_u64(), raw.len() as u64);
            assert!(conn.is_empty());
            let CleanGuardOutcome::Clean(conn) = conn.into_clean_guard(&pool) else {
                panic!("empty splice connection");
            };
            conn.complete_success();

            parked.reclaim().await.unwrap();
            parked.finish(crate::pool::StatefulExitDisposition::RetireClient);

            let received = read_task.await.unwrap();
            assert_eq!(received, expected);
        }

        #[tokio::test]
        async fn spliced_passthrough_preserves_pipelined_1m_responses_and_430_fallback() {
            let mut art1 = b"220 0 <p1@test>\r\n".to_vec();
            art1.extend(std::iter::repeat_n(b'A', 1_050_000));
            art1.extend_from_slice(TERMINATOR);

            let miss = b"430 No such article\r\n".to_vec();

            let mut art2 = b"220 0 <p2@test>\r\n".to_vec();
            art2.extend(std::iter::repeat_n(b'B', 786_432));
            art2.extend_from_slice(TERMINATOR);

            // Send all three pipelined responses back-to-back from backend.
            let mut combined = Vec::with_capacity(art1.len() + miss.len() + art2.len());
            combined.extend_from_slice(&art1);
            combined.extend_from_slice(&miss);
            combined.extend_from_slice(&art2);

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                w.write_all(b"200 Ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if let Some(req) = RequestContext::parse(line.as_bytes()) {
                        match req.kind() {
                            crate::protocol::RequestKind::Compress => {
                                w.write_all(b"500 Not supported\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Mode => {
                                w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Date => {
                                w.write_all(b"111 20260520000000\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Article
                                if req.message_id() == Some("<p1@test>") =>
                            {
                                w.write_all(&combined).await.unwrap();
                            }
                            crate::protocol::RequestKind::Quit => {
                                let _ = w.write_all(b"205 Goodbye\r\n").await;
                                break;
                            }
                            _ => {}
                        }
                    }
                    line.clear();
                }
            });

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let req1 = RequestContext::parse(b"ARTICLE <p1@test>\r\n").unwrap();
            let req2 = RequestContext::parse(b"ARTICLE <miss@test>\r\n").unwrap();
            let req3 = RequestContext::parse(b"ARTICLE <p2@test>\r\n").unwrap();
            req1.send_to(conn.stream_mut()).await.unwrap();
            req2.send_to(conn.stream_mut()).await.unwrap();
            req3.send_to(conn.stream_mut()).await.unwrap();

            let (client_proxy, mut client_peer) = loopback_pair().await;
            let pool = test_pool(1024 * 1024);
            let Some(pipe) = pool.acquire_splice_pipe() else {
                return;
            };
            let cursor = SplicedBackendCursor::new(pipe);

            let total_art1 = art1.len();
            let total_art2 = art2.len();
            let reader_task = tokio::spawn(async move {
                let mut got1 = vec![0u8; total_art1];
                client_peer.read_exact(&mut got1).await.unwrap();
                let mut got2 = vec![0u8; total_art2];
                client_peer.read_exact(&mut got2).await.unwrap();
                (got1, got2)
            });

            // 1. Forward art1 via splice; cursor retains prefix of `430`.
            let outcome1 = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: SplicedConnection::from_parts(conn, cursor),
                client_tcp: (&client_proxy).into(),
                request: &req1,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("art1 must forward"));
            let SplicedForwardOutcome::Forwarded {
                conn,
                status_code,
                bytes_written,
                ..
            } = outcome1
            else {
                panic!("expected Forwarded for art1");
            };
            assert_eq!(status_code, StatusCode::new(220));
            assert_eq!(bytes_written.as_u64(), art1.len() as u64);

            // 2. Next response is 430: falls back via FallbackExchange while preserving art2!
            let outcome2 = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn,
                client_tcp: (&client_proxy).into(),
                request: &req2,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("430 must fallback cleanly"));
            let SplicedForwardOutcome::FallbackExchange(exchange2) = outcome2 else {
                panic!("expected FallbackExchange for 430");
            };
            assert_eq!(exchange2.status_code(), Some(StatusCode::new(430)));
            let ObservedExchange { conn, wire_len: _ } =
                exchange2.observe_and_reuse().await.unwrap();

            // 3. art2 arrives cleanly via read_exchange_for_already_sent_request from pending_input/socket.
            let exchange3 = read_exchange_for_already_sent_request(
                conn,
                &req3,
                &pool,
                BackendId::from_index(0),
            )
            .await
            .unwrap();
            assert_eq!(exchange3.status_code(), Some(StatusCode::new(220)));
            let mut client_writer_mut = &client_proxy;
            let mut w_buf = Vec::new();
            let (conn, written) = exchange3.write_for_test(&mut w_buf).await;
            assert_eq!(written, art2.len() as u64);
            write_all_tcp(
                crate::stream::write_idle::WritePolicy::Dedicated,
                client_writer_mut,
                &w_buf,
            )
            .await
            .unwrap();
            let _ = &mut client_writer_mut;
            assert!(!conn.has_pending_bytes());
            conn.complete_success();

            let (got1, got2) = reader_task.await.unwrap();
            assert_eq!(got1, art1);
            assert_eq!(got2, art2);
        }

        #[tokio::test]
        async fn spliced_passthrough_client_disconnect_mid_transfer_leaves_conn_incomplete() {
            let mut art_head = b"220 0 <abort@test>\r\n".to_vec();
            art_head.extend(std::iter::repeat_n(b'Q', 64 * 1024));
            let chunk = vec![b'Q'; 256 * 1024];
            let mut tail = vec![b'Q'; 256 * 1024];
            tail.extend_from_slice(TERMINATOR);

            let port = spawn_custom_response_server(
                vec![art_head, chunk.clone(), chunk.clone(), chunk, tail],
                Some(std::time::Duration::from_millis(25)),
            )
            .await;
            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let request = RequestContext::parse(b"ARTICLE <abort@test>\r\n").unwrap();
            request.send_to(conn.stream_mut()).await.unwrap();

            let (client_proxy, mut client_peer) = loopback_pair().await;
            let pool = test_pool(256 * 1024);
            let Some(pipe) = pool.acquire_splice_pipe() else {
                return;
            };
            let cursor = SplicedBackendCursor::new(pipe);

            // Read only a small prefix and immediately close client socket before chunk 2 arrives.
            let killer = tokio::spawn(async move {
                let mut prefix = [0u8; 64];
                client_peer.read_exact(&mut prefix).await.unwrap();
                drop(client_peer);
            });

            let res = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: SplicedConnection::from_parts(conn, cursor),
                client_tcp: (&client_proxy).into(),
                request: &request,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await;
            killer.await.unwrap();

            let Err(err) = res else {
                panic!("expected AfterClientDelivery disconnect error");
            };
            let SplicedForwardError::AfterClientDelivery {
                conn,
                error,
                progress,
            } = *err
            else {
                panic!("expected AfterClientDelivery");
            };
            assert!(progress.backend_bytes_read.as_u64() > 0);
            assert!(
                matches!(
                    error,
                    crate::session::response_transfer::ResponseTransferError::ClientDisconnect(_)
                ),
                "expected ClientDisconnect, got {error}"
            );
            assert!(!conn.response_is_complete());
            conn.fail_client();
        }

        #[tokio::test]
        async fn spliced_passthrough_exercises_multiple_tee_passes_from_single_splice() {
            let body_len = 16 * 1024usize;
            let mut full = b"220 0 <partial-tee@test>\r\n".to_vec();
            for i in 0..body_len {
                full.push(b'a'.wrapping_add((i % 26) as u8));
            }
            full.extend_from_slice(TERMINATOR);

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (written_tx, written_rx) = tokio::sync::oneshot::channel::<()>();
            let server_full = full.clone();
            tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                w.write_all(b"200 Ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                let mut written_tx = Some(written_tx);
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if let Some(req) = RequestContext::parse(line.as_bytes()) {
                        match req.kind() {
                            crate::protocol::RequestKind::Compress => {
                                w.write_all(b"500 Not supported\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Mode => {
                                w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Date => {
                                w.write_all(b"111 20260520000000\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Article => {
                                w.write_all(&server_full).await.unwrap();
                                if let Some(tx) = written_tx.take() {
                                    let _ = tx.send(());
                                }
                            }
                            crate::protocol::RequestKind::Quit => {
                                let _ = w.write_all(b"205 Goodbye\r\n").await;
                                break;
                            }
                            _ => {}
                        }
                    }
                    line.clear();
                }
            });
            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let request = RequestContext::parse(b"ARTICLE <partial-tee@test>\r\n").unwrap();
            request.send_to(conn.stream_mut()).await.unwrap();
            written_rx.await.unwrap();

            let (client_proxy, mut client_peer) = loopback_pair().await;
            let small_pool = test_pool(1024);
            let Some(mut pipe) = small_pool.acquire_splice_pipe() else {
                return;
            };
            // Pull more bytes than small_pool's 1 KiB scan_buf read_limit in one splice_from_tcp,
            // so even a 1-page (4 KiB) pipe exercises multiple tee passes.
            let spliced = {
                let backend_tcp = conn.stream_mut().as_tcp_stream().unwrap();
                pipe.splice_from_tcp(backend_tcp, 64 * 1024).await.unwrap()
            };
            assert!(
                spliced > small_pool.buffer_size_bytes(),
                "expected single splice ({spliced}) to exceed scan_buf read_limit ({})",
                small_pool.buffer_size_bytes()
            );
            let cursor = SplicedBackendCursor::new(pipe);

            let full_len = full.len();
            let read_task = tokio::spawn(async move {
                let mut out = vec![0u8; full_len];
                client_peer.read_exact(&mut out).await.unwrap();
                out
            });

            let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: SplicedConnection::from_parts(conn, cursor),
                client_tcp: (&client_proxy).into(),
                request: &request,
                pool: &small_pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("partial-tee splice must succeed"));

            let SplicedForwardOutcome::Forwarded {
                conn,
                status_code,
                bytes_written,
                bytes_received,
                ..
            } = outcome
            else {
                panic!("expected Forwarded");
            };
            assert_eq!(status_code, StatusCode::new(220));
            assert_eq!(bytes_written.as_u64(), full.len() as u64);
            assert_eq!(bytes_received.as_u64(), full.len() as u64);
            assert!(conn.is_empty());
            let CleanGuardOutcome::Clean(conn) = conn.into_clean_guard(&small_pool) else {
                panic!("empty splice connection");
            };
            conn.complete_success();

            assert_eq!(read_task.await.unwrap(), full);
        }

        #[tokio::test]
        async fn spliced_passthrough_initial_syscall_denial_latches_and_falls_back_cleanly() {
            let full = b"220 0 <seccomp-fallback@test>\r\nhello world\r\n.\r\n".to_vec();
            let port = spawn_custom_response_server(vec![full.clone()], None).await;
            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();

            // Case 1: splice_from_tcp denied with EPERM (pipe remains empty) -> reads from socket
            // and latches splice disabled on this pool.
            {
                let mut conn = provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let request =
                    RequestContext::parse(b"ARTICLE <seccomp-fallback@test>\r\n").unwrap();
                request.send_to(conn.stream_mut()).await.unwrap();

                let (client_proxy, _client_peer) = loopback_pair().await;
                let pool = test_pool(64 * 1024);
                let Some(pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                let mut cursor = SplicedBackendCursor::new(pipe);
                cursor.injected_initial_refill_error =
                    Some(std::io::Error::from(rustix::io::Errno::PERM));

                let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, cursor),
                    client_tcp: (&client_proxy).into(),
                    request: &request,
                    pool: &pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await
                .unwrap_or_else(|_| panic!("EPERM must fall back cleanly"));

                let SplicedForwardOutcome::FallbackExchange(exchange) = outcome else {
                    panic!("expected FallbackExchange");
                };
                assert_eq!(exchange.status_code(), Some(StatusCode::new(220)));
                let mut out = Vec::new();
                let (conn, written) = exchange.write_for_test(&mut out).await;
                assert_eq!(written, full.len() as u64);
                assert_eq!(out, full);
                conn.complete_success();
                assert!(
                    pool.acquire_splice_pipe().is_none(),
                    "EPERM must permanently disable splice pipe acquisition on this pool"
                );
            }

            // Case 2: tee denied with EINVAL after splice_from_tcp pulled bytes into p1 -> drains
            // p1 without retiring the connection and latches the pool disabled.
            {
                let mut conn = provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let request =
                    RequestContext::parse(b"ARTICLE <seccomp-fallback@test>\r\n").unwrap();
                request.send_to(conn.stream_mut()).await.unwrap();

                let (client_proxy, _client_peer) = loopback_pair().await;
                let pool = test_pool(64 * 1024);
                let Some(mut pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                let spliced = pipe
                    .splice_from_tcp(conn.stream_mut().as_tcp_stream().unwrap(), 64 * 1024)
                    .await
                    .unwrap();
                assert!(spliced > 0);
                let mut cursor = SplicedBackendCursor::new(pipe);
                cursor.injected_initial_refill_error =
                    Some(std::io::Error::from(rustix::io::Errno::INVAL));

                let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, cursor),
                    client_tcp: (&client_proxy).into(),
                    request: &request,
                    pool: &pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await
                .unwrap_or_else(|_| panic!("EINVAL with buffered p1 must drain and fall back"));

                let SplicedForwardOutcome::FallbackExchange(exchange) = outcome else {
                    panic!("expected FallbackExchange");
                };
                assert_eq!(exchange.status_code(), Some(StatusCode::new(220)));
                let mut out = Vec::new();
                let (conn, written) = exchange.write_for_test(&mut out).await;
                assert_eq!(written, full.len() as u64);
                assert_eq!(out, full);
                conn.complete_success();
                assert!(
                    pool.acquire_splice_pipe().is_none(),
                    "EINVAL must permanently disable splice pipe acquisition on this pool"
                );
            }
        }

        #[tokio::test]
        async fn spliced_passthrough_client_splice_denial_falls_back_and_latches() {
            // Case 1: splice_to_tcp denied with EPERM or EINVAL before any client bytes are written ->
            // falls back via FallbackExchange (resetting ConnectionGuard phase from Complete back
            // to InFlight) and latches splice disabled on the pool.
            for errno in [rustix::io::Errno::PERM, rustix::io::Errno::INVAL] {
                let full = b"220 0 <client-splice-deny@test>\r\nhello world\r\n.\r\n".to_vec();
                let port = spawn_custom_response_server(vec![full.clone()], None).await;
                let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .max_connections(1)
                    .build()
                    .unwrap();
                let mut conn = provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let request =
                    RequestContext::parse(b"ARTICLE <client-splice-deny@test>\r\n").unwrap();
                request.send_to(conn.stream_mut()).await.unwrap();

                let (client_proxy, _client_peer) = loopback_pair().await;
                let pool = test_pool(64 * 1024);
                let Some(pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                let mut cursor = SplicedBackendCursor::new(pipe);
                cursor.injected_client_splice_error = Some(std::io::Error::from(errno));

                let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, cursor),
                    client_tcp: (&client_proxy).into(),
                    request: &request,
                    pool: &pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await
                .unwrap_or_else(|_| panic!("{errno:?} on client splice must fall back cleanly"));

                let SplicedForwardOutcome::FallbackExchange(exchange) = outcome else {
                    panic!("expected FallbackExchange");
                };
                assert_eq!(exchange.status_code(), Some(StatusCode::new(220)));
                let mut out = Vec::new();
                let (conn, written) = exchange.write_for_test(&mut out).await;
                assert_eq!(written, full.len() as u64);
                assert_eq!(out, full);
                conn.complete_success();
                assert!(
                    pool.acquire_splice_pipe().is_none(),
                    "{errno:?} must permanently disable splice pipe acquisition on this pool"
                );
            }

            // Case 2: splice_to_tcp denied with EPERM after a rewritten status line was already
            // written (bytes_written > 0) -> switches to write_all_tcp + discard_from_p1 for
            // remaining chunks, completes cleanly, and latches splice disabled on the pool.
            {
                let body = vec![b'Z'; 16 * 1024];
                let mut raw = b"220 12345 <client-splice-deny-rewrite@test>\r\n".to_vec();
                raw.extend_from_slice(&body);
                raw.extend_from_slice(TERMINATOR);

                let mut expected = b"220 0 <client-splice-deny-rewrite@test>\r\n".to_vec();
                expected.extend_from_slice(&body);
                expected.extend_from_slice(TERMINATOR);

                let port = spawn_custom_response_server(vec![raw.clone()], None).await;
                let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .max_connections(1)
                    .build()
                    .unwrap();

                let owner_guard = provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let mut parked = crate::pool::StatefulConnectionSession::new(owner_guard);
                parked.park();

                let request =
                    RequestContext::parse(b"ARTICLE <client-splice-deny-rewrite@test>\r\n")
                        .unwrap();
                let mut conn = provider
                    .checkout_connection_guard_for_request(&request)
                    .await
                    .unwrap()
                    .activate();
                assert!(conn.is_borrowed_stateful());
                request.send_to(conn.stream_mut()).await.unwrap();

                let (client_proxy, mut client_peer) = loopback_pair().await;
                let pool = crate::pool::BufferPool::new(BufferSize::try_new(4096).unwrap(), 8);
                let Some(pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                let mut cursor = SplicedBackendCursor::new(pipe);
                cursor.injected_client_splice_error =
                    Some(std::io::Error::from(rustix::io::Errno::PERM));

                let expected_len = expected.len();
                let read_task = tokio::spawn(async move {
                    let mut out = vec![0u8; expected_len];
                    client_peer.read_exact(&mut out).await.unwrap();
                    out
                });

                let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, cursor),
                    client_tcp: (&client_proxy).into(),
                    request: &request,
                    pool: &pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await
                .unwrap_or_else(|_| panic!("EPERM after rewritten status line must complete"));

                let SplicedForwardOutcome::Forwarded {
                    conn,
                    status_code,
                    bytes_written,
                    bytes_received,
                    ..
                } = outcome
                else {
                    panic!("expected Forwarded");
                };
                assert_eq!(status_code, StatusCode::new(220));
                assert_eq!(bytes_written.as_u64(), expected.len() as u64);
                assert_eq!(bytes_received.as_u64(), raw.len() as u64);
                assert!(conn.is_empty());
                let CleanGuardOutcome::Clean(conn) = conn.into_clean_guard(&pool) else {
                    panic!("empty splice connection");
                };
                conn.complete_success();

                parked.reclaim().await.unwrap();
                parked.finish(crate::pool::StatefulExitDisposition::RetireClient);

                let received = read_task.await.unwrap();
                assert_eq!(received, expected);
                assert!(
                    pool.acquire_splice_pipe().is_none(),
                    "EPERM must permanently disable splice pipe acquisition on this pool"
                );
            }
        }

        #[tokio::test]
        async fn spliced_passthrough_releases_scan_buffer_while_awaiting_backend() {
            // A 1-buffer pool must serve an in-flight spliced transfer without
            // holding the scan buffer across the backend body await.
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let first_chunk = b"220 0 <transient-scan@test>\r\nfirst-half\r\n".to_vec();
            let second_chunk = b"second-half\r\n.\r\n".to_vec();
            let mut expected = first_chunk.clone();
            expected.extend_from_slice(&second_chunk);

            let first_for_server = first_chunk.clone();
            let second_for_server = second_chunk.clone();
            let server_task = tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                let (r, mut w) = sock.into_split();
                w.write_all(b"200 ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if let Some(parsed) = RequestContext::parse(line.as_bytes()) {
                        match parsed.kind() {
                            crate::protocol::RequestKind::Compress => {
                                w.write_all(b"500 unsupported\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Mode => {
                                w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Date => {
                                w.write_all(b"111 20260520000000\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Article => {
                                w.write_all(&first_for_server).await.unwrap();
                                let _ = release_rx.await;
                                w.write_all(&second_for_server).await.unwrap();
                                break;
                            }
                            _ => {}
                        }
                    }
                    line.clear();
                }
            });

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let request = RequestContext::parse(b"ARTICLE <transient-scan@test>\r\n").unwrap();
            request.send_to(conn.stream_mut()).await.unwrap();

            let (client_proxy, mut client_peer) = loopback_pair().await;
            let pool = BufferPool::new(BufferSize::try_new(64 * 1024).unwrap(), 1);
            let Some(pipe) = pool.acquire_splice_pipe() else {
                return;
            };
            let cursor = SplicedBackendCursor::new(pipe);

            let forward_pool = pool.clone();
            let forward_task = tokio::spawn(async move {
                let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, cursor),
                    client_tcp: (&client_proxy).into(),
                    request: &request,
                    pool: &forward_pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await
                .unwrap_or_else(|_| panic!("transient scan buffer transfer must succeed"));
                let SplicedForwardOutcome::Forwarded {
                    conn,
                    bytes_written,
                    ..
                } = outcome
                else {
                    panic!("expected Forwarded");
                };
                assert!(conn.is_empty());
                let CleanGuardOutcome::Clean(conn) = conn.into_clean_guard(&forward_pool) else {
                    panic!("empty splice connection");
                };
                conn.complete_success();
                bytes_written
            });

            // Read the first half so we know the initial splice+tee+write finished
            // and the forwarder is now parked awaiting the second backend chunk.
            let mut got_first = vec![0u8; first_chunk.len()];
            client_peer.read_exact(&mut got_first).await.unwrap();
            assert_eq!(got_first, first_chunk);

            // While parked on the backend read, spliced passthrough uses the
            // pipe pair's own L2 scan buffer and must not allocate or hold a
            // PooledBuffer from the lazy BufferPool.
            assert_eq!(
                pool.available_buffers(),
                0,
                "SplicedBackendCursor must not allocate or hold a PooledBuffer across backend awaits"
            );

            let _ = release_tx.send(());
            let mut got_second = vec![0u8; second_chunk.len()];
            client_peer.read_exact(&mut got_second).await.unwrap();
            assert_eq!(got_second, second_chunk);

            let bytes_written = forward_task.await.unwrap();
            assert_eq!(bytes_written.as_u64(), expected.len() as u64);
            server_task.await.unwrap();
            assert_eq!(pool.available_buffers(), 0);
        }

        #[tokio::test]
        async fn spliced_passthrough_preserves_pipelined_large_articles_and_trailing_430_fallback()
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();

            let body1 = vec![b'A'; 300 * 1024];
            let body2 = vec![b'B'; 300 * 1024];
            let mut resp1 = b"222 0 <p1@test> body\r\n".to_vec();
            resp1.extend_from_slice(&body1);
            resp1.extend_from_slice(b"\r\n.\r\n");
            let mut resp2 = b"222 0 <p2@test> body\r\n".to_vec();
            resp2.extend_from_slice(&body2);
            resp2.extend_from_slice(b"\r\n.\r\n");
            let resp3 = b"430 No such article\r\n".to_vec();

            let mut wire = Vec::with_capacity(resp1.len() + resp2.len() + resp3.len());
            wire.extend_from_slice(&resp1);
            wire.extend_from_slice(&resp2);
            wire.extend_from_slice(&resp3);

            let server_task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                w.write_all(b"200 Ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.eq_ignore_ascii_case("COMPRESS DEFLATE") {
                        w.write_all(b"500 Not supported\r\n").await.unwrap();
                    } else if trimmed.eq_ignore_ascii_case("MODE READER") {
                        w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                    } else if trimmed.eq_ignore_ascii_case("BODY <p1@test>") {
                        w.write_all(&wire).await.unwrap();
                        break;
                    }
                    line.clear();
                }
            });

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let req1 = RequestContext::parse(b"BODY <p1@test>\r\n").unwrap();
            let req2 = RequestContext::parse(b"BODY <p2@test>\r\n").unwrap();
            let req3 = RequestContext::parse(b"BODY <p3@test>\r\n").unwrap();
            req1.send_to(conn.stream_mut()).await.unwrap();

            let (client_proxy, mut client_peer) = loopback_pair().await;
            let pool = BufferPool::new(BufferSize::try_new(1024 * 1024).unwrap(), 4);
            let Some(pipe) = pool.acquire_splice_pipe() else {
                return;
            };
            let cursor = SplicedBackendCursor::new(pipe);

            let exp1 = resp1.clone();
            let exp2 = resp2.clone();
            let reader_task = tokio::spawn(async move {
                let mut got1 = vec![0u8; exp1.len()];
                client_peer.read_exact(&mut got1).await.unwrap();
                assert_eq!(got1, exp1);
                let mut got2 = vec![0u8; exp2.len()];
                client_peer.read_exact(&mut got2).await.unwrap();
                assert_eq!(got2, exp2);
            });

            let outcome1 = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: SplicedConnection::from_parts(conn, cursor),
                client_tcp: (&client_proxy).into(),
                request: &req1,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("first pipelined splice must succeed"));
            let SplicedForwardOutcome::Forwarded {
                conn,
                bytes_written,
                ..
            } = outcome1
            else {
                panic!("expected Forwarded for resp1");
            };
            assert_eq!(bytes_written.as_u64(), resp1.len() as u64);
            assert_eq!(pool.available_buffers(), 0);

            let outcome2 = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn,
                client_tcp: (&client_proxy).into(),
                request: &req2,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("second pipelined splice must succeed"));
            let SplicedForwardOutcome::Forwarded {
                conn,
                bytes_written,
                ..
            } = outcome2
            else {
                panic!("expected Forwarded for resp2");
            };
            assert_eq!(bytes_written.as_u64(), resp2.len() as u64);
            assert_eq!(pool.available_buffers(), 0);

            let outcome3 = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn,
                client_tcp: (&client_proxy).into(),
                request: &req3,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("trailing 430 fallback must succeed"));
            let SplicedForwardOutcome::FallbackExchange(exchange) = outcome3 else {
                panic!("expected FallbackExchange for trailing 430");
            };
            assert_eq!(exchange.status_code(), Some(StatusCode::new(430)));
            let ObservedExchange {
                conn,
                wire_len: observed,
            } = exchange.observe_and_reuse().await.unwrap();
            assert_eq!(observed, resp3.len() as u64);
            conn.complete_success();

            reader_task.await.unwrap();
            server_task.await.unwrap();
        }

        #[tokio::test]
        async fn spliced_passthrough_preserves_malformed_next_reply_at_scan_tile_boundary() {
            const TILE_BYTES: usize = 64 * 1024;
            let status = b"222 body\r\n";

            // Case 1: unescaped `\r\n.\r\n` ends at exact 64 KiB tile boundary (0-byte suffix
            // in tile 0), followed in `p2` by non-status payload bytes.
            let mut exact_boundary = Vec::with_capacity(TILE_BYTES + 32);
            exact_boundary.extend_from_slice(status);
            exact_boundary.resize(TILE_BYTES - b"\r\n.\r\n".len(), b'x');
            exact_boundary.extend_from_slice(b"\r\n.\r\nnot-a-status\r\n.\r\n");

            // Case 2: unescaped `\r\n.\r\n` ends 2 bytes before the 64 KiB tile boundary,
            // with `"22"` inside tile 0 (plausible alone) and `"x-not-status\r\n.\r\n"` in `p2`.
            let mut split_prefix = Vec::with_capacity(TILE_BYTES + 32);
            split_prefix.extend_from_slice(status);
            split_prefix.resize(TILE_BYTES - b"\r\n.\r\n22".len(), b'y');
            split_prefix.extend_from_slice(b"\r\n.\r\n22x-not-status\r\n.\r\n");

            for (expected, first_len) in
                [(exact_boundary, TILE_BYTES), (split_prefix, TILE_BYTES - 2)]
            {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let (written_tx, written_rx) = tokio::sync::oneshot::channel();
                let wire = expected.clone();

                let server_task = tokio::spawn(async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (r, mut w) = stream.into_split();
                    w.write_all(b"200 Ready\r\n").await.unwrap();
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let trimmed = line.trim();
                        if trimmed.eq_ignore_ascii_case("COMPRESS DEFLATE") {
                            w.write_all(b"500 Not supported\r\n").await.unwrap();
                        } else if trimmed.eq_ignore_ascii_case("MODE READER") {
                            w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                        } else if trimmed.eq_ignore_ascii_case("BODY <tile@test>") {
                            w.write_all(&wire).await.unwrap();
                            w.flush().await.unwrap();
                            let _ = written_tx.send(());
                            // Keep connection open until the client finishes reading.
                            let mut eof_buf = [0u8; 1];
                            let _ = reader.read(&mut eof_buf).await;
                            break;
                        }
                        line.clear();
                    }
                });

                let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .max_connections(1)
                    .build()
                    .unwrap();
                let mut conn = provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let request = RequestContext::parse(b"BODY <tile@test>\r\n").unwrap();
                request.send_to(conn.stream_mut()).await.unwrap();
                written_rx.await.unwrap();

                let (client_proxy, mut client_peer) = loopback_pair().await;
                let pool = BufferPool::new(BufferSize::try_new(1024 * 1024).unwrap(), 2);
                let Some(pipe) = pool.acquire_splice_pipe() else {
                    return;
                };
                if pipe.capacity() < expected.len() {
                    return;
                }
                let cursor = SplicedBackendCursor::new(pipe);

                let expected_copy = expected[..first_len].to_vec();
                let reader_task = tokio::spawn(async move {
                    let mut got = vec![0u8; expected_copy.len()];
                    client_peer.read_exact(&mut got).await.unwrap();
                    assert_eq!(got, expected_copy);
                });

                let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, cursor),
                    client_tcp: (&client_proxy).into(),
                    request: &request,
                    pool: &pool,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await
                .unwrap_or_else(|_| panic!("tile-boundary splice must succeed"));

                let SplicedForwardOutcome::Forwarded {
                    conn,
                    bytes_written,
                    ..
                } = outcome
                else {
                    panic!("expected Forwarded outcome");
                };
                assert_eq!(bytes_written.as_u64(), first_len as u64);
                // TCP may leave any fraction of the next response in the socket.
                let mut conn = conn.drain_into_guard(&pool).unwrap();
                let mut tail = vec![0; expected.len() - first_len];
                tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    conn.stream_mut().read_exact(&mut tail),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(tail, expected[first_len..]);
                drop(conn);

                reader_task.await.unwrap();
                drop(provider);
                server_task.await.unwrap();
            }
        }

        #[tokio::test]
        async fn spliced_passthrough_preserves_pipelined_response_starting_at_scan_tile_boundary() {
            const TILE_BYTES: usize = 64 * 1024;
            let status = b"222 body\r\n";

            // First response ends at the exact 64 KiB scan tile boundary, immediately followed
            // by a second pipelined 222 response in the same `p1` splice load.
            let mut resp1 = Vec::with_capacity(TILE_BYTES);
            resp1.extend_from_slice(status);
            resp1.resize(TILE_BYTES - b"\r\n.\r\n".len(), b'z');
            resp1.extend_from_slice(b"\r\n.\r\n");
            assert_eq!(resp1.len(), TILE_BYTES);

            let resp2 = b"222 0 <next@test> body\r\nnext payload\r\n.\r\n".to_vec();
            let mut wire = Vec::with_capacity(resp1.len() + resp2.len());
            wire.extend_from_slice(&resp1);
            wire.extend_from_slice(&resp2);

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (written_tx, written_rx) = tokio::sync::oneshot::channel();

            let server_task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                w.write_all(b"200 Ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.eq_ignore_ascii_case("COMPRESS DEFLATE") {
                        w.write_all(b"500 Not supported\r\n").await.unwrap();
                    } else if trimmed.eq_ignore_ascii_case("MODE READER") {
                        w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                    } else if trimmed.eq_ignore_ascii_case("BODY <tile1@test>") {
                        w.write_all(&wire).await.unwrap();
                        w.flush().await.unwrap();
                        let _ = written_tx.send(());
                        let mut eof_buf = [0u8; 1];
                        let _ = reader.read(&mut eof_buf).await;
                        break;
                    }
                    line.clear();
                }
            });

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let req1 = RequestContext::parse(b"BODY <tile1@test>\r\n").unwrap();
            let req2 = RequestContext::parse(b"BODY <tile2@test>\r\n").unwrap();
            req1.send_to(conn.stream_mut()).await.unwrap();
            written_rx.await.unwrap();

            let (client_proxy, mut client_peer) = loopback_pair().await;
            let pool = BufferPool::new(BufferSize::try_new(1024 * 1024).unwrap(), 2);
            let Some(pipe) = pool.acquire_splice_pipe() else {
                return;
            };
            if pipe.capacity() < resp1.len() + resp2.len() {
                return;
            }
            let cursor = SplicedBackendCursor::new(pipe);

            let exp1 = resp1.clone();
            let exp2 = resp2.clone();
            let reader_task = tokio::spawn(async move {
                let mut got1 = vec![0u8; exp1.len()];
                client_peer.read_exact(&mut got1).await.unwrap();
                assert_eq!(got1, exp1);
                let mut got2 = vec![0u8; exp2.len()];
                client_peer.read_exact(&mut got2).await.unwrap();
                assert_eq!(got2, exp2);
            });

            let outcome1 = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: SplicedConnection::from_parts(conn, cursor),
                client_tcp: (&client_proxy).into(),
                request: &req1,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("first tile-boundary pipelined splice must succeed"));
            let SplicedForwardOutcome::Forwarded {
                conn,
                bytes_written,
                ..
            } = outcome1
            else {
                panic!("expected Forwarded for resp1");
            };
            assert_eq!(bytes_written.as_u64(), resp1.len() as u64);

            let outcome2 = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn,
                client_tcp: (&client_proxy).into(),
                request: &req2,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("second tile-boundary pipelined splice must succeed"));
            let SplicedForwardOutcome::Forwarded {
                conn,
                bytes_written,
                ..
            } = outcome2
            else {
                panic!("expected Forwarded for resp2");
            };
            assert_eq!(bytes_written.as_u64(), resp2.len() as u64);
            assert!(conn.is_empty());
            let CleanGuardOutcome::Clean(conn) = conn.into_clean_guard(&pool) else {
                panic!("empty splice connection");
            };
            conn.complete_success();

            reader_task.await.unwrap();
            drop(provider);
            server_task.await.unwrap();
        }

        #[tokio::test]
        async fn scan_spliced_body_tiles_preserves_split_next_reply() {
            const TILE_BYTES: usize = 64 * 1024;
            let status = b"222 body\r\n";

            let make_tile = |suffix: &[u8]| -> Vec<u8> {
                let mut tile = Vec::with_capacity(TILE_BYTES);
                tile.extend_from_slice(status);
                tile.resize(TILE_BYTES - suffix.len(), b'x');
                tile.extend_from_slice(suffix);
                assert_eq!(tile.len(), TILE_BYTES);
                tile
            };

            let run_scan = |wire: Vec<u8>| async move {
                let pool = test_pool(1024 * 1024);
                let mut pipe = pool.acquire_splice_pipe()?;
                if pipe.capacity() < wire.len() {
                    return None;
                }
                let (mut writer, reader) = loopback_pair().await;
                let wire_len = wire.len();
                let write_task = tokio::spawn(async move {
                    writer.write_all(&wire).await.unwrap();
                    writer.flush().await.unwrap();
                });
                write_task.await.unwrap();
                let loaded = pipe.splice_from_tcp(&reader, wire_len).await.unwrap();
                assert_eq!(loaded, wire_len);
                let mut framer = MultilineFramer::default();
                let (body_to_send, complete) =
                    scan_spliced_body_tiles(&mut pipe, &mut framer).unwrap();
                let remaining = pipe.fill_scan_buf_if_short(32).unwrap().to_vec();
                Some((body_to_send, complete, remaining))
            };

            for (prefix, rest) in [
                (b"220".as_slice(), b"garbage\r\n.\r\n".as_slice()),
                (b"220\r", b"X"),
            ] {
                let mut wire = make_tile(&[b"\r\n.\r\n".as_slice(), prefix].concat());
                wire.extend_from_slice(rest);
                if let Some((sent, complete, remaining)) = run_scan(wire).await {
                    assert!(complete);
                    assert_eq!(sent, TILE_BYTES - prefix.len());
                    assert_eq!(remaining, [prefix, rest].concat());
                }
            }

            // Split right after "220" followed by " 0 <a@b>\r\n" in p2 -> accepts and preserves next reply.
            let mut case_220_sp = make_tile(b"\r\n.\r\n220");
            case_220_sp.extend_from_slice(b" 0 <a@b>\r\n");
            if let Some((sent, complete, remaining)) = run_scan(case_220_sp).await {
                assert!(complete);
                assert_eq!(sent, TILE_BYTES - b"220".len());
                assert_eq!(remaining, b"220 0 <a@b>\r\n");
            }

            // Split with "205\r\n" at end of p2 (both full 5 bytes and <5 bytes left) -> accepts.
            let mut case_205_full = make_tile(b"\r\n.\r\n");
            case_205_full.extend_from_slice(b"205\r\n");
            if let Some((sent, complete, remaining)) = run_scan(case_205_full).await {
                assert!(complete);
                assert_eq!(sent, TILE_BYTES);
                assert_eq!(remaining, b"205\r\n");
            }

            let mut case_205_short = make_tile(b"\r\n.\r\n20");
            case_205_short.extend_from_slice(b"5\r\n");
            if let Some((sent, complete, remaining)) = run_scan(case_205_short).await {
                assert!(complete);
                assert_eq!(sent, TILE_BYTES - b"20".len());
                assert_eq!(remaining, b"205\r\n");
            }

            // Positive control: response ends p2 with no trailing bytes -> accepts.
            let control = b"222 body\r\nbody\r\n.\r\n".to_vec();
            let control_len = control.len();
            if let Some((sent, complete, remaining)) = run_scan(control).await {
                assert!(complete);
                assert_eq!(sent, control_len);
                assert!(remaining.is_empty());
            }
        }

        #[tokio::test]
        async fn spliced_passthrough_hands_off_incomplete_pooled_pending_prefix() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (written_tx, written_rx) = tokio::sync::oneshot::channel();

            let mut resp1 = b"222 0 <handoff1@test> body\r\n".to_vec();
            resp1.extend(std::iter::repeat_n(b'P', 700 * 1024));
            resp1.extend_from_slice(b"\r\n.\r\n");
            let prefix_len = 256 * 1024;
            let resp1_tail = resp1[prefix_len..].to_vec();

            let mut resp2 = b"222 0 <handoff2@test> body\r\n".to_vec();
            resp2.extend(std::iter::repeat_n(b'Q', 200 * 1024));
            resp2.extend_from_slice(b"\r\n.\r\n");

            let mut wire = Vec::with_capacity(resp1_tail.len() + resp2.len());
            wire.extend_from_slice(&resp1_tail);
            wire.extend_from_slice(&resp2);

            let server_task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                w.write_all(b"200 Ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.eq_ignore_ascii_case("COMPRESS DEFLATE") {
                        w.write_all(b"500 Not supported\r\n").await.unwrap();
                    } else if trimmed.eq_ignore_ascii_case("MODE READER") {
                        w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                    } else if trimmed.eq_ignore_ascii_case("BODY <handoff1@test>") {
                        w.write_all(&wire).await.unwrap();
                        w.flush().await.unwrap();
                        let _ = written_tx.send(());
                        let mut eof_buf = [0u8; 1];
                        let _ = reader.read(&mut eof_buf).await;
                        break;
                    }
                    line.clear();
                }
            });

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let req1 = RequestContext::parse(b"BODY <handoff1@test>\r\n").unwrap();
            let req2 = RequestContext::parse(b"BODY <handoff2@test>\r\n").unwrap();
            req1.send_to(conn.stream_mut()).await.unwrap();
            written_rx.await.unwrap();

            let pool = BufferPool::new(BufferSize::try_new(1024 * 1024).unwrap(), 2);
            let mut prefix_buf = pool.acquire();
            prefix_buf.copy_from_slice(&resp1[..prefix_len]);
            conn.stream_mut()
                .queue_pooled_pending_bytes_first(prefix_buf, 0..prefix_len)
                .unwrap();
            assert!(conn.has_pending_bytes());

            let (client_proxy, mut client_peer) = loopback_pair().await;
            let Some(pipe) = pool.acquire_splice_pipe() else {
                return;
            };
            let cursor = SplicedBackendCursor::new(pipe);

            let exp1 = resp1.clone();
            let exp2 = resp2.clone();
            let reader_task = tokio::spawn(async move {
                let mut got1 = vec![0u8; exp1.len()];
                client_peer.read_exact(&mut got1).await.unwrap();
                assert_eq!(got1, exp1);
                let mut got2 = vec![0u8; exp2.len()];
                client_peer.read_exact(&mut got2).await.unwrap();
                assert_eq!(got2, exp2);
            });

            let outcome1 = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: SplicedConnection::from_parts(conn, cursor),
                client_tcp: (&client_proxy).into(),
                request: &req1,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("pending-prefix handoff splice must succeed"));
            let SplicedForwardOutcome::Forwarded {
                conn,
                bytes_written,
                ..
            } = outcome1
            else {
                panic!("expected Forwarded for handoff resp1");
            };
            assert_eq!(bytes_written.as_u64(), resp1.len() as u64);
            assert!(!conn.has_pending_bytes());

            let outcome2 = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn,
                client_tcp: (&client_proxy).into(),
                request: &req2,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("subsequent pipelined splice must succeed"));
            let SplicedForwardOutcome::Forwarded {
                conn,
                bytes_written,
                ..
            } = outcome2
            else {
                panic!("expected Forwarded for resp2");
            };
            assert_eq!(bytes_written.as_u64(), resp2.len() as u64);
            assert!(conn.is_empty());
            let CleanGuardOutcome::Clean(conn) = conn.into_clean_guard(&pool) else {
                panic!("empty splice connection");
            };
            conn.complete_success();

            reader_task.await.unwrap();
            drop(provider);
            server_task.await.unwrap();
        }

        #[tokio::test]
        async fn spliced_passthrough_falls_back_for_complete_pending_response() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server_task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                w.write_all(b"200 Ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    if trimmed.eq_ignore_ascii_case("COMPRESS DEFLATE") {
                        w.write_all(b"500 Not supported\r\n").await.unwrap();
                    } else if trimmed.eq_ignore_ascii_case("MODE READER") {
                        w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                    }
                    line.clear();
                }
            });

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let pool = BufferPool::new(BufferSize::try_new(1024 * 1024).unwrap(), 2);
            let resp = b"222 0 <complete@test> body\r\ncomplete\r\n.\r\n";
            let mut pending = pool.acquire();
            pending.copy_from_slice(resp);
            conn.stream_mut()
                .queue_pooled_pending_bytes_first(pending, 0..resp.len())
                .unwrap();

            let (client_proxy, _client_peer) = loopback_pair().await;
            let Some(pipe) = pool.acquire_splice_pipe() else {
                return;
            };
            let cursor = SplicedBackendCursor::new(pipe);
            let request = RequestContext::parse(b"BODY <complete@test>\r\n").unwrap();

            let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: SplicedConnection::from_parts(conn, cursor),
                client_tcp: (&client_proxy).into(),
                request: &request,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .unwrap_or_else(|_| panic!("complete pending fallback must succeed"));
            let SplicedForwardOutcome::FallbackExchange(exchange) = outcome else {
                panic!("expected FallbackExchange for complete pending response");
            };
            assert_eq!(exchange.status_code(), Some(StatusCode::new(222)));
            exchange.fail_backend();
            drop(provider);
            server_task.await.unwrap();
        }

        #[tokio::test]
        async fn spliced_passthrough_times_out_silent_backend_before_client_delivery() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server_task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                w.write_all(b"200 Ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if let Some(req) = RequestContext::parse(line.as_bytes()) {
                        match req.kind() {
                            crate::protocol::RequestKind::Compress => {
                                w.write_all(b"500 Not supported\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Mode => {
                                w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Article => {
                                std::future::pending::<()>().await;
                            }
                            _ => {}
                        }
                    }
                    line.clear();
                }
            });

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let request = RequestContext::parse(b"ARTICLE <silent-splice@test>\r\n").unwrap();
            request.send_to(conn.stream_mut()).await.unwrap();

            let (client_proxy, client_peer) = loopback_pair().await;
            let pool = test_pool(8192);
            let pipe = pool.acquire_splice_pipe().expect("linux splice pipe");
            let cursor = SplicedBackendCursor::new(pipe);
            tokio::time::pause();

            let started = tokio::time::Instant::now();
            let err = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: SplicedConnection::from_parts(conn, cursor),
                client_tcp: (&client_proxy).into(),
                request: &request,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .err()
            .expect("silent spliced backend must time out waiting for status line");
            let elapsed = started.elapsed();

            assert!(
                elapsed >= crate::constants::timeout::BACKEND_READ
                    && elapsed
                        < crate::constants::timeout::BACKEND_READ
                            + std::time::Duration::from_secs(1),
                "silent spliced backend should time out at BACKEND_READ, elapsed={elapsed:?}"
            );
            let SplicedForwardError::BeforeClientDelivery { conn, .. } = *err else {
                panic!("expected BeforeClientDelivery on silent splice timeout");
            };
            let mut probe = [0u8; 16];
            assert!(
                matches!(
                    client_peer.try_read(&mut probe),
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                ),
                "timed-out splice status wait must leave client unwritten"
            );
            conn.fail_backend();
            server_task.abort();
        }

        #[tokio::test]
        async fn spliced_passthrough_partial_status_preserves_deadline_across_fallback() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (sent_tx, sent_rx) = tokio::sync::oneshot::channel::<()>();
            let server_task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                w.write_all(b"200 Ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if let Some(req) = RequestContext::parse(line.as_bytes()) {
                        match req.kind() {
                            crate::protocol::RequestKind::Compress => {
                                w.write_all(b"500 Not supported\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Mode => {
                                w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Article => {
                                w.write_all(b"220 0 ").await.unwrap();
                                w.flush().await.unwrap();
                                let _ = sent_tx.send(());
                                std::future::pending::<()>().await;
                                break;
                            }
                            _ => {}
                        }
                    }
                    line.clear();
                }
            });

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let request = RequestContext::parse(b"ARTICLE <partial-splice@test>\r\n").unwrap();
            request.send_to(conn.stream_mut()).await.unwrap();
            sent_rx.await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;

            let (client_proxy, client_peer) = loopback_pair().await;
            let pool = test_pool(8192);
            let pipe = pool.acquire_splice_pipe().expect("linux splice pipe");
            let cursor = SplicedBackendCursor::new(pipe);
            tokio::time::pause();

            let remaining = crate::constants::timeout::BACKEND_READ
                .saturating_sub(std::time::Duration::from_secs(10));
            let status_deadline =
                StatusLineDeadline::from_now_within(Some(tokio::time::Instant::now() + remaining));

            let started = tokio::time::Instant::now();
            let err = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: SplicedConnection::from_parts(conn, cursor),
                client_tcp: (&client_proxy).into(),
                request: &request,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline,
            })
            .await
            .err()
            .expect("stalled partial spliced status must time out across fallback");
            let elapsed = started.elapsed();

            assert!(
                elapsed >= remaining && elapsed < remaining + std::time::Duration::from_secs(1),
                "splice fallback must preserve original deadline ({remaining:?}), elapsed={elapsed:?}"
            );
            let SplicedForwardError::BeforeClientDelivery { error, .. } = *err else {
                panic!("expected BeforeClientDelivery on partial splice timeout");
            };
            assert!(
                error.to_string().contains("6 bytes"),
                "expected fallback status timeout after 6 buffered bytes, got: {error}"
            );
            let mut probe = [0u8; 16];
            assert!(
                matches!(
                    client_peer.try_read(&mut probe),
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock
                ),
                "partial splice status timeout must leave client unwritten"
            );
            server_task.abort();
        }

        #[tokio::test]
        async fn spliced_passthrough_ends_status_deadline_before_slow_body() {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (first_sent_tx, first_sent_rx) = tokio::sync::oneshot::channel::<()>();
            let (send_mid_tx, send_mid_rx) = tokio::sync::oneshot::channel::<()>();
            let (send_second_tx, send_second_rx) = tokio::sync::oneshot::channel::<()>();
            let first_chunk = b"220 0 <slowbody-splice@test>\r\nfirst line\r\n".to_vec();
            let min_bytes =
                usize::try_from(crate::constants::timeout::BACKEND_BODY_MIN_PROGRESS_BYTES)
                    .unwrap();
            let mid_chunk = vec![b'a'; min_bytes];
            let second_chunk = b"\r\nlate body line\r\n.\r\n".to_vec();
            let first_for_server = first_chunk.clone();
            let mid_for_server = mid_chunk.clone();
            let second_for_server = second_chunk.clone();

            let server_task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                w.write_all(b"200 Ready\r\n").await.unwrap();
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    if let Some(req) = RequestContext::parse(line.as_bytes()) {
                        match req.kind() {
                            crate::protocol::RequestKind::Compress => {
                                w.write_all(b"500 Not supported\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Mode => {
                                w.write_all(b"200 Posting allowed\r\n").await.unwrap();
                            }
                            crate::protocol::RequestKind::Article => {
                                w.write_all(&first_for_server).await.unwrap();
                                w.flush().await.unwrap();
                                let _ = first_sent_tx.send(());
                                let _ = send_mid_rx.await;
                                w.write_all(&mid_for_server).await.unwrap();
                                w.flush().await.unwrap();
                                let _ = send_second_rx.await;
                                w.write_all(&second_for_server).await.unwrap();
                                w.flush().await.unwrap();
                                break;
                            }
                            _ => {}
                        }
                    }
                    line.clear();
                }
            });

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let request = RequestContext::parse(b"ARTICLE <slowbody-splice@test>\r\n").unwrap();
            request.send_to(conn.stream_mut()).await.unwrap();
            first_sent_rx.await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;

            let (client_proxy, mut client_peer) = loopback_pair().await;
            let pool = test_pool(8192);
            let pipe = pool.acquire_splice_pipe().expect("linux splice pipe");
            let cursor = SplicedBackendCursor::new(pipe);
            tokio::time::pause();

            let pool_for_task = pool.clone();
            let forward_task = tokio::spawn(async move {
                let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                    conn: SplicedConnection::from_parts(conn, cursor),
                    client_tcp: (&client_proxy).into(),
                    request: &request,
                    pool: &pool_for_task,
                    backend_id: BackendId::from_index(0),
                    sample_timing: false,
                    status_deadline: StatusLineDeadline::default_backend_read(),
                })
                .await
                .expect("slow body with progress after valid spliced status must not time out");
                let SplicedForwardOutcome::Forwarded {
                    conn, status_code, ..
                } = outcome
                else {
                    panic!("expected Forwarded");
                };
                assert_eq!(status_code, StatusCode::new(220));
                let CleanGuardOutcome::Clean(conn) = conn.into_clean_guard(&pool_for_task) else {
                    panic!("empty splice connection");
                };
                conn.complete_success();
            });

            let mut got_first = vec![0u8; first_chunk.len()];
            client_peer.read_exact(&mut got_first).await.unwrap();
            assert_eq!(got_first, first_chunk);

            // Advance past BACKEND_READ in total while meeting the body progress window.
            // Resume virtual time around real loopback TCP I/O so Tokio does not
            // auto-advance the paused clock to the 30s body timeout during epoll waits.
            let gap = crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW * 2 / 3;
            tokio::time::sleep(gap).await;
            tokio::time::resume();
            let _ = send_mid_tx.send(());
            let mut got_mid = vec![0u8; mid_chunk.len()];
            client_peer.read_exact(&mut got_mid).await.unwrap();
            assert_eq!(got_mid, mid_chunk);

            tokio::time::pause();
            tokio::time::sleep(gap).await;
            tokio::time::resume();
            let _ = send_second_tx.send(());

            let mut got_second = vec![0u8; second_chunk.len()];
            client_peer.read_exact(&mut got_second).await.unwrap();
            assert_eq!(got_second, second_chunk);

            forward_task.await.unwrap();
            server_task.await.unwrap();
        }

        #[tokio::test]
        async fn spliced_connection_refuses_clean_guard_while_pipe_holds_unread_bytes() {
            let first = b"220 0 <first@test>\r\nbody\r\n.\r\n";
            let second = b"430 No such article\r\n";
            let mut combined = first.to_vec();
            combined.extend_from_slice(second);
            let port = spawn_custom_response_server(vec![combined], None).await;
            let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(2)
                .build()
                .unwrap();
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let req1 = RequestContext::parse(b"ARTICLE <first@test>\r\n").unwrap();
            req1.send_to(conn.stream_mut()).await.unwrap();

            let (client_proxy, mut client_peer) = loopback_pair().await;
            let pool = test_pool(64 * 1024);
            let SplicedAcquireOutcome::Acquired(spliced) = SplicedConnection::acquire(conn, &pool)
            else {
                return;
            };

            let read_task = tokio::spawn(async move {
                let mut out = vec![0u8; first.len()];
                client_peer.read_exact(&mut out).await.unwrap();
                out
            });

            let outcome = forward_spliced_passthrough_response(SplicedForwardRequest {
                conn: spliced,
                client_tcp: (&client_proxy).into(),
                request: &req1,
                pool: &pool,
                backend_id: BackendId::from_index(0),
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            .expect("first spliced response must succeed");
            assert_eq!(read_task.await.unwrap(), first);

            let SplicedForwardOutcome::Forwarded { conn, .. } = outcome else {
                panic!("expected Forwarded");
            };
            assert!(!conn.is_empty());

            // Cannot detach the guard while the pipe holds unread bytes.
            let CleanGuardOutcome::Dirty(dirty) = conn.into_clean_guard(&pool) else {
                panic!("non-empty spliced connection must not yield a clean guard");
            };
            // Draining restores every unread byte into the exact same guard.
            let mut restored = dirty.drain_into_guard(&pool).unwrap();
            let mut tail = vec![0u8; second.len()];
            restored.stream_mut().read_exact(&mut tail).await.unwrap();
            assert_eq!(tail, second);
            restored.fail_client();
        }
    }

    pub(crate) mod tls_passthrough_tests {
        use crate::pool::DeadpoolConnectionProvider;
        use crate::tls::TlsConfig;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;
        use tokio::net::{TcpListener, TcpStream};
        use tokio_rustls::TlsAcceptor;

        const TEST_CERT_DER: &[u8] = &[
            0x30, 0x82, 0x01, 0x7f, 0x30, 0x82, 0x01, 0x25, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02,
            0x14, 0x3b, 0x93, 0xbd, 0xe9, 0x0e, 0x0a, 0x66, 0x8c, 0x89, 0xa5, 0x12, 0x33, 0x8b,
            0x13, 0x6b, 0xb8, 0xc0, 0x2f, 0x71, 0xdf, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48,
            0xce, 0x3d, 0x04, 0x03, 0x02, 0x30, 0x14, 0x31, 0x12, 0x30, 0x10, 0x06, 0x03, 0x55,
            0x04, 0x03, 0x0c, 0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x30,
            0x20, 0x17, 0x0d, 0x32, 0x36, 0x31, 0x32, 0x30, 0x34, 0x30, 0x31, 0x31, 0x37, 0x30,
            0x34, 0x5a, 0x18, 0x0f, 0x32, 0x31, 0x32, 0x36, 0x31, 0x31, 0x31, 0x30, 0x30, 0x31,
            0x31, 0x37, 0x30, 0x34, 0x5a, 0x30, 0x14, 0x31, 0x12, 0x30, 0x10, 0x06, 0x03, 0x55,
            0x04, 0x03, 0x0c, 0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x30,
            0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
            0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0x06, 0x1f,
            0x2b, 0xbb, 0xaa, 0xda, 0x90, 0x76, 0x00, 0xe9, 0x04, 0xe8, 0x0a, 0xbf, 0x24, 0x65,
            0xac, 0x7f, 0xef, 0x80, 0x19, 0x8e, 0x14, 0x0e, 0xe4, 0x47, 0x6e, 0x0d, 0x9e, 0x72,
            0x41, 0xb6, 0x1a, 0xc6, 0x90, 0x7c, 0x09, 0x10, 0x43, 0x72, 0x04, 0x74, 0xc5, 0xde,
            0xe0, 0x6e, 0x3e, 0xda, 0x08, 0x53, 0x8e, 0xa1, 0xc6, 0x0d, 0xeb, 0x10, 0x3b, 0x74,
            0x8d, 0x18, 0x94, 0xf4, 0xcd, 0xe6, 0xa3, 0x53, 0x30, 0x51, 0x30, 0x1d, 0x06, 0x03,
            0x55, 0x1d, 0x0e, 0x04, 0x16, 0x04, 0x14, 0x4a, 0xf5, 0xbe, 0x2b, 0x10, 0xcc, 0x5d,
            0x17, 0x76, 0xc0, 0x0b, 0xa6, 0x9c, 0xf2, 0x25, 0x5e, 0x4b, 0x40, 0x85, 0x26, 0x30,
            0x1f, 0x06, 0x03, 0x55, 0x1d, 0x23, 0x04, 0x18, 0x30, 0x16, 0x80, 0x14, 0x4a, 0xf5,
            0xbe, 0x2b, 0x10, 0xcc, 0x5d, 0x17, 0x76, 0xc0, 0x0b, 0xa6, 0x9c, 0xf2, 0x25, 0x5e,
            0x4b, 0x40, 0x85, 0x26, 0x30, 0x0f, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff,
            0x04, 0x05, 0x30, 0x03, 0x01, 0x01, 0xff, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48,
            0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x48, 0x00, 0x30, 0x45, 0x02, 0x20, 0x7a, 0xab,
            0xdb, 0x2d, 0x83, 0x23, 0x15, 0x19, 0x0e, 0x10, 0xbe, 0xf9, 0x1f, 0x66, 0x5d, 0x89,
            0xac, 0xa7, 0x63, 0x6b, 0xb5, 0x96, 0x10, 0x2e, 0xd5, 0x85, 0xb1, 0x15, 0xe8, 0xe4,
            0xaa, 0x22, 0x02, 0x21, 0x00, 0x92, 0xf3, 0xb4, 0x92, 0x8c, 0xd3, 0xdf, 0xa9, 0x87,
            0xae, 0x78, 0x6f, 0xc5, 0x99, 0x14, 0x61, 0xb7, 0xc2, 0x7d, 0x83, 0xbf, 0xe4, 0x75,
            0x10, 0xab, 0xd5, 0x14, 0x22, 0xb9, 0xad, 0x00, 0x89,
        ];

        const TEST_KEY_DER: &[u8] = &[
            0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce,
            0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04,
            0x6d, 0x30, 0x6b, 0x02, 0x01, 0x01, 0x04, 0x20, 0xce, 0x64, 0x49, 0xe0, 0xe4, 0xdc,
            0xba, 0xe4, 0xcd, 0xe8, 0xed, 0xb4, 0x7e, 0x13, 0x69, 0x3c, 0xcf, 0xab, 0x50, 0x2b,
            0x43, 0xd0, 0x6e, 0x52, 0x7f, 0x3b, 0xcb, 0x07, 0xf0, 0x48, 0x54, 0xb9, 0xa1, 0x44,
            0x03, 0x42, 0x00, 0x04, 0x06, 0x1f, 0x2b, 0xbb, 0xaa, 0xda, 0x90, 0x76, 0x00, 0xe9,
            0x04, 0xe8, 0x0a, 0xbf, 0x24, 0x65, 0xac, 0x7f, 0xef, 0x80, 0x19, 0x8e, 0x14, 0x0e,
            0xe4, 0x47, 0x6e, 0x0d, 0x9e, 0x72, 0x41, 0xb6, 0x1a, 0xc6, 0x90, 0x7c, 0x09, 0x10,
            0x43, 0x72, 0x04, 0x74, 0xc5, 0xde, 0xe0, 0x6e, 0x3e, 0xda, 0x08, 0x53, 0x8e, 0xa1,
            0xc6, 0x0d, 0xeb, 0x10, 0x3b, 0x74, 0x8d, 0x18, 0x94, 0xf4, 0xcd, 0xe6,
        ];

        pub(crate) fn test_tls_acceptor() -> TlsAcceptor {
            let certs = vec![CertificateDer::from(TEST_CERT_DER)];
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(TEST_KEY_DER));
            let config = rustls::ServerConfig::builder_with_provider(
                crate::tls::TlsManager::optimized_ring_provider(),
            )
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .expect("server config");
            TlsAcceptor::from(Arc::new(config))
        }

        pub(crate) async fn tls_connection_pair() -> (
            crate::pool::ConnectionGuard,
            tokio_rustls::server::TlsStream<TcpStream>,
        ) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let acceptor = test_tls_acceptor();

            let server_task = tokio::spawn(async move {
                let (tcp, _) = listener.accept().await.unwrap();
                tcp.set_nodelay(true).unwrap();
                let mut tls = acceptor.accept(tcp).await.unwrap();
                tls.write_all(b"200 Ready\r\n").await.unwrap();
                tls.flush().await.unwrap();
                // A scheduling gap between probes does not mean setup is finished.
                use tokio::io::{AsyncBufReadExt, BufReader};
                let mut reader = BufReader::new(&mut tls);
                for (command, reply) in [
                    ("MODE READER", "200 Posting allowed\r\n"),
                    ("COMPRESS DEFLATE", "500 Not supported\r\n"),
                ] {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    assert_eq!(line.trim_end(), command);
                    reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
                    reader.get_mut().flush().await.unwrap();
                }
                tls
            });

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .tls_config(
                    TlsConfig::builder()
                        .enabled(true)
                        .verify_cert(false)
                        .build(),
                )
                .build()
                .unwrap();
            let conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let server_tls = server_task.await.unwrap();
            (conn, server_tls)
        }

        #[tokio::test]
        async fn tls_stream_async_read_write_and_close_notify() {
            use tokio::io::AsyncReadExt;

            let (mut conn, mut server) = tls_connection_pair().await;
            let server_task = tokio::spawn(async move {
                let mut req = [0u8; 64];
                let n = server.read(&mut req).await.unwrap();
                assert_eq!(&req[..n], b"STAT <ping@example>\r\n");
                server.write_all(b"223 0 <ping@example>\r\n").await.unwrap();
                server.flush().await.unwrap();
                server.shutdown().await.unwrap();
            });

            conn.stream_mut()
                .write_all(b"STAT <ping@example>\r\n")
                .await
                .unwrap();
            conn.stream_mut().flush().await.unwrap();

            let mut resp = Vec::new();
            let mut chunk = [0u8; 64];
            loop {
                let n = conn.stream_mut().read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                resp.extend_from_slice(&chunk[..n]);
            }
            assert_eq!(resp, b"223 0 <ping@example>\r\n");
            server_task.await.unwrap();
        }
    }

    mod streaming_phase_timing_tests {
        use super::*;
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tokio::io::AsyncWrite;

        struct DelayedWriter {
            delay_per_write: std::time::Duration,
            pending_sleep: Option<Pin<Box<tokio::time::Sleep>>>,
            written: Vec<u8>,
            on_write: Option<tokio::sync::mpsc::UnboundedSender<()>>,
        }

        impl DelayedWriter {
            fn new(delay_per_write: std::time::Duration) -> Self {
                Self {
                    delay_per_write,
                    pending_sleep: None,
                    written: Vec::new(),
                    on_write: None,
                }
            }

            fn with_ack(
                delay_per_write: std::time::Duration,
                on_write: tokio::sync::mpsc::UnboundedSender<()>,
            ) -> Self {
                Self {
                    delay_per_write,
                    pending_sleep: None,
                    written: Vec::new(),
                    on_write: Some(on_write),
                }
            }
        }

        impl AsyncWrite for DelayedWriter {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                if !self.delay_per_write.is_zero() {
                    if self.pending_sleep.is_none() {
                        self.pending_sleep =
                            Some(Box::pin(tokio::time::sleep(self.delay_per_write)));
                    }
                    if let Some(sleep) = self.pending_sleep.as_mut() {
                        match sleep.as_mut().poll(cx) {
                            Poll::Pending => return Poll::Pending,
                            Poll::Ready(()) => self.pending_sleep = None,
                        }
                    }
                }
                self.written.extend_from_slice(buf);
                if let Some(tx) = &self.on_write {
                    let _ = tx.send(());
                }
                Poll::Ready(Ok(buf.len()))
            }

            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        async fn spawn_timed_backend(
            chunks: Vec<(std::time::Duration, Vec<u8>)>,
            mut ack_rx: Option<tokio::sync::mpsc::UnboundedReceiver<()>>,
        ) -> crate::stream::ConnectionStream {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let client_fut = tokio::net::TcpStream::connect(addr);
            let server_fut = listener.accept();
            let (client_res, server_res) = tokio::join!(client_fut, server_fut);
            let client = client_res.unwrap();
            let (mut server, _) = server_res.unwrap();

            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                for (delay, data) in chunks {
                    if let Some(rx) = ack_rx.as_mut() {
                        let _ = rx.recv().await;
                    }
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    if server.write_all(&data).await.is_err() {
                        break;
                    }
                }
            });

            crate::stream::ConnectionStream::plain(client)
        }

        #[tokio::test(start_paused = true)]
        async fn streaming_transfer_tracks_progressing_upstream_chunks_separately_from_client_writes()
         {
            let pool = make_pool();
            let request = crate::protocol::RequestContext::parse(b"BODY <timed@example>\r\n")
                .expect("valid request");
            let initial_status = b"222 0 <timed@example>\r\nfirst-line\r\n";
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(initial_status);

            let (ack_tx, ack_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut conn = spawn_timed_backend(
                vec![
                    (
                        std::time::Duration::from_millis(50),
                        b"chunk-1\r\n".to_vec(),
                    ),
                    (
                        std::time::Duration::from_millis(75),
                        b"chunk-2\r\n".to_vec(),
                    ),
                    (
                        std::time::Duration::from_millis(25),
                        b"chunk-3\r\n.\r\n".to_vec(),
                    ),
                ],
                Some(ack_rx),
            )
            .await;
            let mut writer = DelayedWriter::with_ack(std::time::Duration::from_millis(10), ack_tx);

            let stats = write_response_with_stats(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .expect("progressing transfer must succeed");

            assert_eq!(
                writer.written,
                b"222 0 <timed@example>\r\nfirst-line\r\nchunk-1\r\nchunk-2\r\nchunk-3\r\n.\r\n"
            );
            assert_eq!(
                stats.timing.upstream_body_read_wait,
                std::time::Duration::from_millis(150)
            );
            assert_eq!(
                stats.timing.client_write_wait,
                std::time::Duration::from_millis(40)
            );
        }

        #[tokio::test(start_paused = true)]
        async fn streaming_transfer_stalled_client_write_does_not_inflate_upstream_read_wait() {
            let pool = make_pool();
            let request = crate::protocol::RequestContext::parse(b"BODY <slow-client@example>\r\n")
                .expect("valid request");
            // Buffer larger than initial read stays Incomplete, so first chunk writes before reading rest.
            let initial = b"222 0 <slow-client@example>\r\nfirst-chunk-before-stall\r\n";
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(initial);

            let mut conn = spawn_timed_backend(
                vec![(std::time::Duration::ZERO, b"second-chunk\r\n.\r\n".to_vec())],
                None,
            )
            .await;
            let mut writer = DelayedWriter::new(std::time::Duration::from_secs(45));

            let stats = write_response_with_stats(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .expect("stalled downstream writer must complete cleanly");

            assert_eq!(
                writer.written,
                b"222 0 <slow-client@example>\r\nfirst-chunk-before-stall\r\nsecond-chunk\r\n.\r\n"
            );
            assert_eq!(
                stats.timing.upstream_body_read_wait,
                std::time::Duration::ZERO
            );
            assert!(stats.timing.client_write_wait >= std::time::Duration::from_secs(45));
        }

        #[tokio::test(start_paused = true)]
        async fn streaming_transfer_records_silent_and_trickling_upstream_reads_without_retiring_yet()
         {
            let pool = make_pool();
            let request = crate::protocol::RequestContext::parse(b"BODY <trickle@example>\r\n")
                .expect("valid request");
            let initial = b"222 0 <trickle@example>\r\n";
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(initial);

            let mut conn = spawn_timed_backend(
                vec![
                    (std::time::Duration::from_secs(10), b"a".to_vec()),
                    (std::time::Duration::from_secs(15), b"\r\n.\r\n".to_vec()),
                ],
                None,
            )
            .await;
            let mut writer = DelayedWriter::new(std::time::Duration::ZERO);

            let stats = write_response_with_stats(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .expect("phase timing records trickle wait without retiring yet");

            assert_eq!(writer.written, b"222 0 <trickle@example>\r\na\r\n.\r\n");
            assert_eq!(
                stats.timing.upstream_body_read_wait,
                std::time::Duration::from_secs(25)
            );
            assert_eq!(stats.timing.client_write_wait, std::time::Duration::ZERO);
        }

        #[tokio::test(start_paused = true)]
        async fn steady_upstream_progress_resets_window_across_long_transfers() {
            let pool = make_pool();
            let request = crate::protocol::RequestContext::parse(b"BODY <steady@example>\r\n")
                .expect("valid request");
            let initial = b"222 0 <steady@example>\r\n";
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(initial);

            let min_bytes =
                usize::try_from(crate::constants::timeout::BACKEND_BODY_MIN_PROGRESS_BYTES)
                    .unwrap();
            let chunk_1 = vec![b'a'; min_bytes];
            let mut chunk_2 = vec![b'b'; min_bytes];
            chunk_2.extend_from_slice(b"\r\n.\r\n");

            let gap = crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW * 2 / 3;
            let mut conn =
                spawn_timed_backend(vec![(gap, chunk_1.clone()), (gap, chunk_2.clone())], None)
                    .await;
            let mut writer = DelayedWriter::new(std::time::Duration::ZERO);

            let stats = write_response_with_stats(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .expect("steady progress meeting byte minimum must reset window and succeed");

            assert!(
                stats.timing.upstream_body_read_wait
                    > crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW
            );
            let mut expected = initial.to_vec();
            expected.extend_from_slice(&chunk_1);
            expected.extend_from_slice(&chunk_2);
            assert_eq!(writer.written, expected);
        }

        #[tokio::test(start_paused = true)]
        async fn upstream_silence_mid_body_times_out_at_progress_window() {
            let pool = make_pool();
            let request = crate::protocol::RequestContext::parse(b"BODY <silent-mid@example>\r\n")
                .expect("valid request");
            // Fill buffer past retained_append_permit or write an incomplete prefix so timeout hits mid-body.
            let prefix = b"222 0 <silent-mid@example>\r\npartial-line\r\n";
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(prefix);

            // Backend stays silent for 2x progress window without sending terminator.
            let mut conn = spawn_timed_backend(
                vec![(
                    crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW * 2,
                    b"too-late\r\n.\r\n".to_vec(),
                )],
                None,
            )
            .await;
            let mut writer = DelayedWriter::new(std::time::Duration::ZERO);

            let started = tokio::time::Instant::now();
            let err = write_response_with_stats(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .unwrap_err();

            assert_eq!(
                started.elapsed(),
                crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW
            );
            assert!(!err.is_client_write_error());
            assert!(matches!(
                err,
                crate::session::response_transfer::ResponseTransferError::Io(_)
                    | crate::session::response_transfer::ResponseTransferError::DeliveredPrefix(_)
            ));
        }

        #[tokio::test(start_paused = true)]
        async fn slow_healthy_link_below_1k_per_window_completes_without_abort() {
            let pool = make_pool();
            let request =
                crate::protocol::RequestContext::parse(b"BODY <slow-healthy@example>\r\n")
                    .expect("valid request");
            let initial = b"222 0 <slow-healthy@example>\r\n";
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(initial);

            // 40 chunks x 16 bytes = 640 bytes over 40s (< 1024 B per 30s window).
            let interval = std::time::Duration::from_secs(1);
            let mut chunks: Vec<(std::time::Duration, Vec<u8>)> = (0..40)
                .map(|_| (interval, b"0123456789abcd\r\n".to_vec()))
                .collect();
            chunks.push((interval, b".\r\n".to_vec()));

            let mut expected = initial.to_vec();
            for (_, data) in &chunks {
                expected.extend_from_slice(data);
            }

            let mut conn = spawn_timed_backend(chunks, None).await;
            let mut writer = DelayedWriter::new(std::time::Duration::ZERO);

            let stats = write_response_with_stats(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .expect("slow healthy link making steady forward progress must not be aborted");

            assert_eq!(writer.written, expected);
            assert!(
                stats.timing.upstream_body_read_wait
                    > crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW
            );
        }

        #[tokio::test(start_paused = true)]
        async fn slow_healthy_progress_then_zero_byte_stall_times_out_at_window() {
            let pool = make_pool();
            let request =
                crate::protocol::RequestContext::parse(b"BODY <slow-then-stall@example>\r\n")
                    .expect("valid request");
            let initial = b"222 0 <slow-then-stall@example>\r\n";
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(initial);

            // 20s of slow forward progress (320 bytes total), then complete 0-byte silence.
            let interval = std::time::Duration::from_secs(1);
            let mut chunks: Vec<(std::time::Duration, Vec<u8>)> = (0..20)
                .map(|_| (interval, b"0123456789abcd\r\n".to_vec()))
                .collect();
            chunks.push((
                crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW * 2,
                b"too-late\r\n.\r\n".to_vec(),
            ));

            let mut conn = spawn_timed_backend(chunks, None).await;
            let mut writer = DelayedWriter::new(std::time::Duration::ZERO);

            let started = tokio::time::Instant::now();
            let err = write_response_with_stats(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .unwrap_err();

            assert_eq!(
                started.elapsed(),
                std::time::Duration::from_secs(20)
                    + crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW,
                "idle timeout must run a full BACKEND_READ window after the last arriving byte"
            );
            assert!(!err.is_client_write_error());
        }

        #[tokio::test(start_paused = true)]
        async fn slow_one_byte_progress_completes_without_abort() {
            let pool = make_pool();
            let request =
                crate::protocol::RequestContext::parse(b"BODY <slow-one-byte@example>\r\n")
                    .expect("valid request");
            let initial = b"222 0 <slow-one-byte@example>\r\n";
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(initial);

            // 35 x 950ms 1-byte chunks span > 30s with steady positive forward progress.
            let interval = std::time::Duration::from_millis(950);
            let mut chunks: Vec<(std::time::Duration, Vec<u8>)> =
                (0..35).map(|_| (interval, b"x".to_vec())).collect();
            chunks.push((interval, b"\r\n.\r\n".to_vec()));
            let mut expected = initial.to_vec();
            for (_, chunk) in &chunks {
                expected.extend_from_slice(chunk);
            }
            let mut conn = spawn_timed_backend(chunks, None).await;
            let mut writer = DelayedWriter::new(std::time::Duration::ZERO);

            let stats = write_response_with_stats(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .expect("steady 1-byte forward progress must not be falsely aborted");

            assert_eq!(writer.written, expected);
            assert!(
                stats.timing.upstream_body_read_wait
                    > crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW
            );
        }

        #[tokio::test(start_paused = true)]
        async fn stalled_downstream_client_with_long_write_delay_does_not_trigger_upstream_timeout()
        {
            let pool = make_pool();
            let request =
                crate::protocol::RequestContext::parse(b"BODY <stalled-down@example>\r\n")
                    .expect("valid request");
            let initial = b"222 0 <stalled-down@example>\r\nchunk-a\r\n";
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(initial);

            // Even 1-byte chunks well below BACKEND_BODY_MIN_PROGRESS_BYTES finish instantaneously
            // upstream, so client stalls >= progress window must NOT charge upstream budget.
            let mut conn = spawn_timed_backend(
                vec![(std::time::Duration::ZERO, b"chunk-b\r\n.\r\n".to_vec())],
                None,
            )
            .await;
            let write_stall = crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW
                + std::time::Duration::from_secs(15);
            let mut writer = DelayedWriter::new(write_stall);

            let stats = write_response_with_stats(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .expect("slow client must never trigger upstream body stall timeout");

            assert!(stats.timing.client_write_wait >= write_stall);
            assert_eq!(
                stats.timing.upstream_body_read_wait,
                std::time::Duration::ZERO
            );
        }

        #[tokio::test(start_paused = true)]
        async fn ready_status_read_leaves_lazy_deadline_unarmed() {
            let pool = make_pool();
            let mut buffer = pool.acquire();
            let (mut backend, mut client) = tokio::io::duplex(64);
            client.write_all(b"222 0 <fast@example>\r\n").await.unwrap();

            let mut status_deadline = StatusLineDeadline::from_now_within(None);
            assert!(status_deadline.deadline.is_none());

            let n = read_with_status_deadline(&mut backend, &mut buffer, &mut status_deadline)
                .await
                .expect("ready read must succeed immediately");
            assert_eq!(n, b"222 0 <fast@example>\r\n".len());
            assert!(
                status_deadline.deadline.is_none(),
                "synchronous first-poll read should not arm the lazy deadline"
            );
        }

        #[tokio::test(start_paused = true)]
        async fn client_disconnect_mid_chunk_maps_to_client_disconnect_without_timeout() {
            struct DisconnectingWriter;
            impl AsyncWrite for DisconnectingWriter {
                fn poll_write(
                    self: Pin<&mut Self>,
                    _cx: &mut Context<'_>,
                    _buf: &[u8],
                ) -> Poll<std::io::Result<usize>> {
                    Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "client closed socket",
                    )))
                }
                fn poll_flush(
                    self: Pin<&mut Self>,
                    _cx: &mut Context<'_>,
                ) -> Poll<std::io::Result<()>> {
                    Poll::Ready(Ok(()))
                }
                fn poll_shutdown(
                    self: Pin<&mut Self>,
                    _cx: &mut Context<'_>,
                ) -> Poll<std::io::Result<()>> {
                    Poll::Ready(Ok(()))
                }
            }

            let pool = make_pool();
            let request = crate::protocol::RequestContext::parse(b"BODY <disc@example>\r\n")
                .expect("valid request");
            let initial = b"222 0 <disc@example>\r\n";
            let mut io_buffer = pool.acquire();
            io_buffer.copy_from_slice(initial);

            let mut conn = spawn_timed_backend(
                vec![(std::time::Duration::ZERO, b"rest-of-body\r\n.\r\n".to_vec())],
                None,
            )
            .await;
            let mut writer = DisconnectingWriter;

            let err = write_response_with_stats(
                &request,
                io_buffer,
                &mut conn,
                &mut writer,
                &pool,
                crate::types::BackendId::from_index(0),
            )
            .await
            .unwrap_err();

            assert!(matches!(
                err,
                crate::session::response_transfer::ResponseTransferError::ClientDisconnect(_)
            ));
            let session_err = crate::session::SessionError::from(err);
            assert!(matches!(
                session_err,
                crate::session::SessionError::ClientDisconnect(_)
            ));
        }

        #[test]
        fn backend_reply_tracker_does_not_tally_malformed_or_incomplete_replies() {
            let mut order = BackendResponseOrder::default();
            order.push_request(crate::protocol::RequestKind::Article);
            order.push_request(crate::protocol::RequestKind::Article);

            // First reply is malformed (missing separator after 3-digit code).
            let _ = order.client_writes_for_backend_read(b"220malformed\r\n");
            assert!(order.has_malformed_reply());
            // Second reply is incomplete (missing multiline terminator).
            let _ = order.client_writes_for_backend_read(b"220 0 <part@example>\r\npartial");

            assert_eq!(order.take_reply_tally(), ResponseTally::default());
        }

        proptest::proptest! {
            #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

            #[test]
            fn prop_backend_reply_tracker_classifies_completed_replies_across_arbitrary_chunks(
                specs in proptest::collection::vec((0u8..12u8, 0usize..128usize), 1..=20),
                chunk_sizes in proptest::collection::vec(1usize..=64usize, 1..=32),
                include_trailing_incomplete in proptest::prelude::any::<bool>(),
            ) {
                use crate::protocol::RequestKind;

                let mut order = BackendResponseOrder::default();
                let mut wire = Vec::new();
                let mut expected = ResponseTally::default();

                for (variant, body_len) in specs {
                    let body: String = std::iter::repeat_n('x', body_len).collect();
                    let (kind, reply, tally_kind) = match variant {
                        0 => (
                            RequestKind::Article,
                            format!("220 1 <a@example>\r\nSubject: s\r\n\r\n{body}\r\n.\r\n"),
                            0u8,
                        ),
                        1 => (
                            RequestKind::Head,
                            format!("221 1 <h@example>\r\nSubject: {body}\r\n.\r\n"),
                            0u8,
                        ),
                        2 => (
                            RequestKind::Body,
                            format!("222 1 <b@example>\r\n{body}\r\n.\r\n"),
                            0u8,
                        ),
                        3 => (
                            RequestKind::Stat,
                            "223 1 <s@example>\r\n".to_string(),
                            4u8,
                        ),
                        4 => (
                            RequestKind::Group,
                            "211 10 1 10 alt.test\r\n".to_string(),
                            4u8,
                        ),
                        5 => (
                            RequestKind::ListGroup,
                            "211 2 1 2 alt.test\r\n1\r\n2\r\n.\r\n".to_string(),
                            4u8,
                        ),
                        6 => (
                            RequestKind::Article,
                            "430 no such article\r\n".to_string(),
                            1u8,
                        ),
                        7 => (
                            RequestKind::Article,
                            "423 no such article number\r\n".to_string(),
                            4u8,
                        ),
                        8 => (
                            RequestKind::Group,
                            "411 no such newsgroup\r\n".to_string(),
                            2u8,
                        ),
                        9 => (
                            RequestKind::Article,
                            "480 authentication required\r\n".to_string(),
                            2u8,
                        ),
                        10 => (
                            RequestKind::Article,
                            "500 unknown command\r\n".to_string(),
                            3u8,
                        ),
                        _ => (
                            RequestKind::Body,
                            "502 service unavailable\r\n".to_string(),
                            3u8,
                        ),
                    };

                    order.push_request(kind);
                    let reply_len = reply.len() as u64;
                    wire.extend_from_slice(reply.as_bytes());
                    match tally_kind {
                        0 => {
                            expected.articles += 1;
                            expected.article_bytes += reply_len;
                        }
                        1 => expected.article_missing += 1,
                        2 => expected.errors_4xx += 1,
                        3 => expected.errors_5xx += 1,
                        _ => {}
                    }
                }

                if include_trailing_incomplete {
                    order.push_request(RequestKind::Article);
                    wire.extend_from_slice(b"220 9 <incomplete@example>\r\nnot terminated");
                }

                let mut pos = 0usize;
                let mut size_idx = 0usize;
                let mut accumulated = ResponseTally::default();
                while pos < wire.len() {
                    let step = chunk_sizes[size_idx % chunk_sizes.len()];
                    size_idx += 1;
                    let end = (pos + step).min(wire.len());
                    let _ = order.client_writes_for_backend_read(&wire[pos..end]);
                    pos = end;

                    // Drain mid-stream periodically to verify incremental tallies sum cleanly.
                    if size_idx.is_multiple_of(3) {
                        let delta = order.take_reply_tally();
                        accumulated.articles += delta.articles;
                        accumulated.article_bytes += delta.article_bytes;
                        accumulated.article_missing += delta.article_missing;
                        accumulated.errors_4xx += delta.errors_4xx;
                        accumulated.errors_5xx += delta.errors_5xx;
                    }
                }

                let final_delta = order.take_reply_tally();
                accumulated.articles += final_delta.articles;
                accumulated.article_bytes += final_delta.article_bytes;
                accumulated.article_missing += final_delta.article_missing;
                accumulated.errors_4xx += final_delta.errors_4xx;
                accumulated.errors_5xx += final_delta.errors_5xx;

                proptest::prop_assert_eq!(accumulated, expected);
                proptest::prop_assert_eq!(order.take_reply_tally(), ResponseTally::default());
                proptest::prop_assert!(!order.has_malformed_reply());
            }

            #[test]
            fn prop_status_line_deadline_clamps_to_outer_budget_and_never_extends(
                outer_ms in 0u64..=120_000u64,
                advance_before_resolve_ms in 0u64..=10_000u64,
                advance_after_resolve_ms in 0u64..=10_000u64,
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .start_paused(true)
                    .build()
                    .expect("paused runtime");

                rt.block_on(async move {
                    let start = tokio::time::Instant::now();
                    let outer = start + std::time::Duration::from_millis(outer_ms);
                    let mut clamped = StatusLineDeadline::from_now_within(Some(outer));
                    let backend_deadline = start + crate::constants::timeout::BACKEND_READ;
                    let expected_clamped = backend_deadline.min(outer);
                    assert_eq!(clamped.resolve(), expected_clamped);
                    assert_eq!(
                        clamped.is_limited_by_outer_deadline(),
                        outer <= backend_deadline,
                        "the limiting deadline source must remain observable"
                    );

                    tokio::time::advance(std::time::Duration::from_millis(
                        advance_before_resolve_ms,
                    ))
                    .await;
                    assert_eq!(
                        clamped.resolve(),
                        expected_clamped,
                        "clamped deadline must never extend after advancing time"
                    );

                    let mut lazy = StatusLineDeadline::default_backend_read();
                    let lazy_anchor = tokio::time::Instant::now();
                    let expected_lazy = lazy_anchor + crate::constants::timeout::BACKEND_READ;
                    assert_eq!(lazy.resolve(), expected_lazy);
                    assert!(!lazy.is_limited_by_outer_deadline());

                    tokio::time::advance(std::time::Duration::from_millis(
                        advance_after_resolve_ms,
                    ))
                    .await;
                    assert_eq!(
                        lazy.resolve(),
                        expected_lazy,
                        "lazily armed deadline must stay pinned after first resolve"
                    );
                });
            }

            #[test]
            fn prop_body_read_progress_window_resets_on_progress_and_rejects_stalls(
                steps in proptest::collection::vec(
                    (
                        0u64..=20_000u64,
                        proptest::prop_oneof![proptest::prelude::Just(0usize), 1usize..=4096usize],
                        proptest::prelude::any::<bool>(),
                    ),
                    1..=25,
                ),
            ) {
                let window = crate::constants::timeout::BACKEND_BODY_PROGRESS_WINDOW;
                let min_bytes = crate::constants::timeout::BACKEND_BODY_MIN_PROGRESS_BYTES;
                let backend_id = crate::types::BackendId::from_index(0);

                let mut progress = BodyReadProgress::default();
                let mut model_wait = std::time::Duration::ZERO;
                let mut model_bytes = 0u64;
                let mut total_bytes = 0u64;

                for (wait_ms, read_bytes, completed) in steps {
                    let delta = std::time::Duration::from_millis(wait_ms);
                    progress.active_read_wait_in_window += delta;
                    model_wait += delta;
                    total_bytes += read_bytes as u64;
                    model_bytes += read_bytes as u64;

                    let res = progress.record_chunk_progress(
                        read_bytes,
                        completed,
                        backend_id,
                        total_bytes,
                    );

                    if model_bytes >= min_bytes {
                        proptest::prop_assert!(res.is_ok());
                        model_wait = std::time::Duration::ZERO;
                        model_bytes = 0;
                        proptest::prop_assert_eq!(progress.bytes_in_window, 0);
                        proptest::prop_assert_eq!(
                            progress.active_read_wait_in_window,
                            std::time::Duration::ZERO
                        );
                    } else if !completed && model_wait >= window {
                        proptest::prop_assert!(res.is_err());
                        break;
                    } else {
                        proptest::prop_assert!(res.is_ok());
                        proptest::prop_assert_eq!(progress.bytes_in_window, model_bytes);
                        proptest::prop_assert_eq!(progress.active_read_wait_in_window, model_wait);
                    }
                }
            }

            #[test]
            fn prop_head_preserves_folded_headers_and_dot_stuffing_across_chunk_splits(
                headers in proptest::collection::vec(
                    (
                        0usize..5usize,
                        "[A-Za-z0-9 .,:;/_-]{0,24}",
                        proptest::collection::vec((0usize..4usize, 0usize..5usize), 0..=3),
                        proptest::prelude::any::<bool>(),
                    ),
                    0..=12,
                ),
                chunk_sizes in proptest::collection::vec(1usize..=48usize, 1..=24),
                trailing_is_430 in proptest::prelude::any::<bool>(),
            ) {
                use crate::protocol::RequestKind;

                const HEADER_NAMES: [&str; 5] = [
                    "Subject",
                    "From",
                    "References",
                    "X-Custom-Fold",
                    "Newsgroups",
                ];
                const FOLD_WS: [&str; 4] = [" ", "\t", "  ", "\t "];
                const FOLD_CONT: [&str; 5] = [
                    ".",
                    "..",
                    "..folded",
                    ".single-dot",
                    "continuation value",
                ];

                let mut head_wire = Vec::from(&b"221 42 <folded-head@example.com>\r\n"[..]);
                for (name_idx, value, folds, include_dot_stuffed) in headers {
                    head_wire.extend_from_slice(HEADER_NAMES[name_idx].as_bytes());
                    head_wire.extend_from_slice(b": ");
                    head_wire.extend_from_slice(value.as_bytes());
                    head_wire.extend_from_slice(b"\r\n");
                    for (ws_idx, cont_idx) in folds {
                        head_wire.extend_from_slice(FOLD_WS[ws_idx].as_bytes());
                        head_wire.extend_from_slice(FOLD_CONT[cont_idx].as_bytes());
                        head_wire.extend_from_slice(b"\r\n");
                    }
                    if include_dot_stuffed {
                        head_wire.extend_from_slice(b"..dot-stuffed-line\r\n..\r\n");
                    }
                }
                head_wire.extend_from_slice(b".\r\n");

                let trailing: &[u8] = if trailing_is_430 {
                    b"430 No such article\r\n"
                } else {
                    b"223 0 <next-stat@example.com>\r\n"
                };

                let mut combined = Vec::with_capacity(head_wire.len() + trailing.len());
                combined.extend_from_slice(&head_wire);
                combined.extend_from_slice(trailing);

                // 1. MultilineFramer must finish at the exact end of the HEAD response
                //    despite folded continuations, dot-stuffed lines, and arbitrary chunk splits.
                let mut framer = MultilineFramer::default();
                let mut offset = 0usize;
                let mut size_idx = 0usize;
                let mut finished_at = None;
                while offset < combined.len() {
                    let step = chunk_sizes[size_idx % chunk_sizes.len()];
                    size_idx += 1;
                    let end = (offset + step).min(combined.len());
                    match framer.frame_multiline_chunk(&combined[offset..end]) {
                        ResponseWindow::Incomplete(_) => offset = end,
                        ResponseWindow::Complete(chunk) => {
                            finished_at = Some(offset + chunk.response.end);
                            break;
                        }
                    }
                }
                proptest::prop_assert_eq!(finished_at, Some(head_wire.len()));

                // 2. BackendResponseOrder must forward every byte unchanged and count
                //    the HEAD + trailing reply independently with zero malformed replies.
                let mut order = BackendResponseOrder::default();
                order.push_request(RequestKind::Head);
                order.push_request(RequestKind::Stat);
                let mut emitted = Vec::new();
                let mut pos = 0usize;
                let mut idx = 0usize;
                while pos < combined.len() {
                    let step = chunk_sizes[idx % chunk_sizes.len()];
                    idx += 1;
                    let end = (pos + step).min(combined.len());
                    for write in order.client_writes_for_backend_read(&combined[pos..end]) {
                        match write {
                            OrderedClientWrite::Local(bytes) => emitted.extend_from_slice(bytes),
                            OrderedClientWrite::Backend { bytes, .. } => {
                                emitted.extend_from_slice(bytes);
                            }
                        }
                    }
                    pos = end;
                }

                proptest::prop_assert_eq!(emitted, combined);
                proptest::prop_assert!(!order.has_malformed_reply());
                let tally = order.take_reply_tally();
                proptest::prop_assert_eq!(tally.articles, 1);
                proptest::prop_assert_eq!(tally.article_bytes, head_wire.len() as u64);
                proptest::prop_assert_eq!(tally.errors_4xx, 0);
                proptest::prop_assert_eq!(tally.article_missing, u64::from(trailing_is_430));
                proptest::prop_assert_eq!(tally.errors_5xx, 0);
            }

            #[test]
            fn prop_partial_body_eof_and_client_disconnect_report_exact_received_bytes(
                lines in proptest::collection::vec("[A-Za-z0-9 _-]{1,40}", 1..=16),
                truncate_after_lines in 0usize..=16usize,
                fail_mode in 0u8..3u8,
            ) {
                // fail_mode:
                //   0 = backend closes mid-body (EOF before terminator) -> DeliveredPrefix(BackendEof { bytes_received == exact wire sent })
                //   1 = backend sends complete response, client writer fails with BrokenPipe -> ClientDisconnect (reusable backend)
                //   2 = backend truncates mid-body AND client writer fails with BrokenPipe -> ClientWriteUnpreserved (failed backend)
                use crate::session::response_transfer::{
                    BackendConnectionOutcome, ResponseConnectionReuse, ResponseTransferError,
                };
                use std::pin::Pin;
                use std::task::{Context, Poll};
                use tokio::io::AsyncWriteExt;

                struct FailingClientWriter {
                    remaining: usize,
                    written: Vec<u8>,
                }

                impl AsyncWrite for FailingClientWriter {
                    fn poll_write(
                        mut self: Pin<&mut Self>,
                        _cx: &mut Context<'_>,
                        buf: &[u8],
                    ) -> Poll<std::io::Result<usize>> {
                        if self.remaining == 0 {
                            return Poll::Ready(Err(std::io::Error::new(
                                std::io::ErrorKind::BrokenPipe,
                                "simulated client disconnect",
                            )));
                        }
                        let take = buf.len().min(self.remaining);
                        self.written.extend_from_slice(&buf[..take]);
                        self.remaining -= take;
                        Poll::Ready(Ok(take))
                    }

                    fn poll_flush(
                        self: Pin<&mut Self>,
                        _cx: &mut Context<'_>,
                    ) -> Poll<std::io::Result<()>> {
                        Poll::Ready(Ok(()))
                    }

                    fn poll_shutdown(
                        self: Pin<&mut Self>,
                        _cx: &mut Context<'_>,
                    ) -> Poll<std::io::Result<()>> {
                        Poll::Ready(Ok(()))
                    }
                }

                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");

                rt.block_on(async move {
                    let mut wire = Vec::from(&b"222 0 <partial@example.com>\r\n"[..]);
                    let take_lines = truncate_after_lines.min(lines.len());
                    for line in &lines[..take_lines] {
                        wire.extend_from_slice(line.as_bytes());
                        wire.extend_from_slice(b"\r\n");
                    }
                    if fail_mode == 1 {
                        wire.extend_from_slice(b".\r\n");
                    } else {
                        // Ensure partial payload never accidentally ends with terminator.
                        wire.extend_from_slice(b"partial-tail");
                    }
                    let wire_len = wire.len();
                    let wire_for_server = wire.clone();

                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let addr = listener.local_addr().unwrap();
                    let server = tokio::spawn(async move {
                        let (mut stream, _) = listener.accept().await.unwrap();
                        stream.write_all(&wire_for_server).await.unwrap();
                        let _ = stream.shutdown().await;
                    });

                    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
                    let mut conn = crate::stream::ConnectionStream::plain(tcp);
                    let pool = crate::pool::BufferPool::new(
                        crate::types::BufferSize::try_new(64).unwrap(),
                        4,
                    );
                    let request =
                        crate::protocol::RequestContext::parse(b"BODY <partial@example.com>\r\n")
                            .unwrap();
                    let backend_id = crate::types::BackendId::from_index(0);

                    let buf = pool.acquire();
                    let mut classified =
                        ClassifiedResponse::read_for_test(&mut conn, &request, buf)
                            .await
                            .expect("status line read");
                    let mut streaming = classified
                        .stream_for_test(&mut conn, &pool, backend_id)
                        .expect("stream start");

                    match fail_mode {
                        0 => {
                            let mut client_buf = Vec::new();
                            let err = streaming
                                .write(&mut client_buf)
                                .await
                                .expect_err("truncated body must fail");
                            assert_eq!(client_buf, wire);
                            let inner = match &err {
                                ResponseTransferError::DeliveredPrefix(inner) => inner.as_ref(),
                                other => other,
                            };
                            match inner {
                                ResponseTransferError::BackendEof {
                                    backend_id: err_backend,
                                    bytes_received,
                                } => {
                                    assert_eq!(*err_backend, backend_id);
                                    assert_eq!(
                                        *bytes_received, wire_len as u64,
                                        "BackendEof must report exact received wire bytes"
                                    );
                                }
                                other => panic!("expected BackendEof, got {other:?}"),
                            }
                            assert_eq!(
                                err.pool_fate(ResponseConnectionReuse::Incomplete),
                                BackendConnectionOutcome::Failed
                            );
                        }
                        1 => {
                            let mut failing = FailingClientWriter {
                                remaining: 0,
                                written: Vec::new(),
                            };
                            let err = streaming
                                .write(&mut failing)
                                .await
                                .expect_err("client broken pipe must fail");
                            assert!(
                                matches!(err, ResponseTransferError::ClientDisconnect(_)),
                                "complete backend drain on client BrokenPipe must report ClientDisconnect, got {err:?}"
                            );
                            assert_eq!(
                                err.pool_fate(ResponseConnectionReuse::Reusable),
                                BackendConnectionOutcome::Healthy
                            );
                        }
                        _ => {
                            let mut failing = FailingClientWriter {
                                remaining: 0,
                                written: Vec::new(),
                            };
                            let err = streaming
                                .write(&mut failing)
                                .await
                                .expect_err("client broken pipe + backend EOF must fail");
                            assert!(
                                matches!(err, ResponseTransferError::ClientWriteUnpreserved(_)),
                                "truncated backend during client BrokenPipe cleanup must report ClientWriteUnpreserved, got {err:?}"
                            );
                            assert_eq!(
                                err.pool_fate(ResponseConnectionReuse::Reusable),
                                BackendConnectionOutcome::Failed
                            );
                        }
                    }

                    server.await.unwrap();
                });
            }
        }
    }
}

#[cfg(response_contract)]
#[allow(dead_code)]
mod contracts {
    use super::*;

    fn chunk_coordinate() {
        let origin = WindowOffset::new(12);
        let consumed = ChunkConsumed(3);
        #[cfg(response_contract = "chunk_coordinate")]
        let consumed = crate::protocol::FrameEnd::new(consumed.0);
        std::hint::black_box(origin.after_chunk(consumed));
    }

    async fn classified_buffer_reuse(
        request: &crate::protocol::RequestContext,
        buffer: crate::pool::PooledBuffer,
        reader: &mut (impl tokio::io::AsyncRead + Unpin),
    ) {
        let response = ClassifiedResponse::read_for_test(reader, request, buffer)
            .await
            .expect("classified response");
        #[cfg(response_contract = "classified_buffer_reuse")]
        let _replaced = buffer;
        std::hint::black_box(response.single_line_bytes());
    }

    async fn consuming_exchange(exchange: BackendResponseExchange<'_>) {
        let first = exchange.receive(async |response| response.observe().await);
        #[cfg(response_contract = "exchange_twice")]
        let _second = exchange.receive(async |response| response.observe().await);
        drop(first);
    }

    async fn consuming_response(
        request: &crate::protocol::RequestContext,
        buffer: crate::pool::PooledBuffer,
        conn: &mut crate::stream::ConnectionStream,
        pool: &crate::pool::BufferPool,
        writer: &mut (impl AsyncWrite + Unpin),
    ) {
        let mut response = ClassifiedResponse::read_for_test(conn, request, buffer)
            .await
            .expect("classified response");
        let mut streaming = response
            .stream_for_test(conn, pool, crate::types::BackendId::from_index(0))
            .expect("classified response should stream");
        let mut progress = crate::session::response_transfer::TransferProgress::default();
        let transfer = streaming.write_with_progress(writer, &mut progress);
        #[cfg(response_contract = "response_twice")]
        let _conflicting = response.status_code();
        drop(transfer);
    }
}
