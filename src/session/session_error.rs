//! Session-level error enum with explicit client-disconnect classification.
//!
//! Replaces the `is_client_disconnect_error` downcast pattern with a typed enum
//! that carries the disconnect signal through the entire handler stack without
//! any `downcast_ref` inspection at each call site.

use std::fmt;

/// Session-level error that carries the client-disconnect signal through the handler stack.
///
/// Control flow:
/// - `ClientDisconnect` — client closed connection; don't log, don't retry, propagate cleanly
/// - `Backend` — log, and retry only when the client has not already been written
///
/// A failed client write is a `Backend` error so it is not reported as a
/// disconnect. [`SessionError::blocks_another_response`] stops a later attempt
/// from writing another response onto that stream. That includes a client
/// write failure and a backend failure after response bytes were already sent.
#[derive(Debug)]
pub enum SessionError {
    /// Client disconnected (`BrokenPipe`, `ConnectionReset`).
    ///
    /// Not a real error — normal operation. Should not be logged as a warning.
    ClientDisconnect(std::io::Error),

    /// Any other error (backend I/O, protocol, timeout, pool exhaustion, etc.)
    Backend(anyhow::Error),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClientDisconnect(e) => write!(f, "client disconnected: {e}"),
            Self::Backend(e) => write!(f, "{e}"),
        }
    }
}

impl SessionError {
    /// A client write failed after the proxy may already have sent response bytes.
    ///
    /// The attempt must stop so the next backend, a backend-error reply, or
    /// `430` is not written after it. Pool fate is separate: a preserved
    /// backend response stays reusable.
    pub(crate) fn is_failed_client_write(&self) -> bool {
        let Self::Backend(error) = self else {
            return false;
        };
        error.chain().any(|cause| {
            let Some(transfer) =
                cause.downcast_ref::<crate::session::response_transfer::ResponseTransferError>()
            else {
                return false;
            };
            match transfer {
                crate::session::response_transfer::ResponseTransferError::ClientWrite(_)
                | crate::session::response_transfer::ResponseTransferError::ClientWriteUnpreserved(
                    _,
                ) => true,
                crate::session::response_transfer::ResponseTransferError::ClientDisconnect(_)
                | crate::session::response_transfer::ResponseTransferError::DeliveredPrefix(_)
                | crate::session::response_transfer::ResponseTransferError::BackendEof { .. }
                | crate::session::response_transfer::ResponseTransferError::Io(_) => false,
            }
        })
    }

    /// The client may already have response bytes, so another response must not
    /// be written after this error.
    pub(crate) fn blocks_another_response(&self) -> bool {
        if self.is_failed_client_write() {
            return true;
        }
        let Self::Backend(error) = self else {
            return false;
        };
        error.chain().any(|cause| {
            let Some(transfer) =
                cause.downcast_ref::<crate::session::response_transfer::ResponseTransferError>()
            else {
                return false;
            };
            match transfer {
                crate::session::response_transfer::ResponseTransferError::DeliveredPrefix(_) => {
                    true
                }
                crate::session::response_transfer::ResponseTransferError::ClientDisconnect(_)
                | crate::session::response_transfer::ResponseTransferError::ClientWrite(_)
                | crate::session::response_transfer::ResponseTransferError::ClientWriteUnpreserved(
                    _,
                )
                | crate::session::response_transfer::ResponseTransferError::BackendEof { .. }
                | crate::session::response_transfer::ResponseTransferError::Io(_) => false,
            }
        })
    }

    /// Classify whether a direct attempt may retry once on the same backend.
    pub(crate) fn same_backend_retry(&self) -> crate::connection_error::SameBackendRetry {
        match self {
            Self::ClientDisconnect(_) => crate::connection_error::SameBackendRetry::Skip,
            Self::Backend(error) => same_backend_retry_for_anyhow(error),
        }
    }
}

/// Typed error emitted when a backend returns a session-fatal or unexpected
/// continuation status code during a probe or exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionFatalStatusError {
    pub(crate) status: crate::protocol::StatusCode,
}

impl fmt::Display for SessionFatalStatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "backend returned session-fatal or continuation status {}",
            self.status.as_u16()
        )
    }
}

impl std::error::Error for SessionFatalStatusError {}

/// Classify an `anyhow::Error` chain for direct same-backend retries while
/// preserving typed error causes across any `.context(...)` wrappers.
pub(crate) fn same_backend_retry_for_anyhow(
    error: &anyhow::Error,
) -> crate::connection_error::SameBackendRetry {
    use crate::connection_error::{ConnectionError, SameBackendRetry};
    use crate::session::multiline_framing::StatusLineTimeout;
    use crate::session::response_transfer::ResponseTransferError;

    for cause in error.chain() {
        if let Some(conn_err) = cause.downcast_ref::<ConnectionError>() {
            return conn_err.same_backend_retry();
        }
        if let Some(session_err) = cause.downcast_ref::<SessionError>() {
            return session_err.same_backend_retry();
        }
        if cause.downcast_ref::<StatusLineTimeout>().is_some() {
            return SameBackendRetry::Skip;
        }
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>()
            && (matches!(
                io_err.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::ConnectionRefused
            ) || io_err
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<StatusLineTimeout>())
                .is_some())
        {
            return SameBackendRetry::Skip;
        }
        if let Some(transfer_err) = cause.downcast_ref::<ResponseTransferError>() {
            return match transfer_err {
                ResponseTransferError::ClientDisconnect(_)
                | ResponseTransferError::ClientWrite(_)
                | ResponseTransferError::ClientWriteUnpreserved(_)
                | ResponseTransferError::DeliveredPrefix(_) => SameBackendRetry::Skip,
                ResponseTransferError::BackendEof { .. } => SameBackendRetry::RetryOnce,
                ResponseTransferError::Io(inner) => same_backend_retry_for_anyhow(inner),
            };
        }
    }

    SameBackendRetry::RetryOnce
}

impl std::error::Error for SessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ClientDisconnect(e) => Some(e),
            Self::Backend(e) => e.source(),
        }
    }
}

/// Convert `anyhow::Error` into `SessionError`, classifying client disconnects.
///
/// Tries to downcast to `io::Error` (most common) and then to `ConnectionError`.
/// Disconnect kinds (`BrokenPipe`, `ConnectionReset`) become `ClientDisconnect`.
/// Everything else becomes `Backend`.
impl From<anyhow::Error> for SessionError {
    fn from(e: anyhow::Error) -> Self {
        use crate::connection_error::{ConnectionError, is_disconnect_kind};

        let e = match e.downcast::<Self>() {
            Ok(session_error) => return session_error,
            Err(error) => error,
        };

        // Fast path: bare io::Error (most common for client disconnects in stateful path)
        match e.downcast::<std::io::Error>() {
            Ok(io_err) if is_disconnect_kind(io_err.kind()) => Self::ClientDisconnect(io_err),
            Ok(io_err) => Self::Backend(io_err.into()),
            Err(e) => {
                // Try ConnectionError::IoError
                match e.downcast::<ConnectionError>() {
                    Ok(ConnectionError::IoError(io_err)) if is_disconnect_kind(io_err.kind()) => {
                        Self::ClientDisconnect(io_err)
                    }
                    Ok(conn_err) => Self::Backend(conn_err.into()),
                    Err(e) => Self::Backend(e),
                }
            }
        }
    }
}

impl From<std::io::Error> for SessionError {
    fn from(error: std::io::Error) -> Self {
        Self::from(anyhow::Error::from(error))
    }
}

/// Convert response-transfer errors to `SessionError`, preserving the disconnect signal.
impl From<crate::session::response_transfer::ResponseTransferError> for SessionError {
    fn from(e: crate::session::response_transfer::ResponseTransferError) -> Self {
        match e {
            crate::session::response_transfer::ResponseTransferError::ClientDisconnect(io_err) => {
                Self::ClientDisconnect(io_err)
            }
            crate::session::response_transfer::ResponseTransferError::ClientWrite(io_err)
            | crate::session::response_transfer::ResponseTransferError::ClientWriteUnpreserved(
                io_err,
            ) if crate::connection_error::is_disconnect_kind(io_err.kind()) => {
                Self::ClientDisconnect(io_err)
            }
            crate::session::response_transfer::ResponseTransferError::ClientWrite(io_err) => {
                Self::Backend(anyhow::Error::new(
                    crate::session::response_transfer::ResponseTransferError::ClientWrite(io_err),
                ))
            }
            crate::session::response_transfer::ResponseTransferError::ClientWriteUnpreserved(
                io_err,
            ) => Self::Backend(anyhow::Error::new(
                crate::session::response_transfer::ResponseTransferError::ClientWriteUnpreserved(
                    io_err,
                ),
            )),
            other => Self::Backend(anyhow::Error::new(other)),
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn client_disconnect_from_broken_pipe_io_error() {
        let io_err = std::io::Error::from(ErrorKind::BrokenPipe);
        let e = SessionError::from(anyhow::Error::from(io_err));
        assert!(matches!(e, SessionError::ClientDisconnect(_)));
    }

    #[test]
    fn client_disconnect_from_connection_reset_io_error() {
        let io_err = std::io::Error::from(ErrorKind::ConnectionReset);
        let e = SessionError::from(anyhow::Error::from(io_err));
        assert!(matches!(e, SessionError::ClientDisconnect(_)));
    }

    #[test]
    fn client_disconnect_survives_anyhow_wrapping() {
        let original = SessionError::ClientDisconnect(std::io::Error::from(ErrorKind::BrokenPipe));
        let restored = SessionError::from(anyhow::Error::new(original));
        assert!(matches!(restored, SessionError::ClientDisconnect(_)));
    }

    #[test]
    fn backend_from_non_disconnect_io_error() {
        let io_err = std::io::Error::from(ErrorKind::TimedOut);
        let e = SessionError::from(anyhow::Error::from(io_err));
        assert!(matches!(e, SessionError::Backend(_)));
    }

    #[test]
    fn backend_from_non_io_error() {
        let e = SessionError::from(anyhow::anyhow!("generic error"));
        assert!(matches!(e, SessionError::Backend(_)));
    }

    #[test]
    fn client_disconnect_from_response_transfer_error() {
        let io_err = std::io::Error::from(ErrorKind::BrokenPipe);
        let response_transfer_err =
            crate::session::response_transfer::ResponseTransferError::ClientDisconnect(io_err);
        let e = SessionError::from(response_transfer_err);
        assert!(matches!(e, SessionError::ClientDisconnect(_)));
    }

    #[test]
    fn backend_from_response_transfer_backend_eof() {
        let response_transfer_err =
            crate::session::response_transfer::ResponseTransferError::BackendEof {
                backend_id: crate::types::BackendId::from_index(0),
                bytes_received: 100,
            };
        let e = SessionError::from(response_transfer_err);
        assert!(matches!(e, SessionError::Backend(_)));
    }

    #[test]
    fn client_disconnect_from_response_transfer_client_write() {
        let io_err = std::io::Error::from(ErrorKind::BrokenPipe);
        let response_transfer_err =
            crate::session::response_transfer::ResponseTransferError::ClientWrite(io_err);
        let e = SessionError::from(response_transfer_err);
        assert!(matches!(e, SessionError::ClientDisconnect(_)));
    }

    #[test]
    fn timed_out_client_write_stays_a_backend_error() {
        let io_err = std::io::Error::new(ErrorKind::TimedOut, "timed out");
        let response_transfer_err =
            crate::session::response_transfer::ResponseTransferError::ClientWrite(io_err);
        let e = SessionError::from(response_transfer_err);
        assert!(e.is_failed_client_write());
        let SessionError::Backend(error) = e else {
            panic!("timed-out client write was reported as a disconnect");
        };
        let rendered = error.to_string();
        assert!(rendered.contains("client write failed"), "{rendered}");
        assert!(!rendered.contains("client disconnected"), "{rendered}");
    }

    #[test]
    fn unpreserved_client_write_stops_the_attempt() {
        let io_err = std::io::Error::new(ErrorKind::TimedOut, "timed out");
        let response_transfer_err =
            crate::session::response_transfer::ResponseTransferError::ClientWriteUnpreserved(
                io_err,
            );
        let error = SessionError::from(response_transfer_err);
        assert!(error.is_failed_client_write());
        assert!(error.blocks_another_response());
    }

    #[test]
    fn delivered_prefix_stops_another_response_without_a_client_write() {
        let eof = crate::session::response_transfer::ResponseTransferError::BackendEof {
            backend_id: crate::types::BackendId::from_index(0),
            bytes_received: 12,
        };
        let delivered = eof.after_client_delivery();
        let error = SessionError::from(delivered);
        assert!(error.blocks_another_response());
        assert!(!error.is_failed_client_write());
        let rendered = error.to_string();
        assert!(
            rendered.contains("client already received response bytes"),
            "{rendered}"
        );
    }

    #[test]
    fn same_backend_retry_preserves_typed_causes_through_context_wrappers() {
        use crate::connection_error::{ConnectionError, SameBackendRetry};
        use crate::session::response_transfer::ResponseTransferError;

        let non_retryable = [
            anyhow::Error::new(ConnectionError::ConnectionLimitExceeded {
                backend: "b".to_string(),
                response: "482 too many".to_string(),
            })
            .context("checkout failed"),
            anyhow::Error::new(ConnectionError::AuthenticationFailed {
                backend: "b".to_string(),
                response: "502 bad auth".to_string(),
            })
            .context("checkout failed"),
            anyhow::Error::new(ConnectionError::PoolExhausted {
                backend: "b".to_string(),
                max_size: 4,
            })
            .context("checkout failed"),
            anyhow::Error::new(
                ResponseTransferError::BackendEof {
                    backend_id: crate::types::BackendId::from_index(0),
                    bytes_received: 64,
                }
                .after_client_delivery(),
            )
            .context("after client delivery"),
            anyhow::Error::new(ResponseTransferError::Io(
                anyhow::Error::new(ConnectionError::PoolExhausted {
                    backend: "b".to_string(),
                    max_size: 2,
                })
                .context("nested"),
            ))
            .context("outer"),
            anyhow::Error::new(SessionError::ClientDisconnect(std::io::Error::from(
                ErrorKind::BrokenPipe,
            )))
            .context("disconnect"),
            anyhow::Error::new(crate::session::multiline_framing::StatusLineTimeout {
                buffered_bytes: 12,
                timeout: std::time::Duration::from_secs(2),
            })
            .context("status wait failed"),
            anyhow::Error::from(std::io::Error::from(ErrorKind::TimedOut))
                .context("splice timed out"),
            anyhow::Error::from(std::io::Error::from(ErrorKind::ConnectionRefused))
                .context("dial refused"),
            anyhow::Error::from(std::io::Error::new(
                ErrorKind::TimedOut,
                crate::session::multiline_framing::StatusLineTimeout {
                    buffered_bytes: 0,
                    timeout: std::time::Duration::from_secs(5),
                },
            ))
            .context("failed to splice initial backend bytes"),
        ];
        for err in &non_retryable {
            assert_eq!(
                same_backend_retry_for_anyhow(err),
                SameBackendRetry::Skip,
                "expected Skip for wrapped error: {err:#}"
            );
        }

        // Wrapped DeliveredPrefix must also still block another response via SessionError.
        let wrapped_delivered = SessionError::Backend(
            anyhow::Error::new(
                ResponseTransferError::BackendEof {
                    backend_id: crate::types::BackendId::from_index(0),
                    bytes_received: 16,
                }
                .after_client_delivery(),
            )
            .context("stream interrupted"),
        );
        assert!(wrapped_delivered.blocks_another_response());
        assert_eq!(
            wrapped_delivered.same_backend_retry(),
            SameBackendRetry::Skip
        );

        let retryable = [
            anyhow::Error::new(ConnectionError::IoError(std::io::Error::from(
                ErrorKind::ConnectionReset,
            )))
            .context("stale socket"),
            anyhow::Error::new(ResponseTransferError::BackendEof {
                backend_id: crate::types::BackendId::from_index(0),
                bytes_received: 0,
            })
            .context("pre-delivery eof"),
        ];
        for err in &retryable {
            assert_eq!(
                same_backend_retry_for_anyhow(err),
                SameBackendRetry::RetryOnce,
                "expected RetryOnce for wrapped error: {err:#}"
            );
        }
    }
}
