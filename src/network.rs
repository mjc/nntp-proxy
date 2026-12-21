//! Network socket optimization utilities
//!
//! This module provides utilities for optimizing TCP socket performance
//! for high-throughput NNTP transfers.
//!
use anyhow::{Context, Result};
use socket2::SockRef;
use std::io::ErrorKind;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tracing::{debug, error, warn};

/// Delay before retrying `accept()` after a resource-exhaustion or unexpected listener error.
pub(crate) const ACCEPT_RETRY_BACKOFF: Duration = Duration::from_millis(100);

/// Minimum interval between repeated warning logs for non-transient `accept()` errors.
const ACCEPT_WARN_INTERVAL: Duration = Duration::from_secs(5);

/// `TCP_USER_TIMEOUT` - faster dead connection detection on Linux
#[cfg(target_os = "linux")]
const TCP_USER_TIMEOUT: Duration = Duration::from_secs(30);

/// `IP_TOS` value for throughput optimization
#[cfg(target_os = "linux")]
const TOS_THROUGHPUT: u32 = 0x08;

/// Classification of `TcpListener::accept` errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcceptErrorKind {
    /// Per-connection or spurious wake error; safe to retry immediately.
    Transient,
    /// Descriptor, buffer, or memory exhaustion; back off briefly so active tasks can drain.
    ResourceExhausted,
    /// Unclassified OS error; back off briefly so the accept loop stays alive without spinning.
    OtherRecoverable,
    /// Permanent listener error; stop the accept loop instead of retrying forever.
    Fatal,
}

/// Action for an accept loop to take after a listener `accept()` error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcceptErrorAction {
    /// Transient error; retry immediately.
    RetryImmediately,
    /// Recoverable error; back off before retrying.
    Backoff(Duration),
    /// Permanent error; terminate the accept loop.
    Fatal,
}

#[must_use]
pub(crate) fn classify_accept_error(err: &std::io::Error) -> AcceptErrorKind {
    if is_fatal_accept_error(err) {
        return AcceptErrorKind::Fatal;
    }

    if is_resource_exhaustion_accept_error(err) {
        return AcceptErrorKind::ResourceExhausted;
    }

    match err.kind() {
        ErrorKind::ConnectionAborted
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionRefused
        | ErrorKind::Interrupted
        | ErrorKind::WouldBlock
        | ErrorKind::TimedOut => AcceptErrorKind::Transient,
        _ => AcceptErrorKind::OtherRecoverable,
    }
}

fn is_fatal_accept_error(err: &std::io::Error) -> bool {
    if matches!(err.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported) {
        return true;
    }

    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        use rustix::io::Errno;
        let errno = Errno::from_raw_os_error(code);
        return errno == Errno::BADF
            || errno == Errno::INVAL
            || errno == Errno::NOTSOCK
            || errno == Errno::OPNOTSUPP
            || errno == Errno::NOTSUP;
    }

    false
}

fn is_resource_exhaustion_accept_error(err: &std::io::Error) -> bool {
    if err.kind() == ErrorKind::OutOfMemory {
        return true;
    }

    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        use rustix::io::Errno;
        let errno = Errno::from_raw_os_error(code);
        return errno == Errno::MFILE
            || errno == Errno::NFILE
            || errno == Errno::NOBUFS
            || errno == Errno::NOMEM;
    }

    false
}

/// Rate-limited logger and backoff advisor for listener `accept()` errors.
#[derive(Debug, Default)]
pub(crate) struct AcceptErrorMonitor {
    last_warn_at: Option<Instant>,
    suppressed_warnings: u64,
}

impl AcceptErrorMonitor {
    pub(crate) fn on_error(&mut self, listener: &str, err: &std::io::Error) -> AcceptErrorAction {
        self.on_error_at(listener, err, Instant::now())
    }

    fn on_error_at(
        &mut self,
        listener: &str,
        err: &std::io::Error,
        now: Instant,
    ) -> AcceptErrorAction {
        match classify_accept_error(err) {
            AcceptErrorKind::Transient => {
                debug!(listener, error = %err, "Ignoring transient accept error");
                AcceptErrorAction::RetryImmediately
            }
            AcceptErrorKind::ResourceExhausted | AcceptErrorKind::OtherRecoverable => {
                self.warn_rate_limited(listener, err, now);
                AcceptErrorAction::Backoff(ACCEPT_RETRY_BACKOFF)
            }
            AcceptErrorKind::Fatal => {
                error!(
                    listener,
                    error = %err,
                    "Listener accept failed permanently; stopping accept loop"
                );
                AcceptErrorAction::Fatal
            }
        }
    }

    fn warn_rate_limited(&mut self, listener: &str, err: &std::io::Error, now: Instant) {
        let should_warn = self
            .last_warn_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= ACCEPT_WARN_INTERVAL);
        if should_warn {
            warn!(
                listener,
                error = %err,
                suppressed = self.suppressed_warnings,
                backoff_ms = ACCEPT_RETRY_BACKOFF.as_millis(),
                "Listener accept failed; backing off before retrying"
            );
            self.last_warn_at = Some(now);
            self.suppressed_warnings = 0;
        } else {
            self.suppressed_warnings = self.suppressed_warnings.saturating_add(1);
        }
    }
}

/// Apply core TCP optimizations to a socket reference
fn apply_core_optimizations(
    sock_ref: &SockRef,
    recv_buffer_size: usize,
    send_buffer_size: usize,
) -> Result<()> {
    if recv_buffer_size > 0 {
        sock_ref
            .set_recv_buffer_size(recv_buffer_size)
            .context("Failed to set TCP receive buffer size")?;
    }

    if send_buffer_size > 0 {
        sock_ref
            .set_send_buffer_size(send_buffer_size)
            .context("Failed to set TCP send buffer size")?;
    }

    // Leave SO_LINGER unset: Linux blocks close() synchronously up to the
    // linger timeout on non-blocking sockets with unacked data; TCP_USER_TIMEOUT
    // handles dead peers asynchronously.
    sock_ref
        .set_tcp_nodelay(true)
        .context("Failed to set TCP_NODELAY")?;

    Ok(())
}

/// Apply Linux-specific TCP optimizations (best-effort)
#[cfg(target_os = "linux")]
fn apply_linux_optimizations(sock_ref: &SockRef, context: &str) {
    [
        (
            "TCP_USER_TIMEOUT",
            sock_ref.set_tcp_user_timeout(Some(TCP_USER_TIMEOUT)),
        ),
        ("IP_TOS", sock_ref.set_tos_v4(TOS_THROUGHPUT)),
    ]
    .into_iter()
    .filter_map(|(name, result)| result.err().map(|e| (name, e)))
    .for_each(|(name, err)| {
        debug!("Failed to set {} on {}: {}", name, context, err);
    });
}

/// Get platform-specific optimization description
const fn platform_optimization_desc() -> &'static str {
    match () {
        #[cfg(target_os = "linux")]
        () => ", tcp_user_timeout=30s, tos=0x08",
        #[cfg(target_os = "windows")]
        () => " (Windows)",
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        () => "",
    }
}

/// Apply TCP optimizations for high-throughput client sockets.
pub(crate) fn optimize_tcp_stream(
    stream: &TcpStream,
    recv_buffer_size: usize,
    send_buffer_size: usize,
) -> Result<()> {
    let sock_ref = SockRef::from(stream);

    apply_core_optimizations(&sock_ref, recv_buffer_size, send_buffer_size)
        .context("Failed to apply core TCP optimizations")?;

    #[cfg(target_os = "linux")]
    apply_linux_optimizations(&sock_ref, "TCP stream");

    debug!(
        "Applied TCP optimizations: recv_buffer={}, send_buffer={}, nodelay=true{}",
        recv_buffer_size,
        send_buffer_size,
        platform_optimization_desc()
    );

    Ok(())
}

/// Drive an optional accept-retry backoff sleep across `tokio::select!` iterations
/// without resetting the timer when sibling branches wake.
pub(crate) async fn wait_optional_backoff(
    backoff: &mut Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
) {
    if let Some(sleep) = backoff.as_mut() {
        sleep.as_mut().await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::socket::{HIGH_THROUGHPUT_RECV_BUFFER, HIGH_THROUGHPUT_SEND_BUFFER};
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    #[test]
    fn test_buffer_sizes_are_equal() {
        assert_eq!(HIGH_THROUGHPUT_RECV_BUFFER, HIGH_THROUGHPUT_SEND_BUFFER);
    }

    #[test]
    fn test_platform_optimization_desc() {
        let desc = platform_optimization_desc();
        #[cfg(target_os = "linux")]
        assert!(desc.contains("tcp_user_timeout"));
        #[cfg(target_os = "windows")]
        assert!(desc.contains("Windows"));
        // Just verify it doesn't panic on other platforms
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let _ = desc;
    }

    #[tokio::test]
    async fn test_optimize_tcp_stream_leaves_so_linger_unset_and_drop_nonblocking() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (peer, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let _peer = peer.unwrap();
        let (mut accepted, _) = accepted.unwrap();

        optimize_tcp_stream(&accepted, 0, 0).unwrap();
        let linger = SockRef::from(&accepted).linger().unwrap();
        assert_eq!(
            linger, None,
            "SO_LINGER must stay unset on accepted client sockets"
        );

        // Fill the send buffer without the peer reading, then verify drop returns immediately.
        let chunk = vec![0x5a_u8; 64 * 1024];
        while let Ok(Ok(())) =
            tokio::time::timeout(Duration::from_millis(50), accepted.write_all(&chunk)).await
        {
        }
        let drop_start = Instant::now();
        drop(accepted);
        assert!(
            drop_start.elapsed() < Duration::from_millis(200),
            "dropping a full accepted stream must not block on SO_LINGER"
        );
    }

    #[test]
    fn classify_accept_errors_separates_transient_from_resource_exhaustion() {
        for kind in [
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionRefused,
            ErrorKind::Interrupted,
            ErrorKind::WouldBlock,
            ErrorKind::TimedOut,
        ] {
            let err = std::io::Error::from(kind);
            assert_eq!(classify_accept_error(&err), AcceptErrorKind::Transient);
        }

        assert_eq!(
            classify_accept_error(&std::io::Error::from(ErrorKind::OutOfMemory)),
            AcceptErrorKind::ResourceExhausted
        );

        #[cfg(unix)]
        {
            use rustix::io::Errno;
            for errno in [Errno::MFILE, Errno::NFILE, Errno::NOBUFS, Errno::NOMEM] {
                let err = std::io::Error::from_raw_os_error(errno.raw_os_error());
                assert_eq!(
                    classify_accept_error(&err),
                    AcceptErrorKind::ResourceExhausted
                );
            }
        }

        let other = std::io::Error::other("unexpected listener error");
        assert_eq!(
            classify_accept_error(&other),
            AcceptErrorKind::OtherRecoverable
        );
    }

    #[test]
    fn accept_error_monitor_rate_limits_warnings_and_skips_backoff_for_transient() {
        let mut monitor = AcceptErrorMonitor::default();
        assert_eq!(
            monitor.on_error("test", &std::io::Error::from(ErrorKind::ConnectionAborted)),
            AcceptErrorAction::RetryImmediately
        );

        #[cfg(unix)]
        let exhaust = std::io::Error::from_raw_os_error(rustix::io::Errno::MFILE.raw_os_error());
        #[cfg(not(unix))]
        let exhaust = std::io::Error::from(ErrorKind::OutOfMemory);

        assert_eq!(
            monitor.on_error("test", &exhaust),
            AcceptErrorAction::Backoff(ACCEPT_RETRY_BACKOFF)
        );
        assert_eq!(monitor.suppressed_warnings, 0);
        assert_eq!(
            monitor.on_error("test", &exhaust),
            AcceptErrorAction::Backoff(ACCEPT_RETRY_BACKOFF)
        );
        assert_eq!(monitor.suppressed_warnings, 1);

        #[cfg(unix)]
        for errno in [
            rustix::io::Errno::BADF,
            rustix::io::Errno::INVAL,
            rustix::io::Errno::NOTSOCK,
            rustix::io::Errno::OPNOTSUPP,
            rustix::io::Errno::NOTSUP,
        ] {
            let err = std::io::Error::from_raw_os_error(errno.raw_os_error());
            assert_eq!(classify_accept_error(&err), AcceptErrorKind::Fatal);
            assert_eq!(monitor.on_error("test", &err), AcceptErrorAction::Fatal);
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        #[test]
        fn prop_accept_error_classification_and_monitor_backoff_invariants(
            events in proptest::collection::vec(0u8..13u8, 1..=40),
        ) {
            let mut monitor = AcceptErrorMonitor::default();
            let mut saw_non_transient = false;
            let mut expected_suppressed = 0u64;

            let base_time = Instant::now();
            for tag in events {
                let (err, expected_kind) = match tag {
                    0 => (std::io::Error::from(ErrorKind::ConnectionAborted), AcceptErrorKind::Transient),
                    1 => (std::io::Error::from(ErrorKind::ConnectionReset), AcceptErrorKind::Transient),
                    2 => (std::io::Error::from(ErrorKind::ConnectionRefused), AcceptErrorKind::Transient),
                    3 => (std::io::Error::from(ErrorKind::Interrupted), AcceptErrorKind::Transient),
                    4 => (std::io::Error::from(ErrorKind::WouldBlock), AcceptErrorKind::Transient),
                    5 => (std::io::Error::from(ErrorKind::TimedOut), AcceptErrorKind::Transient),
                    6 => (std::io::Error::from(ErrorKind::OutOfMemory), AcceptErrorKind::ResourceExhausted),
                    #[cfg(unix)]
                    7 => (
                        std::io::Error::from_raw_os_error(rustix::io::Errno::MFILE.raw_os_error()),
                        AcceptErrorKind::ResourceExhausted,
                    ),
                    #[cfg(unix)]
                    8 => (
                        std::io::Error::from_raw_os_error(rustix::io::Errno::NFILE.raw_os_error()),
                        AcceptErrorKind::ResourceExhausted,
                    ),
                    #[cfg(unix)]
                    9 => (
                        std::io::Error::from_raw_os_error(rustix::io::Errno::NOBUFS.raw_os_error()),
                        AcceptErrorKind::ResourceExhausted,
                    ),
                    #[cfg(unix)]
                    10 => (
                        std::io::Error::from_raw_os_error(rustix::io::Errno::NOMEM.raw_os_error()),
                        AcceptErrorKind::ResourceExhausted,
                    ),
                    11 => (std::io::Error::from(ErrorKind::PermissionDenied), AcceptErrorKind::OtherRecoverable),
                    _ => (std::io::Error::other("other accept error"), AcceptErrorKind::OtherRecoverable),
                };

                proptest::prop_assert_eq!(classify_accept_error(&err), expected_kind);
                let action = monitor.on_error_at("prop", &err, base_time);
                match expected_kind {
                    AcceptErrorKind::Transient => {
                        proptest::prop_assert_eq!(action, AcceptErrorAction::RetryImmediately);
                    }
                    AcceptErrorKind::ResourceExhausted | AcceptErrorKind::OtherRecoverable => {
                        proptest::prop_assert_eq!(action, AcceptErrorAction::Backoff(ACCEPT_RETRY_BACKOFF));
                        if saw_non_transient {
                            expected_suppressed += 1;
                        } else {
                            saw_non_transient = true;
                        }
                    }
                    AcceptErrorKind::Fatal => {
                        proptest::prop_assert_eq!(action, AcceptErrorAction::Fatal);
                    }
                }
                proptest::prop_assert_eq!(monitor.suppressed_warnings, expected_suppressed);
            }

            // Advancing the controlled clock to the interval boundary must emit a fresh
            // warning and reset suppressed_warnings to 0.
            let boundary_err = std::io::Error::from(ErrorKind::OutOfMemory);
            proptest::prop_assert_eq!(
                monitor.on_error_at("prop", &boundary_err, base_time + ACCEPT_WARN_INTERVAL),
                AcceptErrorAction::Backoff(ACCEPT_RETRY_BACKOFF)
            );
            proptest::prop_assert_eq!(monitor.suppressed_warnings, 0);
        }
    }
}
