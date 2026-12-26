//! Backend communication module
//!
//! This module handles NNTP client operations when proxying to backend servers.
//! The proxy acts as an NNTP client to upstream servers.
//!
//! # Structure
//!
//! - Response status parsing functions (pure, easily testable)
//! - Command execution helpers - Send command, read response
//!
//! Backend requests and response parsing are driven by `RequestContext`; callers
//! should not rebuild command strings after request validation.

use anyhow::Result;
use tokio::io::AsyncReadExt;
#[cfg(test)]
use tokio::io::AsyncWriteExt;

use crate::pool::PooledBuffer;
use crate::protocol::RequestContext;

pub(crate) use crate::session::multiline_framing::BackendResponseOrder;

pub(crate) use crate::session::multiline_framing::BackendResponseExchange;
#[cfg(test)]
pub(crate) use crate::session::multiline_framing::ClassifiedResponse;
pub(crate) use crate::session::multiline_framing::ObservedExchange;
pub(crate) use crate::session::multiline_framing::Receiving;
pub(crate) use crate::session::multiline_framing::{
    BackendCapabilitiesProbeOutcome, PackedWindowBatch, PackedWindowReadOutcome,
    PackedWindowWriteError, read_exchange_for_already_sent_request, read_packed_window_responses,
};

/// Backend extension capabilities discovered lazily from upstream `CAPABILITIES`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExtensionCaps {
    pub(crate) over: bool,
    pub(crate) hdr: bool,
}

impl ExtensionCaps {
    pub(crate) const NONE: Self = Self {
        over: false,
        hdr: false,
    };

    const KNOWN_BIT: u8 = 0b001;
    const OVER_BIT: u8 = 0b010;
    const HDR_BIT: u8 = 0b100;

    #[must_use]
    pub(crate) const fn intersect(self, other: Self) -> Self {
        Self {
            over: self.over && other.over,
            hdr: self.hdr && other.hdr,
        }
    }

    #[must_use]
    pub(crate) const fn encode(self) -> u8 {
        let mut bits = Self::KNOWN_BIT;
        if self.over {
            bits |= Self::OVER_BIT;
        }
        if self.hdr {
            bits |= Self::HDR_BIT;
        }
        bits
    }

    #[must_use]
    pub(crate) const fn decode(bits: u8) -> Option<Self> {
        if bits & Self::KNOWN_BIT == 0 {
            return None;
        }
        Some(Self {
            over: bits & Self::OVER_BIT != 0,
            hdr: bits & Self::HDR_BIT != 0,
        })
    }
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

pub(crate) async fn read_single_line_reply<C>(
    conn: &mut C,
    request: &RequestContext,
    scratch: &mut [u8],
) -> Result<String, SingleLineReplyReadError>
where
    C: tokio::io::AsyncRead + Unpin,
{
    let mut total = 0usize;

    loop {
        if total == scratch.len() {
            return Err(SingleLineReplyReadError::Full { bytes_read: total });
        }

        let n = conn
            .read(&mut scratch[total..])
            .await
            .map_err(SingleLineReplyReadError::Io)?;

        if n == 0 {
            return Err(SingleLineReplyReadError::Closed);
        }

        total += n;

        match crate::session::multiline_framing::unpacked_single_line_response(
            request,
            &scratch[..total],
        ) {
            Ok(bytes) => {
                return Ok(String::from_utf8_lossy(bytes).into_owned());
            }
            Err(crate::session::multiline_framing::ResponseReadError::Incomplete) => {}
            Err(crate::session::multiline_framing::ResponseReadError::Invalid(_)) => {
                return Err(SingleLineReplyReadError::Invalid { bytes_read: total });
            }
        }
    }
}

/// Capabilities response for the local proxy capability command using
/// lazily probed upstream extension capabilities.
///
/// `PerCommand` ignores `extensions` and always omits `READER`, `OVER`, and `HDR`.
#[must_use]
pub(crate) const fn capabilities_response_for_extensions(
    routing_mode: crate::config::RoutingMode,
    auth_enabled: bool,
    extensions: ExtensionCaps,
) -> &'static [u8] {
    match (routing_mode, auth_enabled, extensions.over, extensions.hdr) {
        (crate::config::RoutingMode::PerCommand, true, _, _) => {
            crate::session::multiline_framing::PER_COMMAND_CAPABILITIES_WITH_AUTHINFO_RESPONSE
        }
        (crate::config::RoutingMode::PerCommand, false, _, _) => {
            crate::session::multiline_framing::PER_COMMAND_CAPABILITIES_WITHOUT_AUTHINFO_RESPONSE
        }
        (
            crate::config::RoutingMode::Stateful | crate::config::RoutingMode::Hybrid,
            true,
            false,
            false,
        ) => crate::session::multiline_framing::CAPABILITIES_WITH_AUTHINFO_BASE_RESPONSE,
        (
            crate::config::RoutingMode::Stateful | crate::config::RoutingMode::Hybrid,
            true,
            true,
            false,
        ) => crate::session::multiline_framing::CAPABILITIES_WITH_AUTHINFO_OVER_RESPONSE,
        (
            crate::config::RoutingMode::Stateful | crate::config::RoutingMode::Hybrid,
            true,
            false,
            true,
        ) => crate::session::multiline_framing::CAPABILITIES_WITH_AUTHINFO_HDR_RESPONSE,
        (
            crate::config::RoutingMode::Stateful | crate::config::RoutingMode::Hybrid,
            true,
            true,
            true,
        ) => crate::session::multiline_framing::CAPABILITIES_WITH_AUTHINFO_RESPONSE,
        (
            crate::config::RoutingMode::Stateful | crate::config::RoutingMode::Hybrid,
            false,
            false,
            false,
        ) => crate::session::multiline_framing::CAPABILITIES_WITHOUT_AUTHINFO_BASE_RESPONSE,
        (
            crate::config::RoutingMode::Stateful | crate::config::RoutingMode::Hybrid,
            false,
            true,
            false,
        ) => crate::session::multiline_framing::CAPABILITIES_WITHOUT_AUTHINFO_OVER_RESPONSE,
        (
            crate::config::RoutingMode::Stateful | crate::config::RoutingMode::Hybrid,
            false,
            false,
            true,
        ) => crate::session::multiline_framing::CAPABILITIES_WITHOUT_AUTHINFO_HDR_RESPONSE,
        (
            crate::config::RoutingMode::Stateful | crate::config::RoutingMode::Hybrid,
            false,
            true,
            true,
        ) => crate::session::multiline_framing::CAPABILITIES_WITHOUT_AUTHINFO_RESPONSE,
    }
}

/// Capabilities response for the local proxy capability command when backend
/// extension support is unknown (omits optional extensions per RFC 3977 §5.2).
#[must_use]
pub(crate) const fn capabilities_response(
    routing_mode: crate::config::RoutingMode,
    auth_enabled: bool,
) -> &'static [u8] {
    capabilities_response_for_extensions(routing_mode, auth_enabled, ExtensionCaps::NONE)
}

/// Capabilities response used after authentication has already been satisfied
/// when backend extension support is unknown.
#[must_use]
pub(crate) const fn capabilities_without_authinfo_response() -> &'static [u8] {
    capabilities_response_for_extensions(
        crate::config::RoutingMode::Stateful,
        false,
        ExtensionCaps::NONE,
    )
}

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
) -> Result<ExtensionCaps>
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

#[cfg(test)]
pub(crate) async fn probe_backend_extension_caps_on_stream<BR, BW>(
    backend_read: &mut BR,
    backend_write: &mut BW,
    pool: &crate::pool::BufferPool,
    provider: Option<&crate::pool::DeadpoolConnectionProvider>,
) -> Result<ExtensionCaps>
where
    BR: tokio::io::AsyncRead + Unpin,
    BW: tokio::io::AsyncWrite + Unpin,
{
    probe_backend_extension_caps_on_stream_with_metrics(
        backend_read,
        backend_write,
        pool,
        provider,
        None,
    )
    .await
}

fn duration_micros_u64(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Format a hex preview of response bytes for debugging Invalid responses
///
/// # Arguments
/// * `data` - Raw response bytes
/// * `max_bytes` - Maximum number of bytes to include in preview
///
/// # Returns
/// Hex string with space-separated bytes (e.g., "41 42 43" for "ABC")
///
/// # Examples
/// ```
/// # use nntp_proxy::session::format_hex_preview;
/// let data = b"430 No such article\r\n";
/// let hex = format_hex_preview(data, 256);
/// assert!(hex.starts_with("34 33 30 20")); // "430 "
/// ```
#[must_use]
pub fn format_hex_preview(data: &[u8], max_bytes: usize) -> String {
    let preview = &data[..data.len().min(max_bytes)];
    preview
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

// ─── Command execution ──────────────────────────────────────────────────────

#[cfg(test)]
async fn execute_request_classified<C>(
    conn: &mut C,
    request: &RequestContext,
    mut buffer: PooledBuffer,
) -> Result<ClassifiedResponse>
where
    C: AsyncReadExt + AsyncWriteExt + Unpin,
{
    request.send_to(conn).await?;

    let n = buffer.read_from(conn).await?;
    if n == 0 {
        anyhow::bail!("Backend connection closed unexpectedly");
    }

    ClassifiedResponse::read_for_test(conn, request, buffer).await
}

/// Execute a direct request and return the response bound to the connection
/// that supplied it.  The exchange owns both values until a consuming
/// forwarding, capture, or observation operation is selected.
pub(crate) async fn execute_request_exchange<'pool>(
    conn: crate::pool::ConnectionGuard,
    request: &RequestContext,
    buffer: PooledBuffer,
    pool: &'pool crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
) -> Result<BackendResponseExchange<'pool>> {
    execute_request_exchange_with_deadline(
        conn,
        request,
        buffer,
        pool,
        backend_id,
        crate::session::multiline_framing::StatusLineDeadline::default_backend_read(),
    )
    .await
}

/// Variant of [`execute_request_exchange`] bounding the status-line read by
/// `status_deadline`.
pub(crate) async fn execute_request_exchange_with_deadline<'pool>(
    mut conn: crate::pool::ConnectionGuard,
    request: &RequestContext,
    buffer: PooledBuffer,
    pool: &'pool crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
    status_deadline: crate::session::multiline_framing::StatusLineDeadline,
) -> Result<BackendResponseExchange<'pool>> {
    request.send_to(conn.stream_mut()).await?;

    BackendResponseExchange::read_from_stream_with_status_deadline(
        conn,
        request,
        buffer,
        pool,
        backend_id,
        status_deadline,
    )
    .await
}

/// Timed variant of [`execute_request_exchange_with_deadline`].
pub(crate) async fn execute_request_exchange_timed_with_deadline<'pool>(
    mut conn: crate::pool::ConnectionGuard,
    request: &RequestContext,
    buffer: PooledBuffer,
    pool: &'pool crate::pool::BufferPool,
    backend_id: crate::types::BackendId,
    status_deadline: crate::session::multiline_framing::StatusLineDeadline,
) -> Result<(BackendResponseExchange<'pool>, u64, u64, u64)> {
    use std::time::Instant;

    let start = Instant::now();
    request.send_to(conn.stream_mut()).await?;
    let after_send = Instant::now();

    let exchange = BackendResponseExchange::read_from_stream_with_status_deadline(
        conn,
        request,
        buffer,
        pool,
        backend_id,
        status_deadline,
    )
    .await?;
    let after_recv = Instant::now();
    Ok((
        exchange,
        duration_micros_u64(after_recv.duration_since(start)),
        duration_micros_u64(after_send.duration_since(start)),
        duration_micros_u64(after_recv.duration_since(after_send)),
    ))
}

#[cfg(response_contract = "exchange_constructor")]
#[allow(dead_code)]
fn exchange_constructor_is_not_a_caller_api() {
    let _constructor = crate::session::multiline_framing::BackendResponseExchange::new;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::StatusCode;
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    /// Mock stream that returns data in configurable chunks
    struct ChunkedStream {
        chunks: VecDeque<Vec<u8>>,
        written: Vec<u8>,
    }

    impl ChunkedStream {
        fn new(chunks: Vec<Vec<u8>>) -> Self {
            Self {
                chunks: chunks.into(),
                written: Vec::new(),
            }
        }
    }

    impl tokio::io::AsyncRead for ChunkedStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            if let Some(chunk) = self.chunks.pop_front() {
                let len = chunk.len().min(buf.remaining());
                buf.put_slice(&chunk[..len]);
                if len < chunk.len() {
                    // Put remainder back
                    self.chunks.push_front(chunk[len..].to_vec());
                }
            }
            Poll::Ready(Ok(()))
        }
    }

    impl tokio::io::AsyncWrite for ChunkedStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.written.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn test_send_request_partial_read_accumulates() {
        // Simulate a backend that sends "200 OK\r\n" in two chunks:
        // first read returns "20", second returns "0 OK\r\n"
        let mut stream = ChunkedStream::new(vec![b"20".to_vec(), b"0 OK\r\n".to_vec()]);

        let pool = crate::pool::BufferPool::for_tests();
        let buffer = pool.acquire();

        let request = RequestContext::from_verb_args(b"DATE", b"");
        let response = execute_request_classified(&mut stream, &request, buffer)
            .await
            .expect("send_request should handle partial reads");
        let status_code = response
            .status_code()
            .expect("DATE response should be valid");
        assert_eq!(status_code, StatusCode::new(200));
        assert!(!request.has_response_body(status_code));
    }

    #[tokio::test]
    async fn test_send_request_reads_complete_initial_reply_when_code_arrives_first() {
        // RFC-compliant servers can split a single-line response across TCP reads.
        // Reading only the 3-byte status code would leave the rest of the line
        // in the socket for the next command and desynchronize the connection.
        let mut stream = ChunkedStream::new(vec![b"111".to_vec(), b" 20260501173336\r\n".to_vec()]);

        let pool = crate::pool::BufferPool::for_tests();
        let buffer = pool.acquire();

        let request = RequestContext::from_verb_args(b"DATE", b"");
        let response = execute_request_classified(&mut stream, &request, buffer)
            .await
            .expect("send_request should read through complete backend response");
        let status_code = response
            .status_code()
            .expect("DATE response should be valid");
        assert_eq!(status_code, StatusCode::new(111));
        assert!(!request.has_response_body(status_code));
        assert_eq!(response.received_len(), b"111 20260501173336\r\n".len());
    }

    #[tokio::test]
    async fn test_send_request_single_byte_reads() {
        // Extreme case: each byte comes separately
        let data = b"211 Group\r\n";
        let chunks: Vec<Vec<u8>> = data.iter().map(|&b| vec![b]).collect();
        let mut stream = ChunkedStream::new(chunks);

        let pool = crate::pool::BufferPool::for_tests();
        let buffer = pool.acquire();

        let request = RequestContext::from_verb_args(b"GROUP", b"alt.test");
        let response = execute_request_classified(&mut stream, &request, buffer)
            .await
            .expect("send_request should handle single-byte reads");
        let status_code = response
            .status_code()
            .expect("GROUP response should be valid");
        assert_eq!(status_code, StatusCode::new(211));
        assert!(!request.has_response_body(status_code));
    }

    #[tokio::test]
    async fn read_single_line_reply_uses_caller_scratch_for_split_reply() {
        let mut stream = ChunkedStream::new(vec![b"111 20260501".to_vec(), b"173336\r\n".to_vec()]);
        let request = RequestContext::from_verb_args(b"DATE", b"");
        let mut scratch = [0u8; 32];

        let response = read_single_line_reply(&mut stream, &request, &mut scratch)
            .await
            .expect("split single-line reply should complete");

        assert_eq!(response, "111 20260501173336\r\n");
        assert_eq!(&scratch[..response.len()], response.as_bytes());
    }

    #[tokio::test]
    async fn read_single_line_reply_reports_full_scratch_with_bytes_read() {
        let mut stream = ChunkedStream::new(vec![b"111 ".to_vec()]);
        let request = RequestContext::from_verb_args(b"DATE", b"");
        let mut scratch = [0u8; 4];

        let err = read_single_line_reply(&mut stream, &request, &mut scratch)
            .await
            .expect_err("unterminated reply should fill scratch");

        assert!(matches!(
            err,
            SingleLineReplyReadError::Full { bytes_read: 4 }
        ));
        assert_eq!(&scratch, b"111 ");
    }

    #[tokio::test]
    async fn read_single_line_reply_reports_invalid_bytes_read() {
        let mut stream = ChunkedStream::new(vec![b"abc\r\n".to_vec()]);
        let request = RequestContext::from_verb_args(b"DATE", b"");
        let mut scratch = [0u8; 16];

        let err = read_single_line_reply(&mut stream, &request, &mut scratch)
            .await
            .expect_err("nonnumeric reply should be invalid");

        assert!(matches!(
            err,
            SingleLineReplyReadError::Invalid { bytes_read: 5 }
        ));
        assert_eq!(&scratch[..5], b"abc\r\n");
    }

    #[tokio::test]
    async fn read_single_line_reply_rejects_packed_trailing_bytes() {
        let packed_reply = b"111 20260501173336\r\n222 next\r\n";
        let mut stream = ChunkedStream::new(vec![packed_reply.to_vec()]);
        let request = RequestContext::from_verb_args(b"DATE", b"");
        let mut scratch = [0u8; 64];

        let err = read_single_line_reply(&mut stream, &request, &mut scratch)
            .await
            .expect_err("packed setup reply must not wait for more bytes");

        assert!(matches!(
            err,
            SingleLineReplyReadError::Invalid { bytes_read } if bytes_read == packed_reply.len()
        ));
    }

    // ─── Hex preview tests ──────────────────────────────────────────────────

    #[test]
    fn test_format_hex_preview_empty() {
        let data = b"";
        let result = format_hex_preview(data, 256);
        assert_eq!(result, "");
    }

    #[test]
    fn test_format_hex_preview_small() {
        let data = b"ABC";
        let result = format_hex_preview(data, 256);
        // A=41, B=42, C=43
        assert_eq!(result, "41 42 43");
    }

    #[test]
    fn test_format_hex_preview_respects_max_bytes() {
        let data = b"ABCDEFGH";
        let result = format_hex_preview(data, 4);
        // Only first 4 bytes: A=41, B=42, C=43, D=44
        assert_eq!(result, "41 42 43 44");
    }

    #[test]
    fn test_format_hex_preview_response_bytes() {
        let data = b"430 No such article\r\n";
        let result = format_hex_preview(data, 256);
        // Should show every byte in the preview
        assert!(result.starts_with("34 33 30 20")); // "430 "
        assert!(result.ends_with("0d 0a")); // \r\n
        assert_eq!(result.split_whitespace().count(), data.len());
    }

    #[test]
    fn test_format_hex_preview_non_ascii() {
        let data = &[0xFF, 0xFE, 0x00, 0x01];
        let result = format_hex_preview(data, 256);
        assert_eq!(result, "ff fe 00 01");
    }

    #[test]
    fn test_format_hex_preview_256_bytes() {
        // Create 300 byte array
        let data: Vec<u8> = (0..=255).chain(0..44).collect();
        assert_eq!(data.len(), 300);

        let result = format_hex_preview(&data, 256);
        // Should only include first 256 bytes
        assert_eq!(result.split_whitespace().count(), 256);

        // Verify last hex is "ff" (byte 255)
        assert!(result.ends_with("ff"));
    }

    proptest::proptest! {
        #[test]
        fn prop_capabilities_advertises_extensions_consistent_with_routing_mode_and_auth(
            mode_idx in 0u8..3u8,
            auth_enabled in proptest::prelude::any::<bool>(),
            over in proptest::prelude::any::<bool>(),
            hdr in proptest::prelude::any::<bool>(),
        ) {
            use crate::command::{AuthenticationAccess, CommandHandler, CommandPlan};
            use crate::config::RoutingMode;
            use crate::protocol::RequestContext;

            let mode = match mode_idx {
                0 => RoutingMode::PerCommand,
                1 => RoutingMode::Stateful,
                _ => RoutingMode::Hybrid,
            };

            let extensions = ExtensionCaps { over, hdr };
            let raw = capabilities_response_for_extensions(mode, auth_enabled, extensions);
            let text = std::str::from_utf8(raw).expect("capabilities response is UTF-8");
            let lines: Vec<&str> = text.lines().collect();
            proptest::prop_assert_eq!(lines.first().copied(), Some("101 Capability list:"));
            proptest::prop_assert_eq!(lines.last().copied(), Some("."));

            let has_line = |cap: &str| lines.contains(&cap);
            proptest::prop_assert!(has_line("VERSION 2"));
            proptest::prop_assert_eq!(has_line("AUTHINFO USER"), auth_enabled);

            let over_req = RequestContext::parse(b"OVER 1-10\r\n").unwrap();
            let hdr_req = RequestContext::parse(b"HDR Subject 1-10\r\n").unwrap();
            let over_plan = CommandHandler::classify_request(
                &over_req,
                AuthenticationAccess::Unrestricted,
                mode,
            );
            let hdr_plan = CommandHandler::classify_request(
                &hdr_req,
                AuthenticationAccess::Unrestricted,
                mode,
            );

            match mode {
                RoutingMode::PerCommand => {
                    proptest::prop_assert!(!has_line("READER"));
                    proptest::prop_assert!(!has_line("OVER"));
                    proptest::prop_assert!(!has_line("HDR"));
                    proptest::prop_assert!(matches!(over_plan, CommandPlan::Reject(_)));
                    proptest::prop_assert!(matches!(hdr_plan, CommandPlan::Reject(_)));
                }
                RoutingMode::Hybrid => {
                    proptest::prop_assert!(has_line("READER"));
                    proptest::prop_assert_eq!(has_line("OVER"), over);
                    proptest::prop_assert_eq!(has_line("HDR"), hdr);
                    proptest::prop_assert!(matches!(over_plan, CommandPlan::SwitchToStateful(_)));
                    proptest::prop_assert!(matches!(hdr_plan, CommandPlan::SwitchToStateful(_)));
                }
                RoutingMode::Stateful => {
                    proptest::prop_assert!(has_line("READER"));
                    proptest::prop_assert_eq!(has_line("OVER"), over);
                    proptest::prop_assert_eq!(has_line("HDR"), hdr);
                    proptest::prop_assert_eq!(
                        over_req.route_class(),
                        crate::protocol::RequestRouteClass::Stateful
                    );
                    proptest::prop_assert_eq!(
                        hdr_req.route_class(),
                        crate::protocol::RequestRouteClass::Stateful
                    );
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn unpooled_capabilities_probe_distinguishes_absent_extensions_from_transport_errors() {
        let pool = crate::pool::BufferPool::new(crate::types::BufferSize::try_new(512).unwrap(), 1);
        for (mut reply, failed) in [
            (b"500 Unknown command\r\n".as_slice(), false),
            (b"403 Internal fault\r\n", false),
            (b"400 Closing\r\n", true),
            (b"", true),
        ] {
            let mut written = Vec::new();
            let result =
                probe_backend_extension_caps_on_stream(&mut reply, &mut written, &pool, None).await;
            assert_eq!(written, b"CAPABILITIES\r\n");
            if failed {
                assert!(result.is_err());
            } else {
                assert_eq!(result.unwrap(), ExtensionCaps::NONE);
            }
        }
        for closed in [true, false] {
            let (mut writer, peer) = tokio::io::duplex(1);
            let _open = (!closed).then_some(peer);
            let error = probe_backend_extension_caps_on_stream(
                &mut tokio::io::empty(),
                &mut writer,
                &pool,
                None,
            )
            .await
            .unwrap_err();
            assert_eq!(
                crate::session::multiline_framing::find_status_line_timeout(&error).is_some(),
                !closed
            );
        }

        let mut stream = ChunkedStream::new(vec![]);
        let request = RequestContext::from_verb_args(b"DATE", b"");
        assert!(
            execute_request_classified(&mut stream, &request, pool.acquire())
                .await
                .is_err()
        );
        assert_eq!(stream.written, b"DATE\r\n");
    }

    #[test]
    fn combined_capabilities_require_support_on_every_backend() {
        let all = ExtensionCaps {
            over: true,
            hdr: true,
        };
        let overview = ExtensionCaps {
            over: true,
            hdr: false,
        };
        let headers = ExtensionCaps {
            over: false,
            hdr: true,
        };
        assert_eq!(overview.intersect(headers), ExtensionCaps::NONE);
        for caps in [overview, headers, all, ExtensionCaps::NONE] {
            assert_eq!(all.intersect(caps), caps);
            assert_eq!(caps.intersect(all), caps);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn partial_or_stalled_probe_never_establishes_capabilities() {
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(4096).unwrap(), 1);
        for prefix in [None, Some(0), Some(5)] {
            let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", 119)
                .max_connections(1)
                .build()
                .unwrap();
            let metrics = crate::metrics::MetricsCollector::new(1);
            let (mut writer, mut peer) = tokio::io::duplex(1);
            let close = async move {
                if let Some(n) = prefix {
                    let mut received = vec![0; n];
                    peer.read_exact(&mut received).await.unwrap();
                    assert_eq!(received, &b"CAPABILITIES\r\n"[..n]);
                } else {
                    // Let the write deadline expire while the other endpoint stays open.
                    tokio::time::sleep(crate::constants::timeout::BACKEND_READ * 2).await;
                }
                drop(peer);
            };
            let mut reader = tokio::io::empty();
            let probe = probe_backend_extension_caps_on_stream_with_metrics(
                &mut reader,
                &mut writer,
                &pool,
                Some(&provider),
                Some((&metrics, crate::types::BackendId::from_index(0))),
            );
            let ((), result) = tokio::join!(biased; close, probe);
            assert!(result.is_err());
            assert!(!provider.should_probe_extension_caps());
            assert!(provider.cached_extension_caps().is_none());
            if let Some(n) = prefix {
                assert_eq!(
                    metrics.snapshot(None).backend_stats[0].bytes_sent.as_u64(),
                    n as u64
                );
            }
        }
    }

    #[tokio::test]
    async fn probe_backend_extension_caps_records_cooldown_on_io_and_session_fatal_errors() {
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(4096).unwrap(), 4);

        // Write error must record cooldown before returning Err.
        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", 119)
            .max_connections(1)
            .build()
            .unwrap();
        let (mut reader, _) = tokio::io::duplex(64);
        let (mut writer, closed_peer) = tokio::io::duplex(64);
        drop(closed_peer);
        assert!(
            probe_backend_extension_caps_on_stream(
                &mut reader,
                &mut writer,
                &pool,
                Some(&provider)
            )
            .await
            .is_err()
        );
        assert!(!provider.should_probe_extension_caps());
        assert!(provider.cached_extension_caps().is_none());

        // Session-fatal replies (400/480/502) must return Err and record cooldown.
        for reply in [
            b"400 Bye\r\n".as_slice(),
            b"480 Authentication required\r\n".as_slice(),
            b"502 Permission denied\r\n".as_slice(),
        ] {
            let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", 119)
                .max_connections(1)
                .build()
                .unwrap();
            let (mut reader, mut server_write) = tokio::io::duplex(128);
            let (mut writer, _server_read) = tokio::io::duplex(128);
            server_write.write_all(reply).await.unwrap();
            assert!(
                probe_backend_extension_caps_on_stream(
                    &mut reader,
                    &mut writer,
                    &pool,
                    Some(&provider),
                )
                .await
                .is_err(),
                "expected error for session-fatal reply {reply:?}"
            );
            assert!(!provider.should_probe_extension_caps());
            assert!(provider.cached_extension_caps().is_none());
        }
    }
}
