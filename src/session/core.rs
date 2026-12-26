//! Client session struct definition and builder pattern
//!
//! This module provides the core data structure for representing an active NNTP client session,
//! along with a builder pattern for flexible session construction.

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, OnceLock};

use crate::auth::AuthHandler;
use crate::command::AuthenticationAccess;
use crate::config::RoutingMode;
use crate::metrics::{MetricsCollector, UserMetrics};
use crate::pool::BufferPool;
use crate::router::BackendSelector;
use crate::types::{ClientAddress, ClientId};

use super::{AuthState, ModeState, SessionMode};

/// Represents an active client session
pub struct ClientSession {
    pub(super) client_addr: ClientAddress,
    pub(super) buffer_pool: BufferPool,
    /// Unique identifier for this client
    pub(super) client_id: ClientId,
    /// Optional router for per-command routing mode
    pub(super) router: Option<Arc<BackendSelector>>,
    /// Session mode state (encapsulates mode and routing mode)
    pub(super) mode_state: ModeState,
    /// Authentication handler
    pub(super) auth_handler: Arc<AuthHandler>,
    /// Authentication state (encapsulates auth status and username)
    pub(super) auth_state: AuthState,
    /// Metrics collector for session statistics (always enabled)
    pub(super) metrics: crate::metrics::MetricsCollector,

    /// Cached handle for unauthenticated user metrics, opened with this session.
    user_metrics_anon: Arc<UserMetrics>,

    /// Cached handle for authenticated user metrics, populated on authentication.
    user_metrics_auth: OnceLock<Arc<UserMetrics>>,

    /// Connection statistics aggregator for logging connection creation
    pub(super) connection_stats: Option<crate::metrics::ConnectionStatsAggregator>,

    /// Response cache, always present for availability tracking.
    pub(super) cache: Arc<crate::cache::UnifiedCache>,

    /// Whether to use adaptive availability prechecking for STAT/HEAD
    pub(super) adaptive_precheck: bool,

    /// Pre-delivery lookup timeout budget for one message-ID article lookup.
    pub(super) article_lookup_timeout: std::time::Duration,

    /// Maximum client write stall duration on a shared backend pipeline.
    pub(super) pipeline_write_idle_timeout: std::time::Duration,

    /// Active client count for this proxy instance / shard (used to activate
    /// cross-client backend pipelining when concurrent clients exceed tier capacity).
    pub(super) active_clients: Option<Arc<AtomicUsize>>,
}

/// Builder for constructing `ClientSession` instances
///
/// Provides a fluent API for creating client sessions with different routing modes.
///
/// # Examples
///
/// ```
/// use std::net::SocketAddr;
/// use std::sync::Arc;
/// use nntp_proxy::session::ClientSession;
/// use nntp_proxy::pool::BufferPool;
/// use nntp_proxy::router::BackendSelector;
/// use nntp_proxy::config::RoutingMode;
/// use nntp_proxy::types::BufferSize;
/// use nntp_proxy::auth::AuthHandler;
/// use nntp_proxy::metrics::MetricsCollector;
///
/// let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
/// let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 10);
/// let auth_handler = Arc::new(AuthHandler::new(None, None).unwrap());
/// let metrics = MetricsCollector::new(1);
///
/// // Stateful 1:1 routing mode
/// let session = ClientSession::builder(addr.into(), buffer_pool.clone(), auth_handler.clone(), metrics.clone())
///     .build();
///
/// // Per-command routing mode
/// let router = Arc::new(BackendSelector::new());
/// let session = ClientSession::builder(addr.into(), buffer_pool.clone(), auth_handler, metrics)
///     .with_router(router)
///     .with_routing_mode(RoutingMode::PerCommand)
///     .build();
/// ```
pub struct ClientSessionBuilder {
    client_addr: ClientAddress,
    buffer_pool: BufferPool,
    router: Option<Arc<BackendSelector>>,
    routing_mode: RoutingMode,
    auth_handler: Arc<AuthHandler>,
    metrics: MetricsCollector,
    connection_stats: Option<crate::metrics::ConnectionStatsAggregator>,
    cache: BuilderCache,
    adaptive_precheck: bool,
    article_lookup_timeout: std::time::Duration,
    pipeline_write_idle_timeout: std::time::Duration,
    active_clients: Option<Arc<AtomicUsize>>,
}

enum BuilderCache {
    DefaultAvailability,
    Shared(Arc<crate::cache::UnifiedCache>),
}

impl BuilderCache {
    fn into_cache(self) -> Arc<crate::cache::UnifiedCache> {
        match self {
            Self::DefaultAvailability => ClientSession::default_cache(),
            Self::Shared(cache) => cache,
        }
    }
}

impl ClientSessionBuilder {
    /// Configure the session to use per-command routing with a backend router
    ///
    /// When a router is provided, the session will route each command independently
    /// to potentially different backend servers.
    #[must_use]
    pub fn with_router(mut self, router: Arc<BackendSelector>) -> Self {
        self.router = Some(router);
        self
    }

    /// Set the routing mode for this session
    ///
    /// # Arguments
    /// * `mode` - The routing mode (Stateful, `PerCommand`, or Hybrid)
    ///
    /// Note: If you use `with_router()`, you typically want `PerCommand` or Hybrid mode.
    #[must_use]
    pub const fn with_routing_mode(mut self, mode: RoutingMode) -> Self {
        self.routing_mode = mode;
        self
    }

    /// Set the authentication handler
    #[must_use]
    pub fn with_auth_handler(mut self, auth_handler: Arc<AuthHandler>) -> Self {
        self.auth_handler = auth_handler;
        self
    }

    /// Add connection stats aggregation to this session
    #[must_use]
    pub fn with_connection_stats(
        mut self,
        connection_stats: crate::metrics::ConnectionStatsAggregator,
    ) -> Self {
        self.connection_stats = Some(connection_stats);
        self
    }

    /// Add the response cache used for payload retention and availability tracking.
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<crate::cache::UnifiedCache>) -> Self {
        self.cache = BuilderCache::Shared(cache);
        self
    }

    /// Configure adaptive availability prechecking
    #[must_use]
    pub const fn with_adaptive_precheck(mut self, enable: bool) -> Self {
        self.adaptive_precheck = enable;
        self
    }

    /// Configure the pre-delivery lookup timeout budget for message-ID article lookups.
    ///
    /// Zero durations are ignored so the session preserves the non-zero default budget.
    #[must_use]
    pub const fn with_article_lookup_timeout(mut self, timeout: std::time::Duration) -> Self {
        if !timeout.is_zero() {
            self.article_lookup_timeout = timeout;
        }
        self
    }

    /// Configure the maximum client write stall duration on a shared backend pipeline.
    ///
    /// Zero durations are ignored so the session preserves the non-zero default limit.
    #[must_use]
    pub const fn with_pipeline_write_idle_timeout(mut self, timeout: std::time::Duration) -> Self {
        if !timeout.is_zero() {
            self.pipeline_write_idle_timeout = timeout;
        }
        self
    }

    /// Attach the proxy's local active-client counter for backend pipeline activation.
    #[must_use]
    pub fn with_active_clients(mut self, active_clients: Arc<AtomicUsize>) -> Self {
        self.active_clients = Some(active_clients);
        self
    }

    /// Build the client session
    ///
    /// Creates a new `ClientSession` with a unique client ID and the configured
    /// routing mode.
    #[must_use]
    pub fn build(self) -> ClientSession {
        let routing_mode = match (&self.router, self.routing_mode) {
            // Per-command or Hybrid: preserve the configured runtime routing mode.
            (Some(_), RoutingMode::PerCommand | RoutingMode::Hybrid) => self.routing_mode,
            // Stateful mode with a router, or no router: always Stateful.
            (Some(_), RoutingMode::Stateful) | (None, _) => RoutingMode::Stateful,
        };

        let metrics = self.metrics;
        let user_metrics_anon = metrics.open_user_connection_handle(None);
        let cache = self.cache.into_cache();
        ClientSession {
            client_addr: self.client_addr,
            buffer_pool: self.buffer_pool,
            client_id: ClientId::new(),
            router: self.router,
            mode_state: ModeState::new(routing_mode),
            auth_handler: self.auth_handler,
            auth_state: AuthState::new(),
            user_metrics_anon,
            user_metrics_auth: OnceLock::new(),
            metrics,
            connection_stats: self.connection_stats,
            cache,
            adaptive_precheck: self.adaptive_precheck,
            article_lookup_timeout: self.article_lookup_timeout,
            pipeline_write_idle_timeout: self.pipeline_write_idle_timeout,
            active_clients: self.active_clients,
        }
    }
}

impl ClientSession {
    /// Create the default availability-only cache.
    fn default_cache() -> Arc<crate::cache::UnifiedCache> {
        Arc::new(crate::cache::UnifiedCache::availability(
            std::time::Duration::MAX,
        ))
    }

    /// Create a new client session for 1:1 backend mapping
    #[must_use]
    pub fn new(
        client_addr: ClientAddress,
        buffer_pool: BufferPool,
        auth_handler: Arc<AuthHandler>,
        metrics: MetricsCollector,
    ) -> Self {
        let user_metrics_anon = metrics.open_user_connection_handle(None);
        Self {
            client_addr,
            buffer_pool,
            client_id: ClientId::new(),
            router: None,
            mode_state: ModeState::new(RoutingMode::Stateful),
            auth_handler,
            auth_state: AuthState::new(),
            user_metrics_anon,
            user_metrics_auth: OnceLock::new(),
            metrics,
            connection_stats: None,
            cache: Self::default_cache(),
            adaptive_precheck: false,
            article_lookup_timeout: crate::constants::timeout::ARTICLE_LOOKUP,
            pipeline_write_idle_timeout: crate::constants::timeout::PIPELINE_WRITE_IDLE,
            active_clients: None,
        }
    }

    /// Create a new client session with per-command routing
    ///
    /// Each command will be routed to a potentially different backend server
    /// using round-robin load balancing.
    #[must_use]
    pub fn new_with_router(
        client_addr: ClientAddress,
        buffer_pool: BufferPool,
        router: Arc<BackendSelector>,
        routing_mode: RoutingMode,
        auth_handler: Arc<AuthHandler>,
        metrics: MetricsCollector,
    ) -> Self {
        let user_metrics_anon = metrics.open_user_connection_handle(None);
        Self {
            client_addr,
            buffer_pool,
            client_id: ClientId::new(),
            router: Some(router),
            mode_state: ModeState::new(routing_mode),
            auth_handler,
            auth_state: AuthState::new(),
            user_metrics_anon,
            user_metrics_auth: OnceLock::new(),
            metrics,
            connection_stats: None,
            cache: Self::default_cache(),
            adaptive_precheck: false,
            article_lookup_timeout: crate::constants::timeout::ARTICLE_LOOKUP,
            pipeline_write_idle_timeout: crate::constants::timeout::PIPELINE_WRITE_IDLE,
            active_clients: None,
        }
    }

    /// Create a builder for constructing a client session
    ///
    /// # Examples
    ///
    /// ```
    /// use std::net::SocketAddr;
    /// use std::sync::Arc;
    /// use nntp_proxy::session::ClientSession;
    /// use nntp_proxy::pool::BufferPool;
    /// use nntp_proxy::types::BufferSize;
    /// use nntp_proxy::auth::AuthHandler;
    /// use nntp_proxy::metrics::MetricsCollector;
    ///
    /// let addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    /// let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 10);
    /// let auth_handler = Arc::new(AuthHandler::new(None, None).unwrap());
    /// let metrics = MetricsCollector::new(1);
    ///
    /// let session = ClientSession::builder(addr.into(), buffer_pool, auth_handler, metrics)
    ///     .build();
    /// ```
    #[must_use]
    pub fn builder(
        client_addr: ClientAddress,
        buffer_pool: BufferPool,
        auth_handler: Arc<AuthHandler>,
        metrics: MetricsCollector,
    ) -> ClientSessionBuilder {
        ClientSessionBuilder {
            client_addr,
            buffer_pool,
            router: None,
            routing_mode: RoutingMode::Stateful,
            auth_handler,
            metrics,
            connection_stats: None,
            cache: BuilderCache::DefaultAvailability,
            adaptive_precheck: false,
            article_lookup_timeout: crate::constants::timeout::ARTICLE_LOOKUP,
            pipeline_write_idle_timeout: crate::constants::timeout::PIPELINE_WRITE_IDLE,
            active_clients: None,
        }
    }

    // Getters and helper methods

    /// Configured pre-delivery article lookup timeout for this session.
    #[must_use]
    #[inline]
    pub const fn article_lookup_timeout(&self) -> std::time::Duration {
        self.article_lookup_timeout
    }

    /// Configured shared-pipeline client write stall timeout for this session.
    #[must_use]
    #[inline]
    pub const fn pipeline_write_idle_timeout(&self) -> std::time::Duration {
        self.pipeline_write_idle_timeout
    }

    /// Get the unique client ID
    #[must_use]
    #[inline]
    pub const fn client_id(&self) -> ClientId {
        self.client_id
    }

    /// Check if this session is using per-command routing
    ///
    /// Returns true if this session has a router available (regardless of current mode).
    /// This is slightly different from checking routing mode - a session can have a router
    /// but be in Stateful mode (e.g., after hybrid mode switches).
    #[must_use]
    #[inline]
    pub const fn is_per_command_routing(&self) -> bool {
        self.router.is_some()
    }

    /// Get the current session mode
    #[must_use]
    #[inline]
    pub fn mode(&self) -> SessionMode {
        self.mode_state.mode()
    }

    /// Get the authenticated username (if any) - zero-cost reference
    ///
    /// Returns the authenticated username as an `Arc<str>` for cheap cloning.
    /// Returns None if the client has not authenticated yet.
    #[inline]
    #[must_use]
    pub fn username(&self) -> Option<&str> {
        self.auth_state.username()
    }

    /// Set the authenticated username (write-once)
    ///
    /// This marks the session as authenticated and stores the username.
    /// Called after successful authentication with the backend.
    ///
    /// Returns whether this was the first successful authentication transition
    /// in this session.
    pub(crate) fn set_username(&self, name: String) -> crate::session::AuthenticationTransition {
        let transition = self.auth_state.mark_authenticated(name.clone());
        if transition.is_new() {
            let handle = self.metrics.open_user_connection_handle(Some(&name));
            let _ = self.user_metrics_auth.set(handle);
            self.user_metrics_anon.record_connection_closed();
        }
        transition
    }

    /// Resolve the session's active `UserMetrics` entry without hashing or
    /// locking `DashMap` on steady-state commands and byte flushes.
    #[inline]
    pub(super) fn user_metrics(&self) -> &UserMetrics {
        self.user_metrics_auth
            .get()
            .map_or(&self.user_metrics_anon, Arc::as_ref)
    }

    #[inline]
    pub(super) fn record_user_command(&self) {
        self.user_metrics().record_command();
    }

    #[inline]
    pub(super) fn record_user_commands(&self, count: u64) {
        if count == 0 {
            return;
        }
        self.user_metrics().record_commands(count);
    }

    #[inline]
    pub(super) fn record_user_bytes_transferred(&self, sent: u64, received: u64) {
        if sent == 0 && received == 0 {
            return;
        }
        self.user_metrics().record_bytes_transferred(sent, received);
    }

    #[inline]
    pub(super) fn record_user_error(&self) {
        self.user_metrics().record_error();
    }

    /// Get the connection stats aggregator (if enabled)
    #[must_use]
    #[inline]
    pub(crate) const fn connection_stats(
        &self,
    ) -> Option<&crate::metrics::ConnectionStatsAggregator> {
        self.connection_stats.as_ref()
    }

    /// Refresh loop access from the session's published authenticated identity.
    #[inline]
    pub(crate) fn authentication_access(
        &self,
        auth_access: AuthenticationAccess,
    ) -> AuthenticationAccess {
        if self.auth_state.is_authenticated() {
            auth_access.after_success()
        } else {
            auth_access
        }
    }
}

impl Drop for ClientSession {
    fn drop(&mut self) {
        if let Some(stats) = self.connection_stats() {
            stats.record_session_disconnection(
                self.client_id(),
                self.username(),
                self.mode_state.routing_mode().short_name(),
            );
        }
        if let Some(handle) = self.user_metrics_auth.get() {
            handle.record_connection_closed();
        } else {
            self.user_metrics_anon.record_connection_closed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthHandler;
    use crate::metrics::MetricsCollector;
    use crate::types::BufferSize;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;

    /// Helper to create a default `AuthHandler` for tests (no auth)
    fn test_auth_handler() -> Arc<AuthHandler> {
        Arc::new(AuthHandler::new(None, None).unwrap())
    }

    /// Helper to create a `MetricsCollector` for tests
    fn test_metrics() -> MetricsCollector {
        MetricsCollector::new(1)
    }

    #[test]
    fn test_client_session_creation() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert_eq!(session.client_addr.port(), 8080);
        assert_eq!(session.client_addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn test_client_session_with_different_ports() {
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);

        let addr1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let session1 = ClientSession::new(
            addr1.into(),
            buffer_pool.clone(),
            test_auth_handler(),
            test_metrics(),
        );

        let addr2 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9090);
        let session2 = ClientSession::new(
            addr2.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert_ne!(session1.client_addr.port(), session2.client_addr.port());
        assert_eq!(session1.client_addr.port(), 8080);
        assert_eq!(session2.client_addr.port(), 9090);
    }

    #[test]
    fn test_client_session_with_ipv6() {
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let addr = SocketAddr::new(IpAddr::V6("::1".parse().unwrap()), 8119);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert_eq!(session.client_addr.port(), 8119);
        assert!(session.client_addr.is_ipv6());
    }

    #[test]
    fn test_buffer_pool_cloning() {
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 10);
        let buffer_pool_clone = buffer_pool.clone();

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)), 1234);
        let _session1 = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );
        let _session2 = ClientSession::new(
            addr.into(),
            buffer_pool_clone,
            test_auth_handler(),
            test_metrics(),
        );
    }

    #[test]
    fn test_session_addr_formatting() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 5555);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        let addr_str = format!("{}", session.client_addr);
        assert!(addr_str.contains("10.0.0.1"));
        assert!(addr_str.contains("5555"));
    }

    #[test]
    fn test_multiple_sessions_same_buffer_pool() {
        let buffer_pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 8);
        let sessions: Vec<_> = (0..5)
            .map(|i| {
                let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8000 + i);
                ClientSession::new(
                    addr.into(),
                    buffer_pool.clone(),
                    test_auth_handler(),
                    test_metrics(),
                )
            })
            .collect();

        assert_eq!(sessions.len(), 5);
        for (i, session) in sessions.iter().enumerate() {
            assert_eq!(session.client_addr.port(), 8000 + i as u16);
        }
    }

    #[test]
    fn test_loopback_address() {
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8119);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert!(session.client_addr.ip().is_loopback());
    }

    #[test]
    fn test_unspecified_address() {
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert!(session.client_addr.ip().is_unspecified());
        assert_eq!(session.client_addr.port(), 0);
    }

    #[test]
    fn test_session_without_router() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert!(!session.is_per_command_routing());
        assert_eq!(session.client_addr.port(), 8080);
    }

    #[test]
    fn test_session_with_router() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let router = Arc::new(BackendSelector::new());
        let session = ClientSession::new_with_router(
            addr.into(),
            buffer_pool,
            router,
            RoutingMode::PerCommand,
            test_auth_handler(),
            test_metrics(),
        );

        assert!(session.is_per_command_routing());
        assert_eq!(session.client_addr.port(), 8080);
    }

    #[test]
    fn test_client_id_uniqueness() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);

        let session1 = ClientSession::new(
            addr.into(),
            buffer_pool.clone(),
            test_auth_handler(),
            test_metrics(),
        );
        let session2 = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert_ne!(session1.client_id(), session2.client_id());
    }

    #[test]
    fn test_session_mode_enum() {
        assert_eq!(SessionMode::PerCommand, SessionMode::PerCommand);
        assert_eq!(SessionMode::Stateful, SessionMode::Stateful);
        assert_ne!(SessionMode::PerCommand, SessionMode::Stateful);

        let per_command = format!("{:?}", SessionMode::PerCommand);
        let stateful = format!("{:?}", SessionMode::Stateful);
        assert!(per_command.contains("PerCommand"));
        assert!(stateful.contains("Stateful"));
    }

    #[test]
    fn test_hybrid_session_creation() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let router = Arc::new(BackendSelector::new());

        let session = ClientSession::new_with_router(
            addr.into(),
            buffer_pool,
            router,
            RoutingMode::Hybrid,
            test_auth_handler(),
            test_metrics(),
        );

        assert!(session.is_per_command_routing());
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::Hybrid);
        assert_eq!(session.mode(), SessionMode::PerCommand);
    }

    #[test]
    fn test_routing_mode_configurations() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let router = Arc::new(BackendSelector::new());

        // Stateful mode
        let session = ClientSession::new_with_router(
            addr.into(),
            buffer_pool.clone(),
            router.clone(),
            RoutingMode::Stateful,
            test_auth_handler(),
            test_metrics(),
        );
        assert!(session.is_per_command_routing());
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::Stateful);

        // PerCommand mode
        let session = ClientSession::new_with_router(
            addr.into(),
            buffer_pool.clone(),
            router.clone(),
            RoutingMode::PerCommand,
            test_auth_handler(),
            test_metrics(),
        );
        assert!(session.is_per_command_routing());
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::PerCommand);
        assert_eq!(session.mode(), SessionMode::PerCommand);

        // Hybrid mode
        let session = ClientSession::new_with_router(
            addr.into(),
            buffer_pool,
            router,
            RoutingMode::Hybrid,
            test_auth_handler(),
            test_metrics(),
        );
        assert!(session.is_per_command_routing());
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::Hybrid);
        assert_eq!(session.mode(), SessionMode::PerCommand);
    }

    #[test]
    fn test_hybrid_mode_initial_state() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let router = Arc::new(BackendSelector::new());

        let session = ClientSession::new_with_router(
            addr.into(),
            buffer_pool,
            router,
            RoutingMode::Hybrid,
            test_auth_handler(),
            test_metrics(),
        );

        assert_eq!(session.mode(), SessionMode::PerCommand);
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::Hybrid);
        assert!(session.is_per_command_routing());
    }

    #[test]
    fn test_is_per_command_routing_logic() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let router = Arc::new(BackendSelector::new());

        // Stateful mode has router capability
        let session = ClientSession::new_with_router(
            addr.into(),
            buffer_pool.clone(),
            router.clone(),
            RoutingMode::Stateful,
            test_auth_handler(),
            test_metrics(),
        );
        assert!(session.is_per_command_routing());

        // PerCommand mode
        let session = ClientSession::new_with_router(
            addr.into(),
            buffer_pool.clone(),
            router.clone(),
            RoutingMode::PerCommand,
            test_auth_handler(),
            test_metrics(),
        );
        assert!(session.is_per_command_routing());

        // Hybrid mode (initially)
        let session = ClientSession::new_with_router(
            addr.into(),
            buffer_pool.clone(),
            router,
            RoutingMode::Hybrid,
            test_auth_handler(),
            test_metrics(),
        );
        assert!(session.is_per_command_routing());

        // Session without router
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );
        assert!(!session.is_per_command_routing());
    }

    // ==================== ClientSessionBuilder Tests ====================

    #[test]
    fn test_builder_basic_construction() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let auth_handler = test_auth_handler();

        let session =
            ClientSession::builder(addr.into(), buffer_pool, auth_handler, test_metrics()).build();

        assert_eq!(*session.client_addr, addr);
        assert!(!session.is_per_command_routing());
        assert_eq!(session.mode(), SessionMode::Stateful);
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::Stateful);
    }

    #[test]
    fn test_builder_with_router() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let router = Arc::new(BackendSelector::new());

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        )
        .with_router(router)
        .with_routing_mode(RoutingMode::PerCommand)
        .build();

        assert!(session.is_per_command_routing());
        assert_eq!(session.mode(), SessionMode::PerCommand);
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::PerCommand);
    }

    #[test]
    fn test_builder_with_hybrid_mode() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let router = Arc::new(BackendSelector::new());

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        )
        .with_router(router)
        .with_routing_mode(RoutingMode::Hybrid)
        .build();

        assert!(session.is_per_command_routing());
        assert_eq!(session.mode(), SessionMode::PerCommand);
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::Hybrid);
    }

    #[test]
    fn test_builder_with_stateful_mode() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let router = Arc::new(BackendSelector::new());

        // Builder with router but Stateful mode requested
        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        )
        .with_router(router)
        .with_routing_mode(RoutingMode::Stateful)
        .build();

        assert!(session.is_per_command_routing());
        assert_eq!(session.mode(), SessionMode::Stateful);
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::Stateful);
    }

    #[test]
    fn test_builder_without_router_ignores_mode() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);

        // Request PerCommand mode but no router - should default to Stateful
        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        )
        .with_routing_mode(RoutingMode::PerCommand)
        .build();

        assert!(!session.is_per_command_routing());
        assert_eq!(session.mode(), SessionMode::Stateful);
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::Stateful);
    }

    #[test]
    fn test_builder_with_auth_handler() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let auth_handler =
            Arc::new(AuthHandler::new(Some("user".to_string()), Some("pass".to_string())).unwrap());

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        )
        .with_auth_handler(auth_handler)
        .build();

        // Verify auth_handler is set (can't test internals, but creation succeeds)
        assert_eq!(*session.client_addr, addr);
    }

    #[test]
    fn test_builder_with_metrics() {
        use crate::metrics::MetricsCollector;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let metrics = MetricsCollector::new(1); // 1 backend

        let session =
            ClientSession::builder(addr.into(), buffer_pool, test_auth_handler(), metrics).build();

        // Metrics is always present now, not optional
        let _ = session.metrics; // Just verify it exists
    }

    #[test]
    fn test_builder_with_connection_stats() {
        use crate::metrics::ConnectionStatsAggregator;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let stats = ConnectionStatsAggregator::default();

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        )
        .with_connection_stats(stats)
        .build();

        assert!(session.connection_stats().is_some());
    }

    #[test]
    fn test_builder_with_cache() {
        use crate::cache::UnifiedCache;
        use std::time::Duration;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let cache = Arc::new(UnifiedCache::memory(100, Duration::from_secs(3600)));

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        )
        .with_cache(cache)
        .build();

        // Cache is always present now (Arc not Option)
        assert_eq!(session.cache.capacity(), 100);
    }

    #[test]
    fn test_builder_method_chaining() {
        use crate::metrics::MetricsCollector;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let router = Arc::new(BackendSelector::new());
        let metrics = MetricsCollector::new(1); // 1 backend

        // Chain all builder methods
        let session =
            ClientSession::builder(addr.into(), buffer_pool, test_auth_handler(), metrics)
                .with_router(router)
                .with_routing_mode(RoutingMode::Hybrid)
                .build();

        assert!(session.is_per_command_routing());
        assert_eq!(session.mode(), SessionMode::PerCommand);
        assert_eq!(session.mode_state.routing_mode(), RoutingMode::Hybrid);
        // Metrics is always present now, not optional
        let _ = session.metrics; // Just verify it exists
    }

    // ==================== Session Business Logic Tests ====================

    #[test]
    fn test_mode_getter() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let router = Arc::new(BackendSelector::new());

        // Per-command mode
        let session = ClientSession::new_with_router(
            addr.into(),
            buffer_pool.clone(),
            router,
            RoutingMode::PerCommand,
            test_auth_handler(),
            test_metrics(),
        );
        assert_eq!(session.mode(), SessionMode::PerCommand);

        // Stateful mode (no router)
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );
        assert_eq!(session.mode(), SessionMode::Stateful);
    }

    #[test]
    fn test_username_initially_none() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert!(session.username().is_none());
    }

    #[test]
    fn test_session_counts_as_anonymous_until_drop() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let metrics = MetricsCollector::new(1);

        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            metrics.clone(),
        );

        let snapshot = metrics.snapshot(None);
        let anonymous = snapshot
            .user_stats
            .iter()
            .find(|stats| stats.username == crate::constants::user::ANONYMOUS)
            .expect("new session should be visible as anonymous");
        assert_eq!(anonymous.active_connections.get(), 1);

        drop(session);

        let snapshot = metrics.snapshot(None);
        let anonymous = snapshot
            .user_stats
            .iter()
            .find(|stats| stats.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats should remain for lifetime totals");
        assert_eq!(anonymous.active_connections.get(), 0);
    }

    #[test]
    fn test_set_username_and_get() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert_eq!(
            session.set_username("testuser".to_string()),
            crate::session::AuthenticationTransition::NewlyAuthenticated
        );

        let username = session.username();
        assert!(username.is_some());
        assert_eq!(username, Some("testuser"));
    }

    #[test]
    fn test_set_username_moves_live_connection_from_anonymous_to_user_once() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let metrics = MetricsCollector::new(1);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            metrics.clone(),
        );

        assert_eq!(
            session.set_username("testuser".to_string()),
            crate::session::AuthenticationTransition::NewlyAuthenticated
        );
        assert_eq!(
            session.set_username("testuser".to_string()),
            crate::session::AuthenticationTransition::AlreadyAuthenticated
        );

        let snapshot = metrics.snapshot(None);
        let anonymous = snapshot
            .user_stats
            .iter()
            .find(|stats| stats.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous bucket should exist");
        let user = snapshot
            .user_stats
            .iter()
            .find(|stats| stats.username == "testuser")
            .expect("authenticated user bucket should exist");
        assert_eq!(anonymous.active_connections.get(), 0);
        assert_eq!(user.active_connections.get(), 1);
        assert_eq!(user.total_connections.get(), 1);

        drop(session);

        let snapshot = metrics.snapshot(None);
        let user = snapshot
            .user_stats
            .iter()
            .find(|stats| stats.username == "testuser")
            .expect("authenticated user bucket should remain");
        assert_eq!(user.active_connections.get(), 0);
        assert_eq!(user.total_connections.get(), 1);
    }

    #[test]
    fn test_username_cheap_clone() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert_eq!(
            session.set_username("testuser".to_string()),
            crate::session::AuthenticationTransition::NewlyAuthenticated
        );

        let username1 = session.username();
        let username2 = session.username();

        assert!(username1.is_some());
        assert!(username2.is_some());
        assert_eq!(username1, username2);
        assert_eq!(username1, Some("testuser"));
    }

    #[test]
    fn test_connection_stats_none_by_default() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        assert!(session.connection_stats().is_none());
    }

    #[test]
    fn test_connection_stats_with_aggregator() {
        use crate::metrics::ConnectionStatsAggregator;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let stats = ConnectionStatsAggregator::default();

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        )
        .with_connection_stats(stats)
        .build();

        assert!(session.connection_stats().is_some());
    }

    // ==================== Metrics Helper Methods Tests ====================

    #[test]
    fn test_metrics_direct_calls_no_metrics() {
        use crate::types::BackendId;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let session = ClientSession::new(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            test_metrics(),
        );

        // Metrics is always present now
        session.metrics.record_command(BackendId::from_index(0));
        session.metrics.user_command(session.username());
        session.metrics.stateful_session_started();
        session.metrics.stateful_session_ended();
        session.metrics.user_bytes_sent(session.username(), 1024);
        session
            .metrics
            .user_bytes_received(session.username(), 2048);
    }

    #[test]
    fn test_metrics_direct_calls_with_metrics() {
        use crate::metrics::MetricsCollector;
        use crate::types::BackendId;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let metrics = MetricsCollector::new(1); // 1 backend

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            metrics.clone(),
        )
        .build();

        assert_eq!(
            session.set_username("testuser".to_string()),
            crate::session::AuthenticationTransition::NewlyAuthenticated
        );

        // Call metrics directly - should record
        session.metrics.record_command(BackendId::from_index(0));
        session.metrics.user_command(session.username());
        session.metrics.stateful_session_started();
        session.metrics.stateful_session_ended();
        session.metrics.user_bytes_sent(session.username(), 1024);
        session
            .metrics
            .user_bytes_received(session.username(), 2048);

        // Verify metrics were recorded (snapshot should have data)
        let snapshot = metrics.snapshot(None);
        assert!(!snapshot.backend_stats.is_empty());
        assert!(snapshot.backend_stats[0].total_commands.get() > 0);
    }

    #[test]
    fn test_record_command_with_metrics() {
        use crate::metrics::MetricsCollector;
        use crate::types::BackendId;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let metrics = MetricsCollector::new(1); // 1 backend

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            metrics.clone(),
        )
        .build();

        let backend_id = BackendId::from_index(0);
        session.metrics.record_command(backend_id);

        let snapshot = metrics.snapshot(None);
        assert_eq!(snapshot.backend_stats[0].total_commands.get(), 1);
    }

    #[test]
    fn test_user_bytes_tracking() {
        use crate::metrics::MetricsCollector;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let metrics = MetricsCollector::new(1); // 1 backend

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            metrics.clone(),
        )
        .build();

        assert_eq!(
            session.set_username("testuser".to_string()),
            crate::session::AuthenticationTransition::NewlyAuthenticated
        );
        session.metrics.user_bytes_sent(session.username(), 1024);
        session
            .metrics
            .user_bytes_received(session.username(), 2048);

        let snapshot = metrics.snapshot(None);
        let user_stats = snapshot
            .user_stats
            .iter()
            .find(|s| s.username == "testuser");
        assert!(user_stats.is_some());

        let stats = user_stats.unwrap();
        assert_eq!(stats.bytes_sent.as_u64(), 1024);
        assert_eq!(stats.bytes_received.as_u64(), 2048);
    }

    #[test]
    fn test_stateful_session_tracking() {
        use crate::metrics::MetricsCollector;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let metrics = MetricsCollector::new(1); // 1 backend

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            metrics.clone(),
        )
        .build();

        session.metrics.stateful_session_started();

        let snapshot = metrics.snapshot(None);
        assert_eq!(
            snapshot.stateful_sessions,
            crate::metrics::StatefulSessions::new(1)
        );

        session.metrics.stateful_session_ended();

        let snapshot = metrics.snapshot(None);
        assert_eq!(
            snapshot.stateful_sessions,
            crate::metrics::StatefulSessions::ZERO
        );
    }

    #[test]
    fn test_cached_user_metrics_handles_and_auth_transition() {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);
        let buffer_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 4);
        let metrics = MetricsCollector::new(1);

        let session = ClientSession::builder(
            addr.into(),
            buffer_pool,
            test_auth_handler(),
            metrics.clone(),
        )
        .build();

        assert!(session.user_metrics_auth.get().is_none());

        session.record_user_command();
        session.record_user_bytes_transferred(128, 512);
        assert!(session.user_metrics_auth.get().is_none());

        let snapshot = metrics.snapshot(None);
        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        assert_eq!(anon.total_commands.get(), 1);
        assert_eq!(anon.bytes_sent.as_u64(), 128);
        assert_eq!(anon.bytes_received.as_u64(), 512);

        assert_eq!(
            session.set_username("alice".to_string()),
            crate::session::AuthenticationTransition::NewlyAuthenticated
        );
        assert!(session.user_metrics_auth.get().is_some());

        session.record_user_command();
        session.record_user_bytes_transferred(64, 256);

        let snapshot = metrics.snapshot(None);
        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        assert_eq!(anon.total_commands.get(), 1);
        assert_eq!(anon.bytes_sent.as_u64(), 128);
        assert_eq!(anon.bytes_received.as_u64(), 512);

        let alice = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == "alice")
            .expect("authenticated user stats present");
        assert_eq!(alice.total_commands.get(), 1);
        assert_eq!(alice.bytes_sent.as_u64(), 64);
        assert_eq!(alice.bytes_received.as_u64(), 256);
    }
}
