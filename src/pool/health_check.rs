//! Health check implementation for pooled connections
//!
//! This module provides health checking functionality for NNTP connections:
//! - TCP-level checks using non-blocking peek
//! - Application-level checks using DATE command
//! - Health check metrics tracking

use deadpool::managed;
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;

use crate::constants::pool::{
    HEALTH_CHECK_BUFFER_SIZE, HEALTH_CHECK_TIMEOUT, TCP_PEEK_BUFFER_SIZE,
};
use crate::stream::ConnectionStream;

#[allow(clippy::cast_precision_loss)] // Failure rates are approximate monitoring values derived from exact counters.
const fn count_as_f64_for_rate(value: u64) -> f64 {
    // Health-check failure rate is an approximate monitoring value. The exact
    // checked/failed counters remain stored as u64.
    value as f64
}

/// Errors that can occur during connection health checks
#[derive(Debug, Error)]
pub enum HealthCheckError {
    /// TCP connection is closed
    #[error("TCP connection closed")]
    TcpClosed,

    /// Unexpected data found in the buffer before health check
    #[error("Unexpected data in buffer")]
    UnexpectedData,

    /// TCP-level error occurred
    #[error("TCP error: {0}")]
    TcpError(std::io::Error),

    /// Failed to write DATE command to the connection
    #[error("Failed to write health check: {0}")]
    WriteError(std::io::Error),

    /// Failed to read response from the connection
    #[error("Failed to read health check response: {0}")]
    ReadError(std::io::Error),

    /// Health check operation timed out
    #[error("Health check timeout")]
    Timeout,

    /// Server returned unexpected response to DATE command
    #[error("Unexpected health check response: {0}")]
    UnexpectedResponse(String),

    /// Connection closed while waiting for health check response
    #[error("Connection closed during health check")]
    ConnectionClosedDuringCheck,
}

impl From<HealthCheckError> for managed::RecycleError<crate::connection_error::ConnectionError> {
    fn from(err: HealthCheckError) -> Self {
        Self::Message(err.to_string().into())
    }
}

/// Metrics for periodic health checks (lock-free)
#[derive(Debug, Default)]
pub struct HealthCheckMetrics {
    /// Total number of health check cycles run
    cycles_run: AtomicU64,
    /// Total number of connections checked
    connections_checked: AtomicU64,
    /// Total number of connections that failed health checks
    connections_failed: AtomicU64,
}

impl HealthCheckMetrics {
    /// Create a new metrics instance
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a health check cycle
    pub fn record_cycle(&self, checked: u64, failed: u64) {
        self.cycles_run.fetch_add(1, Ordering::Relaxed);
        self.connections_checked
            .fetch_add(checked, Ordering::Relaxed);
        self.connections_failed.fetch_add(failed, Ordering::Relaxed);
    }

    /// Get the failure rate (0.0 to 1.0)
    pub fn failure_rate(&self) -> f64 {
        let checked = self.connections_checked.load(Ordering::Relaxed);
        if checked == 0 {
            0.0
        } else {
            let failed = self.connections_failed.load(Ordering::Relaxed);
            count_as_f64_for_rate(failed) / count_as_f64_for_rate(checked)
        }
    }

    /// Get total cycles run
    pub fn cycles_run(&self) -> u64 {
        self.cycles_run.load(Ordering::Relaxed)
    }

    /// Get total connections checked
    pub fn connections_checked(&self) -> u64 {
        self.connections_checked.load(Ordering::Relaxed)
    }

    /// Get total connections failed
    pub fn connections_failed(&self) -> u64 {
        self.connections_failed.load(Ordering::Relaxed)
    }
}

/// An idle connection must have neither buffered bytes nor readable input.
/// Peek at the underlying socket so a failed check can never consume part
/// of an NNTP reply or a TLS record.
///
/// # Errors
/// Returns a recycle error when the connection is closed, has queued backend bytes,
/// or the underlying TCP socket reports a health-check failure.
pub fn check_tcp_alive(
    conn: &mut ConnectionStream,
) -> managed::RecycleResult<crate::connection_error::ConnectionError> {
    if conn.has_pending_bytes() || conn.has_buffered_transport_bytes() {
        return Err(HealthCheckError::UnexpectedData.into());
    }

    let tcp = conn.underlying_tcp_stream();
    let mut buf = [std::mem::MaybeUninit::uninit(); TCP_PEEK_BUFFER_SIZE];
    match tcp.try_io(tokio::io::Interest::READABLE, || {
        socket2::SockRef::from(tcp).peek(&mut buf)
    }) {
        Ok(0) => Err(HealthCheckError::TcpClosed.into()),
        Ok(_) => Err(HealthCheckError::UnexpectedData.into()),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        Err(err) => Err(HealthCheckError::TcpError(err).into()),
    }
}

/// Require the DATE status and its mandatory text separator.
#[inline]
fn validate_date_response(response: &str) -> Result<(), HealthCheckError> {
    if crate::protocol::StatusCode::parse(response.as_bytes())
        == Some(crate::protocol::StatusCode::new(111))
        && response.as_bytes().get(3) == Some(&b' ')
    {
        Ok(())
    } else {
        Err(HealthCheckError::UnexpectedResponse(response.to_string()))
    }
}

async fn read_date_response<C>(conn: &mut C) -> Result<String, HealthCheckError>
where
    C: AsyncRead + Unpin,
{
    let mut response_buf = [0u8; HEALTH_CHECK_BUFFER_SIZE];
    let request = crate::protocol::RequestContext::from_verb_args(b"DATE", b"");

    // Keep DATE response framing behind the backend facade. Health checks care
    // only about the final reply string or the typed failure, never about
    // partial line state.
    crate::session::backend::read_single_line_reply(conn, &request, &mut response_buf)
        .await
        .map_err(|err| match err {
            crate::session::backend::SingleLineReplyReadError::Full { bytes_read }
            | crate::session::backend::SingleLineReplyReadError::Invalid { bytes_read } => {
                HealthCheckError::UnexpectedResponse(
                    String::from_utf8_lossy(&response_buf[..bytes_read]).into_owned(),
                )
            }
            crate::session::backend::SingleLineReplyReadError::Io(err) => {
                HealthCheckError::ReadError(err)
            }
            crate::session::backend::SingleLineReplyReadError::Closed => {
                HealthCheckError::ConnectionClosedDuringCheck
            }
        })
}

/// Application-level health check using DATE command
///
/// Sends DATE command and verifies response to ensure the NNTP connection
/// is still functional. This detects server-side timeouts that TCP keepalive
/// might miss.
///
/// # Errors
/// Returns `HealthCheckError` when writing `DATE` fails, the response times out,
/// the backend closes the connection, or the reply is not a valid `111` response.
pub async fn check_date_response<C>(conn: &mut C) -> Result<(), HealthCheckError>
where
    C: AsyncRead + AsyncWrite + Unpin,
{
    // Wrap entire health check in single timeout
    let health_check = async {
        // Send DATE command
        crate::protocol::RequestContext::from_verb_args(b"DATE", b"")
            .send_to(conn)
            .await
            .map_err(HealthCheckError::WriteError)?;

        let response = read_date_response(conn).await?;
        validate_date_response(&response)
    };

    // Apply timeout and convert errors
    timeout(HEALTH_CHECK_TIMEOUT, health_check)
        .await
        .map_err(|_| HealthCheckError::Timeout)?
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // These tests assert exact health-check failure rates from fixed counters.
mod tests {
    use super::*;
    use crate::constants::pool::DATE_COMMAND;
    use std::collections::VecDeque;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::AsyncWrite;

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
                    self.chunks.push_front(chunk[len..].to_vec());
                }
            }
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for ChunkedStream {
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

    #[test]
    fn test_health_check_metrics_new() {
        let metrics = HealthCheckMetrics::new();
        assert_eq!(metrics.cycles_run(), 0);
        assert_eq!(metrics.connections_checked(), 0);
        assert_eq!(metrics.connections_failed(), 0);
        assert_eq!(metrics.failure_rate(), 0.0);
    }

    #[test]
    fn test_health_check_metrics_record_cycle() {
        let metrics = HealthCheckMetrics::new();

        metrics.record_cycle(10, 2);
        assert_eq!(metrics.cycles_run(), 1);
        assert_eq!(metrics.connections_checked(), 10);
        assert_eq!(metrics.connections_failed(), 2);
        assert_eq!(metrics.failure_rate(), 0.2);

        metrics.record_cycle(5, 1);
        assert_eq!(metrics.cycles_run(), 2);
        assert_eq!(metrics.connections_checked(), 15);
        assert_eq!(metrics.connections_failed(), 3);
        assert_eq!(metrics.failure_rate(), 0.2);
    }

    #[test]
    fn test_health_check_metrics_failure_rate() {
        let metrics = HealthCheckMetrics::new();

        // No failures
        metrics.record_cycle(10, 0);
        assert_eq!(metrics.failure_rate(), 0.0);

        // 50% failure rate
        metrics.record_cycle(10, 5);
        assert!((metrics.failure_rate() - 0.25).abs() < 0.01);

        // 100% failure rate cycle
        metrics.record_cycle(10, 10);
        assert!((metrics.failure_rate() - 0.5).abs() < 0.01);
    }

    #[test]
    fn test_health_check_metrics_zero_checked() {
        let metrics = HealthCheckMetrics::new();
        assert_eq!(metrics.failure_rate(), 0.0);
    }

    #[test]
    fn test_health_check_metrics_multiple_cycles() {
        let metrics = HealthCheckMetrics::new();

        for i in 1..=5 {
            metrics.record_cycle(10, 1);
            assert_eq!(metrics.cycles_run(), i);
        }

        assert_eq!(metrics.connections_checked(), 50);
        assert_eq!(metrics.connections_failed(), 5);
        assert_eq!(metrics.failure_rate(), 0.1);
    }

    #[tokio::test]
    async fn compressed_date_check_flushes_before_waiting_for_reply() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (proxy, backend) = tokio::io::duplex(1024);
        let mut proxy = crate::compression::DecompressStream::new(proxy);
        let mut backend = crate::compression::DecompressStream::new(backend);
        let server = tokio::spawn(async move {
            let mut command = [0; 6];
            backend.read_exact(&mut command).await.unwrap();
            assert_eq!(&command, b"DATE\r\n");
            backend.write_all(b"111 20261022000000\r\n").await.unwrap();
            backend.flush().await.unwrap();
        });
        let result = check_date_response(&mut proxy).await;
        if result.is_err() {
            server.abort();
        }
        assert!(result.is_ok(), "compressed health check failed: {result:?}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn idle_probe_rejects_socket_data_without_consuming_it() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (peer, accepted) = tokio::join!(
            tokio::net::TcpStream::connect(listener.local_addr().unwrap()),
            listener.accept()
        );
        let mut peer = peer.unwrap();
        let mut conn = ConnectionStream::plain(accepted.unwrap().0);
        peer.write_all(b"xyz").await.unwrap();
        peer.shutdown().await.unwrap();
        conn.underlying_tcp_stream().peek(&mut [0]).await.unwrap();

        assert!(check_tcp_alive(&mut conn).is_err());
        let mut remaining = Vec::new();
        conn.read_to_end(&mut remaining).await.unwrap();
        assert_eq!(remaining, b"xyz");
    }

    #[tokio::test]
    async fn test_tcp_alive_check_rejects_queued_backend_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_handle =
            tokio::spawn(async move { tokio::net::TcpStream::connect(addr).await.unwrap() });
        let (server_stream, _) = listener.accept().await.unwrap();
        let _client = client_handle.await.unwrap();

        let mut conn = ConnectionStream::plain(server_stream);
        conn.queue_pending_bytes(b"430 stale response\r\n").unwrap();

        let result = check_tcp_alive(&mut conn);
        assert!(
            result.is_err(),
            "connections with queued backend bytes must not recycle"
        );
    }

    #[test]
    fn test_health_check_error_display() {
        assert_eq!(
            HealthCheckError::TcpClosed.to_string(),
            "TCP connection closed"
        );
        assert_eq!(
            HealthCheckError::UnexpectedData.to_string(),
            "Unexpected data in buffer"
        );
        assert_eq!(
            HealthCheckError::Timeout.to_string(),
            "Health check timeout"
        );
        assert_eq!(
            HealthCheckError::ConnectionClosedDuringCheck.to_string(),
            "Connection closed during health check"
        );
    }

    #[test]
    fn test_health_check_error_unexpected_response() {
        let err = HealthCheckError::UnexpectedResponse("500 Error".to_string());
        assert_eq!(
            err.to_string(),
            "Unexpected health check response: 500 Error"
        );
    }

    #[test]
    fn test_health_check_error_tcp_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset");
        let err = HealthCheckError::TcpError(io_err);
        assert!(err.to_string().contains("TCP error"));
        assert!(err.to_string().contains("reset"));
    }

    #[test]
    fn test_health_check_error_write_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe");
        let err = HealthCheckError::WriteError(io_err);
        assert!(err.to_string().contains("Failed to write health check"));
    }

    #[test]
    fn test_health_check_error_read_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout");
        let err = HealthCheckError::ReadError(io_err);
        assert!(
            err.to_string()
                .contains("Failed to read health check response")
        );
    }

    // DATE response validation tests

    #[test]
    fn test_validate_date_response_success() {
        // Standard DATE response format
        assert!(validate_date_response("111 20231215120000\r\n").is_ok());
    }

    #[test]
    fn test_validate_date_response_success_minimal() {
        // Minimal valid response (just "111 " prefix)
        assert!(validate_date_response("111 \r\n").is_ok());
    }

    #[test]
    fn test_validate_date_response_success_with_extra() {
        // Extra data after timestamp is OK
        assert!(validate_date_response("111 20231215120000 extra info\r\n").is_ok());
    }

    #[test]
    fn test_validate_date_response_wrong_code() {
        // Wrong status code
        let result = validate_date_response("200 OK\r\n");
        assert!(result.is_err());
        match result {
            Err(HealthCheckError::UnexpectedResponse(msg)) => {
                assert_eq!(msg, "200 OK\r\n");
            }
            _ => panic!("Expected UnexpectedResponse error"),
        }
    }

    #[test]
    fn test_validate_date_response_error_code() {
        // Error codes (4xx, 5xx) should fail
        assert!(validate_date_response("400 Bad Request\r\n").is_err());
        assert!(validate_date_response("500 Server Error\r\n").is_err());
    }

    #[test]
    fn test_validate_date_response_empty() {
        // Empty response
        let result = validate_date_response("");
        assert!(result.is_err());
    }

    #[test]
    fn test_validate_date_response_malformed() {
        // Malformed responses
        assert!(validate_date_response("not a valid response").is_err());
        assert!(validate_date_response("1\r\n").is_err());
        assert!(validate_date_response("11 \r\n").is_err()); // Too short prefix
    }

    #[test]
    fn test_validate_date_response_partial_match() {
        // Starts with "11" but not "111 "
        assert!(validate_date_response("110 Info\r\n").is_err());
        assert!(validate_date_response("112 Other\r\n").is_err());
    }

    #[test]
    fn test_validate_date_response_no_space() {
        // Missing space after "111"
        assert!(validate_date_response("11120231215120000\r\n").is_err());
    }

    #[test]
    fn test_validate_date_response_whitespace_prefix() {
        // Leading whitespace should fail
        assert!(validate_date_response(" 111 20231215120000\r\n").is_err());
        assert!(validate_date_response("\r\n111 20231215120000\r\n").is_err());
    }

    #[test]
    fn test_validate_date_response_case_sensitivity() {
        // Status codes are numeric, so no case issues, but test weird inputs
        assert!(validate_date_response("111 lowercase\r\n").is_ok());
        assert!(validate_date_response("111 UPPERCASE\r\n").is_ok());
    }

    #[test]
    fn test_validate_date_response_unicode() {
        // Unicode in timestamp portion (unusual but should work if starts with "111 ")
        assert!(validate_date_response("111 日本語\r\n").is_ok());
    }

    #[test]
    fn test_validate_date_response_realistic_examples() {
        // Real-world examples from different NNTP servers
        assert!(validate_date_response("111 20231215120530\r\n").is_ok());
        assert!(validate_date_response("111 19700101000000\r\n").is_ok());
        assert!(validate_date_response("111 20991231235959\r\n").is_ok());
    }

    #[tokio::test]
    async fn test_check_date_response_reads_split_reply() {
        let mut stream = ChunkedStream::new(vec![b"111 20231215".to_vec(), b"120000\r\n".to_vec()]);

        let result = check_date_response(&mut stream).await;
        assert!(
            result.is_ok(),
            "split DATE responses should be consumed fully"
        );
        assert_eq!(stream.written, DATE_COMMAND);
    }

    #[tokio::test]
    async fn test_check_date_response_rejects_invalid_reply_bytes() {
        let mut stream = ChunkedStream::new(vec![b"abc\r\n".to_vec()]);

        let result = check_date_response(&mut stream).await;

        match result {
            Err(HealthCheckError::UnexpectedResponse(response)) => {
                assert_eq!(response, "abc\r\n");
            }
            other => panic!("Expected invalid DATE response, got {other:?}"),
        }
    }
}
