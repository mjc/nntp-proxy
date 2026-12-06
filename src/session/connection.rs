//! Connection utilities for stateful session handling
//!
//! Handles connection error logging for session handlers.

use tracing::{debug, warn};

use crate::types::TransferMetrics;

/// Whether a client session had authenticated when an error was logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAuthLogState {
    Anonymous,
    Authenticated,
}

impl ClientAuthLogState {
    /// Convert a boolean authentication flag into a log-safe state label.
    #[must_use]
    pub const fn from_authenticated(authenticated: bool) -> Self {
        if authenticated {
            Self::Authenticated
        } else {
            Self::Anonymous
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Anonymous => crate::constants::user::ANONYMOUS,
            Self::Authenticated => "authenticated",
        }
    }
}

/// Log client disconnect/error with appropriate log level and context
pub fn log_client_error(
    client_addr: impl std::fmt::Display,
    auth_state: ClientAuthLogState,
    error: &std::io::Error,
    metrics: TransferMetrics,
) {
    let (c2b, b2c) = metrics.as_tuple();
    let auth_label = auth_state.label();
    match error.kind() {
        std::io::ErrorKind::UnexpectedEof => {
            debug!(
                authenticated = matches!(auth_state, ClientAuthLogState::Authenticated),
                "Client {} ({}) closed connection (EOF) | ↑{} ↓{}",
                client_addr,
                auth_label,
                crate::formatting::format_bytes(c2b),
                crate::formatting::format_bytes(b2c)
            );
        }
        std::io::ErrorKind::BrokenPipe => {
            debug!(
                authenticated = matches!(auth_state, ClientAuthLogState::Authenticated),
                "Client {} ({}) connection broken pipe | ↑{} ↓{}",
                client_addr,
                auth_label,
                crate::formatting::format_bytes(c2b),
                crate::formatting::format_bytes(b2c)
            );
        }
        std::io::ErrorKind::ConnectionReset => {
            warn!(
                authenticated = matches!(auth_state, ClientAuthLogState::Authenticated),
                "Client {} ({}) connection reset | ↑{} ↓{}",
                client_addr,
                auth_label,
                crate::formatting::format_bytes(c2b),
                crate::formatting::format_bytes(b2c)
            );
        }
        _ => {
            warn!(
                authenticated = matches!(auth_state, ClientAuthLogState::Authenticated),
                "Error reading from client {} ({}): {} ({:?}) | ↑{} ↓{}",
                client_addr,
                auth_label,
                error,
                error.kind(),
                crate::formatting::format_bytes(c2b),
                crate::formatting::format_bytes(b2c)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{BackendToClientBytes, ClientToBackendBytes};
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct TestLogBuffer(Arc<Mutex<Vec<u8>>>);

    struct TestLogWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for TestLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestLogBuffer {
        type Writer = TestLogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            TestLogWriter(Arc::clone(&self.0))
        }
    }

    #[test]
    fn test_log_client_error_redacts_usernames_and_preserves_context() {
        let metrics = TransferMetrics {
            client_to_backend: ClientToBackendBytes::new(100),
            backend_to_client: BackendToClientBytes::new(200),
        };
        let logs = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(TestLogBuffer(Arc::clone(&logs)))
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            for kind in [
                std::io::ErrorKind::UnexpectedEof,
                std::io::ErrorKind::BrokenPipe,
                std::io::ErrorKind::ConnectionReset,
                std::io::ErrorKind::TimedOut,
            ] {
                let err = std::io::Error::new(kind, "test error");
                log_client_error(
                    "127.0.0.1:1234",
                    ClientAuthLogState::from_authenticated(true),
                    &err,
                    metrics,
                );
                log_client_error(
                    "127.0.0.1:1234",
                    ClientAuthLogState::from_authenticated(false),
                    &err,
                    metrics,
                );
            }
        });

        let captured = String::from_utf8(
            logs.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        )
        .expect("captured tracing output should be valid UTF-8");
        assert!(captured.contains("127.0.0.1:1234"), "{captured}");
        assert!(captured.contains("(authenticated)"), "{captured}");
        assert!(
            captured.contains(&format!("({})", crate::constants::user::ANONYMOUS)),
            "{captured}"
        );
        assert!(captured.contains("authenticated=true"), "{captured}");
        assert!(captured.contains("authenticated=false"), "{captured}");
    }
}
