//! Connection error types for the NNTP proxy

use std::error::Error as StdError;
use std::io::ErrorKind;
use thiserror::Error;

/// Error kinds that indicate the client disconnected
///
/// These errors should not be logged as backend failures - they're normal
/// when clients close connections.
pub const DISCONNECT_KINDS: &[ErrorKind] = &[ErrorKind::BrokenPipe, ErrorKind::ConnectionReset];

/// Error kinds that indicate the connection is broken and should not be reused
///
/// When these errors occur, the connection should be removed from the pool
/// rather than returned for reuse.
pub const CONNECTION_ERROR_KINDS: &[ErrorKind] = &[
    ErrorKind::BrokenPipe,
    ErrorKind::ConnectionReset,
    ErrorKind::ConnectionAborted,
    ErrorKind::UnexpectedEof,
];

/// Check if an I/O error kind indicates a client disconnect
#[inline]
#[must_use]
pub fn is_disconnect_kind(kind: ErrorKind) -> bool {
    DISCONNECT_KINDS.contains(&kind)
}

/// Check if an I/O error kind indicates a broken connection
#[inline]
#[must_use]
pub fn is_connection_error_kind(kind: ErrorKind) -> bool {
    CONNECTION_ERROR_KINDS.contains(&kind)
}

/// Stage where connection establishment or recycling hit its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupTimeoutStage {
    /// Creating a new backend connection (TCP/TLS/greeting/auth/compress).
    Create,
    /// Recycling an existing idle pooled connection.
    Recycle,
    /// Probing `COMPRESS DEFLATE` support.
    CompressionProbe,
}

impl std::fmt::Display for SetupTimeoutStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Create => f.write_str("connection setup"),
            Self::Recycle => f.write_str("connection recycle"),
            Self::CompressionProbe => f.write_str("COMPRESS DEFLATE negotiation"),
        }
    }
}

/// Setup step that received a service-unavailable or rejecting reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupRefusalStage {
    Greeting,
    ModeReader,
    AuthUser,
    AuthPass,
    Compression,
}

impl std::fmt::Display for SetupRefusalStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Greeting => f.write_str("greeting"),
            Self::ModeReader => f.write_str("MODE READER"),
            Self::AuthUser => f.write_str("AUTHINFO USER"),
            Self::AuthPass => f.write_str("AUTHINFO PASS"),
            Self::Compression => f.write_str("COMPRESS DEFLATE"),
        }
    }
}

/// Errors that can occur during connection management
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ConnectionError {
    #[error("Authentication failed for backend '{backend}': {response}")]
    AuthenticationFailed { backend: String, response: String },

    #[error("Connection limit exceeded for backend '{backend}': {response}")]
    ConnectionLimitExceeded { backend: String, response: String },

    #[error("Invalid greeting from backend '{backend}': {greeting}")]
    InvalidGreeting { backend: String, greeting: String },

    #[error("Backend '{backend}' service unavailable during {stage}: {response}")]
    ServiceUnavailable {
        backend: String,
        stage: SetupRefusalStage,
        response: String,
    },

    #[error("Backend '{backend}' rejected {stage}: {response}")]
    SetupRejected {
        backend: String,
        stage: SetupRefusalStage,
        response: String,
    },

    #[error("Backend '{backend}' {stage} timed out")]
    SetupTimeout {
        backend: String,
        stage: SetupTimeoutStage,
    },

    #[error("Connection pool exhausted for backend '{backend}' (max size: {max_size})")]
    PoolExhausted { backend: String, max_size: usize },

    #[error("Connection pool for backend '{backend}' is closed")]
    PoolClosed { backend: String },

    #[error("I/O error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("TLS handshake failed for backend '{backend}': {source}")]
    TlsHandshake {
        backend: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("No DNS addresses found for {address}")]
    DnsNoAddresses { address: String },

    #[error("Failed to initialize DNS resolver for backend '{backend}': {source}")]
    DnsResolverInit {
        backend: String,
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },

    #[error("Failed to build DNS resolver for backend '{backend}': {source}")]
    DnsResolverBuild {
        backend: String,
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },

    #[error("Failed to resolve {address} for backend '{backend}': {source}")]
    DnsLookup {
        backend: String,
        address: String,
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },

    #[error("Password required but not configured for backend '{backend}'")]
    PasswordRequired { backend: String },

    #[error("Unexpected auth response from backend '{backend}': {response}")]
    UnexpectedAuthResponse { backend: String, response: String },

    #[error("Compression required but not supported by backend '{backend}': {response}")]
    CompressionRequired { backend: String, response: String },
}

/// Whether a backend connection error warrants one immediate retry on the same
/// backend before failing over to another peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameBackendRetry {
    /// Transient transport or I/O error where a fresh socket on the same
    /// backend may recover immediately.
    RetryOnce,
    /// Capacity refusal (`482`), pool exhaustion/closure, or permanent setup
    /// and authentication failure where retrying the same backend immediately
    /// adds delay and contention without helping.
    Skip,
}

impl ConnectionError {
    /// Classify whether a direct attempt may retry once on the same backend.
    #[must_use]
    pub fn same_backend_retry(&self) -> SameBackendRetry {
        match self {
            Self::IoError(err)
                if matches!(
                    err.kind(),
                    ErrorKind::ConnectionRefused | ErrorKind::TimedOut
                ) =>
            {
                SameBackendRetry::Skip
            }
            Self::IoError(_) => SameBackendRetry::RetryOnce,
            Self::AuthenticationFailed { .. }
            | Self::ConnectionLimitExceeded { .. }
            | Self::InvalidGreeting { .. }
            | Self::ServiceUnavailable { .. }
            | Self::SetupRejected { .. }
            | Self::SetupTimeout { .. }
            | Self::PoolExhausted { .. }
            | Self::PoolClosed { .. }
            | Self::TlsHandshake { .. }
            | Self::DnsNoAddresses { .. }
            | Self::DnsResolverInit { .. }
            | Self::DnsResolverBuild { .. }
            | Self::DnsLookup { .. }
            | Self::PasswordRequired { .. }
            | Self::UnexpectedAuthResponse { .. }
            | Self::CompressionRequired { .. } => SameBackendRetry::Skip,
        }
    }

    pub fn dns_resolver_init(
        backend: impl Into<String>,
        source: impl StdError + Send + Sync + 'static,
    ) -> Self {
        Self::DnsResolverInit {
            backend: backend.into(),
            source: Box::new(source),
        }
    }

    pub fn dns_resolver_build(
        backend: impl Into<String>,
        source: impl StdError + Send + Sync + 'static,
    ) -> Self {
        Self::DnsResolverBuild {
            backend: backend.into(),
            source: Box::new(source),
        }
    }

    pub fn dns_lookup(
        backend: impl Into<String>,
        address: impl Into<String>,
        source: impl StdError + Send + Sync + 'static,
    ) -> Self {
        Self::DnsLookup {
            backend: backend.into(),
            address: address.into(),
            source: Box::new(source),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn test_authentication_failed_error() {
        let err = ConnectionError::AuthenticationFailed {
            backend: "news.example.com".to_string(),
            response: "502 Authentication failed".to_string(),
        };

        let msg = err.to_string();
        assert!(msg.contains("news.example.com"));
        assert!(msg.contains("502"));
    }

    #[test]
    fn test_pool_exhausted_error() {
        let err = ConnectionError::PoolExhausted {
            backend: "backend1".to_string(),
            max_size: 20,
        };

        let msg = err.to_string();
        assert!(msg.contains("backend1"));
        assert!(msg.contains("20"));
    }

    #[test]
    fn test_from_io_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::TimedOut, "timeout");
        let conn_err: ConnectionError = io_err.into();

        assert!(matches!(conn_err, ConnectionError::IoError(_)));
    }

    #[test]
    fn test_invalid_greeting_error() {
        let err = ConnectionError::InvalidGreeting {
            backend: "news.server.com".to_string(),
            greeting: "500 Server error".to_string(),
        };

        let msg = err.to_string();
        assert!(msg.contains("Invalid greeting"));
        assert!(msg.contains("news.server.com"));
    }

    #[test]
    fn io_error_disconnect_kinds_are_classified_correctly() {
        let broken_pipe = ConnectionError::IoError(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "broken pipe",
        ));
        assert!(
            matches!(&broken_pipe, ConnectionError::IoError(e) if is_disconnect_kind(e.kind()))
        );

        let reset = ConnectionError::IoError(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        ));
        assert!(matches!(&reset, ConnectionError::IoError(e) if is_disconnect_kind(e.kind())));

        let other = ConnectionError::IoError(std::io::Error::other("other"));
        assert!(!matches!(&other, ConnectionError::IoError(e) if is_disconnect_kind(e.kind())));
    }

    #[test]
    fn test_tls_handshake_error() {
        let err = ConnectionError::TlsHandshake {
            backend: "secure.server.com".to_string(),
            source: Box::new(std::io::Error::other("TLS handshake failed")),
        };

        let msg = err.to_string();
        assert!(msg.contains("TLS handshake failed"));
        assert!(msg.contains("secure.server.com"));
        assert!(err.source().is_some());
    }

    #[test]
    fn test_connection_limit_exceeded_error() {
        let err = ConnectionError::ConnectionLimitExceeded {
            backend: "news.example.com".to_string(),
            response: "482 Connection limit exceeded".to_string(),
        };

        let msg = err.to_string();
        assert!(msg.contains("Connection limit exceeded"));
        assert!(msg.contains("news.example.com"));
        assert!(msg.contains("482"));
    }

    #[test]
    fn test_dns_resolver_init_error() {
        let err =
            ConnectionError::dns_resolver_init("dns-backend", std::io::Error::other("bad config"));

        let msg = err.to_string();
        assert!(msg.contains("Failed to initialize DNS resolver"));
        assert!(msg.contains("dns-backend"));
        assert!(err.source().is_some());
    }

    #[test]
    fn test_dns_resolver_build_error() {
        let err =
            ConnectionError::dns_resolver_build("dns-backend", std::io::Error::other("build"));

        let msg = err.to_string();
        assert!(msg.contains("Failed to build DNS resolver"));
        assert!(msg.contains("dns-backend"));
        assert!(err.source().is_some());
    }

    #[test]
    fn test_dns_lookup_error() {
        let err = ConnectionError::dns_lookup(
            "dns-backend",
            "example.com:119",
            std::io::Error::other("lookup"),
        );

        let msg = err.to_string();
        assert!(msg.contains("Failed to resolve example.com:119"));
        assert!(msg.contains("dns-backend"));
        assert!(err.source().is_some());
    }

    #[test]
    fn same_backend_retry_policy_skips_refusals_and_pool_exhaustion() {
        let non_retryable = [
            ConnectionError::ConnectionLimitExceeded {
                backend: "b".to_string(),
                response: "482 limit".to_string(),
            },
            ConnectionError::AuthenticationFailed {
                backend: "b".to_string(),
                response: "502 denied".to_string(),
            },
            ConnectionError::PasswordRequired {
                backend: "b".to_string(),
            },
            ConnectionError::UnexpectedAuthResponse {
                backend: "b".to_string(),
                response: "500 bad".to_string(),
            },
            ConnectionError::PoolExhausted {
                backend: "b".to_string(),
                max_size: 2,
            },
            ConnectionError::PoolClosed {
                backend: "b".to_string(),
            },
            ConnectionError::InvalidGreeting {
                backend: "b".to_string(),
                greeting: "502 unavailable".to_string(),
            },
            ConnectionError::ServiceUnavailable {
                backend: "b".to_string(),
                stage: SetupRefusalStage::Greeting,
                response: "status 502".to_string(),
            },
            ConnectionError::SetupRejected {
                backend: "b".to_string(),
                stage: SetupRefusalStage::ModeReader,
                response: "status 480".to_string(),
            },
            ConnectionError::SetupTimeout {
                backend: "b".to_string(),
                stage: SetupTimeoutStage::Create,
            },
            ConnectionError::SetupTimeout {
                backend: "b".to_string(),
                stage: SetupTimeoutStage::Recycle,
            },
            ConnectionError::SetupTimeout {
                backend: "b".to_string(),
                stage: SetupTimeoutStage::CompressionProbe,
            },
            ConnectionError::CompressionRequired {
                backend: "b".to_string(),
                response: "500 unsupported".to_string(),
            },
            ConnectionError::TlsHandshake {
                backend: "b".to_string(),
                source: Box::new(std::io::Error::other("bad cert")),
            },
            ConnectionError::DnsNoAddresses {
                address: "news.invalid:119".to_string(),
            },
            ConnectionError::IoError(std::io::Error::from(ErrorKind::ConnectionRefused)),
            ConnectionError::IoError(std::io::Error::from(ErrorKind::TimedOut)),
        ];
        for err in &non_retryable {
            assert_eq!(
                err.same_backend_retry(),
                SameBackendRetry::Skip,
                "expected Skip for {err:?}"
            );
        }

        let retryable = [
            ConnectionError::IoError(std::io::Error::from(ErrorKind::ConnectionReset)),
            ConnectionError::IoError(std::io::Error::from(ErrorKind::UnexpectedEof)),
            ConnectionError::IoError(std::io::Error::from(ErrorKind::BrokenPipe)),
        ];
        for err in &retryable {
            assert_eq!(
                err.same_backend_retry(),
                SameBackendRetry::RetryOnce,
                "expected RetryOnce for {err:?}"
            );
        }
    }

    proptest::proptest! {
        #[test]
        fn disconnect_and_connection_error_classification_invariants(idx in 0usize..24) {
            let candidates = [
                ErrorKind::BrokenPipe,
                ErrorKind::ConnectionReset,
                ErrorKind::ConnectionAborted,
                ErrorKind::UnexpectedEof,
                ErrorKind::ConnectionRefused,
                ErrorKind::TimedOut,
                ErrorKind::Interrupted,
                ErrorKind::WouldBlock,
                ErrorKind::OutOfMemory,
                ErrorKind::NotFound,
                ErrorKind::PermissionDenied,
                ErrorKind::AddrInUse,
                ErrorKind::Other,
            ];
            let kind = candidates[idx % candidates.len()];
            if is_disconnect_kind(kind) {
                proptest::prop_assert!(
                    is_connection_error_kind(kind),
                    "every disconnect ErrorKind ({kind:?}) must classify as broken connection"
                );
            }
            if matches!(
                kind,
                ErrorKind::WouldBlock
                    | ErrorKind::Interrupted
                    | ErrorKind::TimedOut
                    | ErrorKind::OutOfMemory
                    | ErrorKind::ConnectionRefused
            ) {
                proptest::prop_assert!(!is_disconnect_kind(kind));
                proptest::prop_assert!(!is_connection_error_kind(kind));
            }
        }
    }
}
