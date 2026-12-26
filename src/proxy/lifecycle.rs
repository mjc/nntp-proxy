//! Session lifecycle management, idle tracking, and connection helpers
//!
//! Contains the private helper methods on `NntpProxy` for managing
//! session setup, finalization, metrics recording, and idle pool cleanup.

use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
#[cfg(test)]
use tokio::net::TcpStream;
use tracing::{debug, info, warn};

use crate::cache::UnifiedCache;
use crate::config::RoutingMode;
use crate::pool::ConnectionProvider;
use crate::router;
use crate::session::{ClientSession, ClientSocket};
use crate::types::{self, ClientAddress, TransferMetrics};

use crate::session::SessionError;

use super::NntpProxy;

#[allow(clippy::cast_possible_truncation)]
fn elapsed_nanos_u64(start: std::time::Instant) -> u64 {
    // This is a monotonic diagnostic timestamp. Saturating on overflow keeps
    // the last-activity marker valid without threading error handling through
    // the shutdown path.
    u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

struct ClientConnectionGuard<'a>(&'a NntpProxy);

impl<'a> ClientConnectionGuard<'a> {
    fn new(proxy: &'a NntpProxy) -> Self {
        proxy.increment_active_clients();
        proxy.record_connection_opened();
        Self(proxy)
    }
}

impl Drop for ClientConnectionGuard<'_> {
    fn drop(&mut self) {
        self.0.record_connection_closed();
        self.0.decrement_active_clients();
    }
}

impl NntpProxy {
    // Helper methods for session management

    #[inline]
    pub(super) fn record_connection_opened(&self) {
        self.metrics.connection_opened();
    }

    #[inline]
    pub(super) fn record_connection_closed(&self) {
        self.metrics.connection_closed();
    }

    /// Increment active client count
    ///
    /// Call this when a new client connection is accepted.
    #[inline]
    pub fn increment_active_clients(&self) {
        self.active_clients.fetch_add(1, Ordering::Relaxed);
        self.local_active_clients.fetch_add(1, Ordering::Relaxed);
    }

    /// Decrement active client count and update last activity timestamp
    ///
    /// Call this when a client connection closes.
    #[inline]
    pub fn decrement_active_clients(&self) {
        self.local_active_clients.fetch_sub(1, Ordering::Relaxed);
        let prev = self.active_clients.fetch_sub(1, Ordering::Relaxed);

        // When last client disconnects, record the timestamp
        if prev == 1 {
            let nanos = elapsed_nanos_u64(self.start_instant);
            self.last_activity_nanos.store(nanos, Ordering::Relaxed);
        }
    }

    /// Check if any backend pools should be cleared due to idle timeout.
    ///
    /// Returns true if any pools were cleared.
    /// Each backend is checked independently against its configured `backend_idle_timeout`.
    /// A backend's pool is cleared when:
    /// 1. No clients are currently active
    /// 2. The last activity was more than that backend's `backend_idle_timeout` ago
    ///
    /// This prevents stale connections from accumulating during overnight idle periods.
    pub(crate) fn check_and_clear_stale_pools(&self) -> bool {
        // Fast path: if there are active clients, pools are in use
        if self.active_clients.load(Ordering::Relaxed) > 0 {
            return false;
        }

        let last_activity_nanos = self.last_activity_nanos.load(Ordering::Relaxed);

        // Before the first client connects, prewarmed backend pools still age
        // from process start and must be eligible for idle cleanup.
        let last_activity = Duration::from_nanos(last_activity_nanos);
        let now = self.start_instant.elapsed();
        let idle_duration = now.saturating_sub(last_activity);

        let mut stale_backends = Vec::new();
        for (server, provider) in self.servers.iter().zip(&self.connection_providers) {
            if !server.backend_idle_timeout.is_zero()
                && idle_duration > server.backend_idle_timeout
                && provider.status_counts().available > 0
            {
                provider.clear_idle_connections();
                stale_backends.push((
                    server.name.as_ref().to_string(),
                    server.backend_idle_timeout.as_secs(),
                ));
            }
        }

        if stale_backends.is_empty() {
            return false;
        }

        info!(
            idle_secs = idle_duration.as_secs(),
            backend_count = stale_backends.len(),
            stale_backends = ?stale_backends,
            "Clearing idle backend connections"
        );

        true
    }

    /// Evict pooled backend connections whose per-connection idle time exceeds their timeout.
    ///
    /// Unlike [`Self::check_and_clear_stale_pools`], this safely evicts idle sockets on
    /// unused backends even while other clients remain connected.
    pub(crate) fn evict_idle_backend_connections(&self) -> usize {
        self.connection_providers
            .iter()
            .map(crate::pool::DeadpoolConnectionProvider::evict_idle_connections)
            .sum()
    }

    /// Build a session with standard configuration (conditionally enables metrics)
    pub(super) fn build_session(
        &self,
        client_addr: ClientAddress,
        router: Option<Arc<router::BackendSelector>>,
        routing_mode: RoutingMode,
        cache: Arc<UnifiedCache>,
    ) -> ClientSession {
        // Start with base builder
        let builder = ClientSession::builder(
            client_addr,
            self.buffer_pool.clone(),
            self.auth_handler.clone(),
            self.metrics.clone(),
        )
        .with_routing_mode(routing_mode)
        .with_connection_stats(self.connection_stats.clone())
        .with_cache(cache)
        .with_adaptive_precheck(self.adaptive_precheck)
        .with_article_lookup_timeout(self.article_lookup_timeout)
        .with_pipeline_write_idle_timeout(self.pipeline_write_idle_timeout)
        .with_active_clients(Arc::clone(&self.local_active_clients));

        // Apply optional router
        let builder = match router {
            Some(r) => builder.with_router(r),
            None => builder,
        };

        builder.build()
    }

    /// Log session completion and record stats
    pub(super) fn log_session_completion(
        &self,
        client_addr: ClientAddress,
        session_id: &str,
        session: &ClientSession,
        metrics: &types::TransferMetrics,
    ) {
        debug!(
            mode = ?session.mode(),
            "Session {} [{}] ↑{} ↓{}",
            client_addr,
            session_id,
            crate::formatting::format_bytes(metrics.client_to_backend.as_u64()),
            crate::formatting::format_bytes(metrics.backend_to_client.as_u64())
        );
    }

    /// Log backend routing selection
    #[inline]
    pub(super) fn log_routing_selection(
        &self,
        client_addr: ClientAddress,
        backend_id: crate::types::BackendId,
        server: &crate::config::Server,
    ) {
        info!(
            "Routing client {} to backend {:?} ({}:{})",
            client_addr, backend_id, server.host, server.port
        );
    }

    /// Log connection pool status for monitoring
    #[inline]
    pub(super) fn log_pool_status(&self, server_idx: usize) {
        let pool_status = self.connection_providers[server_idx].status();
        debug!(
            "Pool status for {}: {}/{} available, {} created",
            self.servers[server_idx].name,
            pool_status.available,
            pool_status.max_size,
            pool_status.created
        );
    }

    /// Delay the greeting until checkout succeeds so a failed checkout sends only 400.
    ///
    /// Retries eligible backends across tiers before giving up and replying 400.
    pub(super) async fn acquire_stateful_connection(
        &self,
        client_stream: &mut ClientSocket,
        client_addr: ClientAddress,
    ) -> Result<
        (
            crate::types::BackendId,
            crate::router::CommandGuard,
            crate::pool::ConnectionGuard,
        ),
        SessionError,
    > {
        let client_id = types::ClientId::new();
        let mut unavailable = crate::router::SuppressedBackends::empty();
        let mut last_error = None;
        loop {
            let backend_id = match self.router.route(
                crate::router::RouteRequest::new(client_id).suppressing_backends(unavailable),
            ) {
                Ok(id) => id,
                Err(error) => {
                    client_stream.unavailable().await?;
                    return Err(SessionError::Backend(last_error.unwrap_or(error)));
                }
            };
            let reservation = crate::router::BackendSelector::guard_for_routed_backend(
                Arc::clone(&self.router),
                backend_id,
            );
            let server_idx = backend_id.as_index();
            let server_name = &self.servers[server_idx].name;

            self.log_routing_selection(client_addr, backend_id, &self.servers[server_idx]);
            self.log_pool_status(server_idx);

            match self.connection_providers[server_idx]
                .checkout_connection_guard()
                .await
            {
                Ok(conn_guard) => {
                    debug!(server = %server_name, "Got pooled connection");
                    self.apply_tcp_optimizations(client_stream);
                    return Ok((backend_id, reservation, conn_guard.activate()));
                }
                Err(e) => {
                    tracing::error!(
                        server = %server_name,
                        client = %client_addr,
                        error = %e,
                        "Failed to get pooled connection"
                    );
                    unavailable.suppress(backend_id);
                    last_error = Some(anyhow::anyhow!(
                        "Failed to get pooled connection for '{server_name}': {e}"
                    ));
                    drop(reservation);
                }
            }
        }
    }

    /// Prepare per-command connection - record, greet, optimize
    pub(super) async fn prepare_per_command_connection(
        &self,
        client_stream: &mut ClientSocket,
        client_addr: ClientAddress,
    ) -> Result<()> {
        client_stream.greet(client_addr).await?;
        self.apply_tcp_optimizations(client_stream);
        Ok(())
    }

    /// Create session with router and cache configuration
    #[inline]
    pub(super) fn create_session(
        &self,
        client_addr: ClientAddress,
        router: Option<Arc<crate::router::BackendSelector>>,
    ) -> ClientSession {
        self.build_session(client_addr, router, self.routing_mode, self.cache.clone())
    }

    /// Generate short session ID for logging
    #[inline]
    pub(super) fn generate_session_id(session: &ClientSession) -> String {
        crate::formatting::short_id(session.client_id().as_uuid())
    }

    /// Apply TCP optimizations to client socket
    #[inline]
    pub(super) fn apply_tcp_optimizations(&self, client_stream: &ClientSocket) {
        client_stream
            .optimize(
                self.memory.socket_recv_buffer_size,
                self.memory.socket_send_buffer_size,
            )
            .map_err(|e| debug!("Failed to optimize client socket: {}", e))
            .ok();
    }

    /// Get display name for current routing mode
    #[inline]
    pub(super) fn routing_mode_display_name(&self) -> &'static str {
        self.routing_mode.short_name()
    }

    /// Finalize stateful session with metrics and cleanup
    pub(super) fn finalize_stateful_session(
        &self,
        metrics: Result<TransferMetrics, SessionError>,
        client_addr: ClientAddress,
        session_id: &str,
        session: &ClientSession,
        backend_id: crate::types::BackendId,
    ) -> Result<(), SessionError> {
        self.record_connection_if_unauthenticated(session);
        self.record_session_metrics(metrics, client_addr, session_id, session, Some(backend_id))
    }

    /// Finalize per-command session with logging and cleanup
    pub(super) fn finalize_per_command_session(
        &self,
        metrics: Result<TransferMetrics, SessionError>,
        client_addr: ClientAddress,
        session_id: &str,
        session: &ClientSession,
    ) -> Result<(), SessionError> {
        self.record_session_metrics(metrics, client_addr, session_id, session, None)
    }

    /// Record connection for unauthenticated sessions only
    #[inline]
    pub(super) fn record_connection_if_unauthenticated(&self, session: &ClientSession) {
        if !self.auth_handler.is_enabled() || session.username().is_none() {
            let mode = self.session_mode_label(session.mode());
            self.connection_stats.record_session_connection(
                session.client_id(),
                session.username(),
                mode,
            );
        }
    }

    /// Log session backend error once with structured client, session, and backend fields.
    fn log_session_backend_error(
        &self,
        client_addr: ClientAddress,
        session_id: &str,
        backend_id: Option<crate::types::BackendId>,
        inner: &anyhow::Error,
    ) {
        let backend = backend_id
            .and_then(|bid| self.servers.get(bid.as_index()))
            .map_or("none", |server| server.name.as_str());
        warn!(
            client = %client_addr,
            session_id = %session_id,
            backend = %backend,
            error = ?inner,
            "Session error"
        );
    }

    /// Log session outcome once, keeping client disconnects silent.
    pub(super) fn log_session_outcome(
        &self,
        metrics: &Result<TransferMetrics, SessionError>,
        client_addr: ClientAddress,
        session_id: &str,
        session: &ClientSession,
        backend_id: Option<crate::types::BackendId>,
    ) {
        match metrics {
            Ok(m) => self.log_session_completion(client_addr, session_id, session, m),
            Err(SessionError::ClientDisconnect(_)) => {}
            Err(SessionError::Backend(inner)) => {
                self.log_session_backend_error(client_addr, session_id, backend_id, inner);
            }
        }
    }

    /// Record session metrics and log completion or errors
    pub(super) fn record_session_metrics(
        &self,
        metrics: Result<TransferMetrics, SessionError>,
        client_addr: ClientAddress,
        session_id: &str,
        session: &ClientSession,
        backend_id: Option<crate::types::BackendId>,
    ) -> Result<(), SessionError> {
        self.log_session_outcome(&metrics, client_addr, session_id, session, backend_id);
        match metrics {
            Ok(_) => Ok(()),
            Err(e) => {
                // Only charge backend error metrics for backend faults — client
                // disconnects, client-side write/auth errors, and local pipe
                // errors are not backend failures.
                if matches!(e, SessionError::Backend(_))
                    && let Some(bid) = backend_id
                    && !e.is_client_error()
                    && !e.is_local_pipe_error()
                {
                    self.metrics.record_error(bid);
                }
                Err(e)
            }
        }
    }

    /// Get session mode label for logging
    #[inline]
    pub(super) const fn session_mode_label(
        &self,
        session_mode: crate::session::SessionMode,
    ) -> &'static str {
        use crate::session::SessionMode;
        match (session_mode, self.routing_mode) {
            (SessionMode::PerCommand, _) => "per-command",
            (SessionMode::Stateful, RoutingMode::Stateful) => "stateful",
            (SessionMode::Stateful, RoutingMode::Hybrid) => "hybrid",
            (SessionMode::Stateful, _) => "stateful",
        }
    }

    pub async fn handle_client(
        &self,
        client_stream: impl Into<ClientSocket>,
        client_addr: ClientAddress,
    ) -> Result<(), SessionError> {
        let mut client_stream = client_stream.into();
        debug!("New client connection from {}", client_addr);

        // Check for stale pools before handling (lazy recreation after idle)
        self.check_and_clear_stale_pools();
        let _connection_guard = ClientConnectionGuard::new(self);

        async {
            let (backend_id, _backend_reservation, conn_guard) = match self
                .acquire_stateful_connection(&mut client_stream, client_addr)
                .await
            {
                Ok(acquired) => acquired,
                Err(e) => {
                    if let SessionError::Backend(ref inner) = e {
                        self.log_session_backend_error(client_addr, "setup", None, inner);
                    }
                    return Err(e);
                }
            };

            let session = self.create_session(client_addr, None);
            let session_id = Self::generate_session_id(&session);

            debug!("Starting stateful session for client {}", client_addr);

            let metrics = session
                .handle_stateful_session_with_guard(client_stream, backend_id, conn_guard)
                .await;

            self.finalize_stateful_session(metrics, client_addr, &session_id, &session, backend_id)
        }
        .await
    }

    /// Handle client connection using per-command routing mode
    ///
    /// This creates a session with the router, allowing commands from this client
    /// to be routed to different backends based on load balancing.
    /// The boxed entry-point future keeps instrumentation wrappers from expanding
    /// the complete session state machine into their own generated future types.
    pub fn handle_client_per_command_routing(
        &self,
        client_stream: impl Into<ClientSocket>,
        client_addr: ClientAddress,
    ) -> futures::future::BoxFuture<'_, Result<(), SessionError>> {
        let client_stream = client_stream.into();
        Box::pin(async move {
            // Check for stale pools before handling (lazy recreation after idle)
            self.check_and_clear_stale_pools();
            let _connection_guard = ClientConnectionGuard::new(self);

            self.handle_per_command_client(client_stream, client_addr)
                .await
        })
    }

    /// Handle a per-command routing session
    async fn handle_per_command_client(
        &self,
        mut client_stream: ClientSocket,
        client_addr: ClientAddress,
    ) -> Result<(), SessionError> {
        let mode_label = self.routing_mode_display_name();
        debug!(
            "New {} routing client connection from {}",
            mode_label, client_addr
        );

        if let Err(e) = self
            .prepare_per_command_connection(&mut client_stream, client_addr)
            .await
            .map_err(SessionError::from)
        {
            if let SessionError::Backend(ref inner) = e {
                self.log_session_backend_error(client_addr, "setup", None, inner);
            }
            return Err(e);
        }

        let mut session = self.create_session(client_addr, Some(self.router.clone()));
        let session_id = Self::generate_session_id(&session);

        let metrics = session.handle_per_command_routing(client_stream).await;

        self.finalize_per_command_session(metrics, client_addr, &session_id, &session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RoutingMode;
    use crate::session::SessionMode;
    use std::sync::Arc;
    use std::time::Duration;

    async fn spawn_mock_backend() -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if stream
                        .write_all(b"200 Mock Backend Ready\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }

                    let mut buffer = [0u8; 1024];
                    loop {
                        let n = match stream.read(&mut buffer).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };

                        let cmd = String::from_utf8_lossy(&buffer[..n]).to_uppercase();
                        if cmd.starts_with("DATE") {
                            let _ = stream.write_all(b"111 20260101000000\r\n").await;
                        } else if cmd.starts_with("QUIT") {
                            let _ = stream.write_all(b"205 Goodbye\r\n").await;
                            break;
                        } else {
                            let _ = stream.write_all(b"200 OK\r\n").await;
                        }
                    }
                });
            }
        });

        addr
    }

    fn create_test_config() -> crate::config::Config {
        super::super::tests::create_test_config()
    }

    #[tokio::test]
    async fn cancelled_handlers_release_both_connection_counters() {
        for mode in [
            RoutingMode::Stateful,
            RoutingMode::PerCommand,
            RoutingMode::Hybrid,
        ] {
            let proxy = NntpProxy::new_sync(create_test_config(), mode).unwrap();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (stream, addr) = listener.accept().await.unwrap();
            let mut handler = Box::pin(async {
                match mode {
                    RoutingMode::Stateful => proxy.handle_client(stream, addr.into()).await,
                    _ => {
                        proxy
                            .handle_client_per_command_routing(stream, addr.into())
                            .await
                    }
                }
            });
            assert!(futures::poll!(&mut handler).is_pending());
            assert_eq!(proxy.active_clients.load(Ordering::Relaxed), 1);
            drop(handler);
            drop(client);
            assert_eq!(proxy.active_clients.load(Ordering::Relaxed), 0);
            assert_eq!(proxy.metrics.snapshot(None).active_connections.get(), 0);
        }
    }

    #[test]
    fn errored_sessions_release_aggregator_bookkeeping_on_drop() {
        let proxy = NntpProxy::new_sync(create_test_config(), RoutingMode::PerCommand).unwrap();
        let addr = ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap());
        for error in [
            SessionError::Backend(anyhow::anyhow!("test")),
            SessionError::ClientDisconnect(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
        ] {
            let session = proxy.create_session(addr, Some(proxy.router.clone()));
            proxy.record_connection_if_unauthenticated(&session);
            assert_eq!(proxy.connection_stats.tracked_session_count(), 1);
            let result = proxy.finalize_per_command_session(Err(error), addr, "session", &session);
            assert!(result.is_err());
            drop(session);
            assert_eq!(proxy.connection_stats.tracked_session_count(), 0);
        }
    }

    #[test]
    fn test_session_mode_label_per_command() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::PerCommand).unwrap();

        let label = proxy.session_mode_label(SessionMode::PerCommand);
        assert_eq!(label, "per-command");
    }

    #[test]
    fn test_session_mode_label_stateful() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        let label = proxy.session_mode_label(SessionMode::Stateful);
        assert_eq!(label, "stateful");
    }

    #[test]
    fn test_session_mode_label_stateful_hybrid() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Hybrid).unwrap();

        let label = proxy.session_mode_label(SessionMode::Stateful);
        assert_eq!(label, "hybrid");
    }

    #[test]
    fn test_routing_mode_display_name_matches_configured_mode() {
        let config = create_test_config();

        let per_command = NntpProxy::new_sync(config.clone(), RoutingMode::PerCommand).unwrap();
        assert_eq!(per_command.routing_mode_display_name(), "per-command");

        let hybrid = NntpProxy::new_sync(config.clone(), RoutingMode::Hybrid).unwrap();
        assert_eq!(hybrid.routing_mode_display_name(), "hybrid");

        let stateful = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();
        assert_eq!(stateful.routing_mode_display_name(), "stateful");
    }

    #[test]
    fn test_generate_session_id_format() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        let session = proxy.create_session(
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap()),
            None,
        );

        let session_id = NntpProxy::generate_session_id(&session);

        // Should be a short UUID (8 characters)
        assert_eq!(session_id.len(), 8);
    }

    #[test]
    fn test_create_session_without_router() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        let session = proxy.create_session(
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap()),
            None,
        );

        // Session should be created successfully
        assert_eq!(session.mode(), SessionMode::Stateful);
    }

    #[test]
    fn test_create_session_with_router() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::PerCommand).unwrap();

        let session = proxy.create_session(
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap()),
            Some(proxy.router.clone()),
        );

        // Session mode depends on router presence and config
        // With router, it should be per-command
        assert_eq!(session.mode(), SessionMode::PerCommand);
    }

    #[test]
    fn test_record_connection_if_unauthenticated_no_auth() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap());

        let session = proxy.create_session(
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap()),
            None,
        );

        // Should not panic
        proxy.record_connection_if_unauthenticated(&session);

        // Connection should be recorded (we can't easily verify without exposing internals)
    }

    #[test]
    fn test_record_session_metrics_success() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap());

        let session = proxy.create_session(
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap()),
            None,
        );
        let session_id = NntpProxy::generate_session_id(&session);

        let metrics = TransferMetrics {
            client_to_backend: crate::types::ClientToBackendBytes::new(1024),
            backend_to_client: crate::types::BackendToClientBytes::new(2048),
        };

        let result = proxy.record_session_metrics(
            Ok(metrics),
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap()),
            &session_id,
            &session,
            Some(crate::types::BackendId::from_index(0)),
        );

        assert!(result.is_ok());
        let snapshot = proxy.metrics().snapshot(None);
        assert_eq!(snapshot.backend_stats[0].bytes_sent.as_u64(), 0);
        assert_eq!(snapshot.backend_stats[0].bytes_received.as_u64(), 0);
    }

    #[test]
    fn test_record_session_metrics_error() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap());
        let client_addr =
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap());

        let session = proxy.create_session(client_addr, None);
        let session_id = NntpProxy::generate_session_id(&session);

        let disconnect_result = proxy.record_session_metrics(
            Err(SessionError::ClientDisconnect(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "peer reset",
            ))),
            client_addr,
            &session_id,
            &session,
            Some(crate::types::BackendId::from_index(0)),
        );
        assert!(disconnect_result.is_err());
        assert_eq!(
            proxy.metrics().snapshot(None).backend_stats[0].errors.get(),
            0,
            "client disconnects must not increment backend error counters"
        );

        let result = proxy.record_session_metrics(
            Err(SessionError::Backend(anyhow::anyhow!("test error"))),
            client_addr,
            &session_id,
            &session,
            Some(crate::types::BackendId::from_index(0)),
        );

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().to_string(), "test error");
        assert_eq!(
            proxy.metrics().snapshot(None).backend_stats[0].errors.get(),
            1
        );
    }

    #[tokio::test]
    async fn test_prepare_per_command_connection() {
        let config = create_test_config();
        let proxy = Arc::new(
            NntpProxy::new(config, RoutingMode::PerCommand)
                .await
                .unwrap(),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Spawn a simple acceptor that reads greeting
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.try_read(&mut buf); // Read greeting
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let client_addr = ClientAddress::from(stream.peer_addr().unwrap());

        let result = proxy
            .prepare_per_command_connection(&mut stream.into(), client_addr)
            .await;
        assert!(result.is_ok());
    }

    #[test]
    fn test_routing_mode_display_name_empty_cache() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Hybrid).unwrap();

        let _empty_cache = Arc::new(crate::cache::UnifiedCache::availability(
            std::time::Duration::MAX,
        ));
        assert_eq!(proxy.routing_mode_display_name(), "hybrid");
    }

    #[test]
    fn test_log_routing_selection() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap());

        let backend_id = crate::types::BackendId::from_index(0);
        let client_addr =
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap());

        // Should not panic
        proxy.log_routing_selection(client_addr, backend_id, &proxy.servers()[0]);
    }

    #[test]
    fn test_log_pool_status() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap());

        // Should not panic
        proxy.log_pool_status(0);
    }

    #[tokio::test]
    async fn test_apply_tcp_optimizations() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new(config, RoutingMode::Stateful).await.unwrap());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();

        // Should not panic
        proxy.apply_tcp_optimizations(&stream.into());
    }

    #[test]
    fn test_session_mode_labels_all_combinations() {
        use crate::session::SessionMode;

        // PerCommand mode
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config.clone(), RoutingMode::PerCommand).unwrap();
        assert_eq!(
            proxy.session_mode_label(SessionMode::PerCommand),
            "per-command"
        );

        // Stateful mode
        let proxy = NntpProxy::new_sync(config.clone(), RoutingMode::Stateful).unwrap();
        assert_eq!(proxy.session_mode_label(SessionMode::Stateful), "stateful");

        // Hybrid mode
        let proxy = NntpProxy::new_sync(config, RoutingMode::Hybrid).unwrap();
        assert_eq!(proxy.session_mode_label(SessionMode::Stateful), "hybrid");
    }

    #[test]
    fn test_finalize_stateful_session_success() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap());

        let client_addr =
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap());
        let session = proxy.create_session(client_addr, None);
        let session_id = NntpProxy::generate_session_id(&session);
        let backend_id = crate::types::BackendId::from_index(0);

        let metrics = TransferMetrics {
            client_to_backend: crate::types::ClientToBackendBytes::new(512),
            backend_to_client: crate::types::BackendToClientBytes::new(1024),
        };

        let result = proxy.finalize_stateful_session(
            Ok(metrics),
            client_addr,
            &session_id,
            &session,
            backend_id,
        );

        assert!(result.is_ok());
    }

    #[test]
    fn test_finalize_stateful_session_error() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap());

        let client_addr =
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap());
        let session = proxy.create_session(client_addr, None);
        let session_id = NntpProxy::generate_session_id(&session);
        let backend_id = crate::types::BackendId::from_index(0);

        let result = proxy.finalize_stateful_session(
            Err(SessionError::Backend(anyhow::anyhow!("connection error"))),
            client_addr,
            &session_id,
            &session,
            backend_id,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_finalize_per_command_session_success() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::PerCommand).unwrap());

        let client_addr =
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap());
        let session = proxy.create_session(client_addr, Some(proxy.router.clone()));
        let session_id = NntpProxy::generate_session_id(&session);

        let metrics = TransferMetrics {
            client_to_backend: crate::types::ClientToBackendBytes::new(256),
            backend_to_client: crate::types::BackendToClientBytes::new(512),
        };

        let result =
            proxy.finalize_per_command_session(Ok(metrics), client_addr, &session_id, &session);

        assert!(result.is_ok());
    }

    #[test]
    fn test_finalize_per_command_session_error() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::PerCommand).unwrap());

        let client_addr =
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap());
        let session = proxy.create_session(client_addr, Some(proxy.router.clone()));
        let session_id = NntpProxy::generate_session_id(&session);

        let result = proxy.finalize_per_command_session(
            Err(SessionError::Backend(anyhow::anyhow!("session failed"))),
            client_addr,
            &session_id,
            &session,
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_record_session_metrics_without_backend() {
        let config = create_test_config();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::PerCommand).unwrap());

        let client_addr =
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap());
        let session = proxy.create_session(client_addr, Some(proxy.router.clone()));
        let session_id = NntpProxy::generate_session_id(&session);

        let metrics = TransferMetrics {
            client_to_backend: crate::types::ClientToBackendBytes::new(128),
            backend_to_client: crate::types::BackendToClientBytes::new(256),
        };

        // Without backend_id (per-command mode)
        let result =
            proxy.record_session_metrics(Ok(metrics), client_addr, &session_id, &session, None);

        assert!(result.is_ok());
    }

    #[test]
    fn test_generate_session_id_uniqueness() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        let client_addr =
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap());

        let session1 = proxy.create_session(client_addr, None);
        let session2 = proxy.create_session(client_addr, None);

        let id1 = NntpProxy::generate_session_id(&session1);
        let id2 = NntpProxy::generate_session_id(&session2);

        // Should generate different IDs for different sessions
        assert_ne!(id1, id2);
    }

    // Idle tracking tests

    #[test]
    fn test_per_backend_idle_timeout_defaults() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        // All test servers should have the default backend_idle_timeout (10 minutes)
        for server in proxy.servers() {
            assert_eq!(
                server.backend_idle_timeout,
                Duration::from_secs(600),
                "Server '{}' should have default 10-minute backend_idle_timeout",
                server.name.as_ref(),
            );
        }
    }

    #[test]
    fn test_active_clients_increment_decrement() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        assert_eq!(proxy.active_clients.load(Ordering::Relaxed), 0);

        proxy.increment_active_clients();
        assert_eq!(proxy.active_clients.load(Ordering::Relaxed), 1);

        proxy.increment_active_clients();
        assert_eq!(proxy.active_clients.load(Ordering::Relaxed), 2);

        proxy.decrement_active_clients();
        assert_eq!(proxy.active_clients.load(Ordering::Relaxed), 1);

        proxy.decrement_active_clients();
        assert_eq!(proxy.active_clients.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_last_activity_updated_on_last_client_disconnect() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        // Initially no activity
        assert_eq!(proxy.last_activity_nanos.load(Ordering::Relaxed), 0);

        // Connect two clients
        proxy.increment_active_clients();
        proxy.increment_active_clients();

        // First client disconnects - should not update timestamp
        proxy.decrement_active_clients();
        assert_eq!(proxy.last_activity_nanos.load(Ordering::Relaxed), 0);

        // Second (last) client disconnects - should update timestamp
        proxy.decrement_active_clients();
        assert!(proxy.last_activity_nanos.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn test_check_and_clear_skips_when_clients_active() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        // Simulate a past activity
        proxy.last_activity_nanos.store(1, Ordering::Relaxed);

        // With active clients, should not clear
        proxy.increment_active_clients();
        let cleared = proxy.check_and_clear_stale_pools();
        assert!(!cleared);
    }

    #[test]
    fn test_check_and_clear_skips_when_never_active() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        // No prior activity (last_activity_nanos = 0)
        let cleared = proxy.check_and_clear_stale_pools();
        assert!(!cleared);
    }

    #[tokio::test]
    async fn test_check_and_clear_clears_prewarmed_pools_without_client_activity() {
        use crate::config::{Config, Server};
        use crate::types::{MaxConnections, Port};

        let backend_addr = spawn_mock_backend().await;
        let config = Config {
            servers: vec![
                Server::builder("127.0.0.1", Port::try_new(backend_addr.port()).unwrap())
                    .name("Prewarmed Backend")
                    .max_connections(MaxConnections::try_new(1).unwrap())
                    .backend_idle_timeout(Duration::from_nanos(1))
                    .build()
                    .unwrap(),
            ],
            ..Default::default()
        };
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        proxy.prewarm_connections().await.unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;

        assert!(
            proxy.check_and_clear_stale_pools(),
            "prewarmed idle backend pools should clear even before any client ever connects"
        );
    }

    #[test]
    fn test_check_and_clear_skips_when_recently_active() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        // Connect and disconnect to set timestamp
        proxy.increment_active_clients();
        proxy.decrement_active_clients();

        // Should not clear - just disconnected (within timeout)
        let cleared = proxy.check_and_clear_stale_pools();
        assert!(!cleared);
    }

    #[test]
    fn test_check_and_clear_clears_when_timeout_exceeded() {
        use crate::config::{Config, Server};
        use crate::types::{MaxConnections, Port};

        let config = Config {
            servers: vec![
                Server::builder("server1.example.com", Port::try_new(119).unwrap())
                    .name("Fast Timeout Server")
                    .max_connections(MaxConnections::try_new(2).unwrap())
                    .backend_idle_timeout(Duration::from_nanos(1)) // Expires immediately
                    .build()
                    .unwrap(),
            ],
            ..Default::default()
        };
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        // Store a very old last_activity (1ns from proxy start)
        // Any subsequent check will see idle_duration >> 1ns timeout
        proxy.last_activity_nanos.store(1, Ordering::Relaxed);

        // Give the clock at least 1ms to advance past the 1ns timeout
        std::thread::sleep(std::time::Duration::from_millis(1));

        let cleared = proxy.check_and_clear_stale_pools();
        assert!(
            !cleared,
            "Should skip clearing and return false when pool has no idle connections"
        );
    }

    #[test]
    fn test_check_and_clear_per_backend_independent_short_timeout() {
        use crate::config::{Config, Server};
        use crate::types::{MaxConnections, Port};

        // Only one backend with a short timeout and no idle connections — nothing to clear
        let config = Config {
            servers: vec![
                Server::builder("server1.example.com", Port::try_new(119).unwrap())
                    .name("Short Timeout")
                    .max_connections(MaxConnections::try_new(2).unwrap())
                    .backend_idle_timeout(Duration::from_nanos(1))
                    .build()
                    .unwrap(),
            ],
            ..Default::default()
        };
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();
        proxy.last_activity_nanos.store(1, Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(1));
        assert!(!proxy.check_and_clear_stale_pools());
    }

    #[test]
    fn test_check_and_clear_per_backend_independent_long_timeout() {
        use crate::config::{Config, Server};
        use crate::types::{MaxConnections, Port};

        // Only one backend with a very long timeout — should NOT clear
        let config = Config {
            servers: vec![
                Server::builder("server2.example.com", Port::try_new(119).unwrap())
                    .name("Long Timeout")
                    .max_connections(MaxConnections::try_new(2).unwrap())
                    .backend_idle_timeout(Duration::from_secs(24 * 60 * 60)) // 24h
                    .build()
                    .unwrap(),
            ],
            ..Default::default()
        };
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();
        proxy.last_activity_nanos.store(1, Ordering::Relaxed);

        // Even though activity was long ago, the 24h timeout hasn't passed
        let cleared = proxy.check_and_clear_stale_pools();
        assert!(
            !cleared,
            "Should NOT clear pools when timeout not yet exceeded"
        );
    }

    #[tokio::test]
    async fn test_check_and_clear_mixed_timeouts_returns_true_when_any_cleared() {
        use crate::config::{Config, Server};
        use crate::types::{MaxConnections, Port};

        let backend_addr = spawn_mock_backend().await;

        // Two backends: one exceeded with an idle connection, one not — returns true
        let config = Config {
            servers: vec![
                Server::builder("127.0.0.1", Port::try_new(backend_addr.port()).unwrap())
                    .name("Short Timeout")
                    .max_connections(MaxConnections::try_new(2).unwrap())
                    .backend_idle_timeout(Duration::from_nanos(1))
                    .build()
                    .unwrap(),
                Server::builder("server2.example.com", Port::try_new(119).unwrap())
                    .name("Long Timeout")
                    .max_connections(MaxConnections::try_new(2).unwrap())
                    .backend_idle_timeout(Duration::from_secs(24 * 60 * 60))
                    .build()
                    .unwrap(),
            ],
            ..Default::default()
        };
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();
        let conn = proxy.connection_providers[0]
            .checkout_connection_guard()
            .await
            .unwrap();
        conn.release();
        proxy.last_activity_nanos.store(1, Ordering::Relaxed);
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;

        let cleared = proxy.check_and_clear_stale_pools();
        assert!(
            cleared,
            "Should return true when at least one backend exceeded its timeout and had idle connections"
        );
    }

    #[tokio::test]
    async fn test_evict_idle_backend_connections_ignores_active_clients_and_zero_timeout() {
        use crate::config::{Config, Server};
        use crate::types::{MaxConnections, Port};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener_evict = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_evict = listener_evict.local_addr().unwrap().port();
        let listener_keep = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port_keep = listener_keep.local_addr().unwrap().port();

        let spawn_stub = |listener: tokio::net::TcpListener| {
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let (mut r, mut w) = stream.into_split();
                        if w.write_all(b"200 ready\r\n").await.is_err() {
                            return;
                        }
                        let mut buf = [0u8; 64];
                        loop {
                            match r.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let req = std::str::from_utf8(&buf[..n]).unwrap_or("");
                                    if req.contains("MODE READER") {
                                        let _ = w.write_all(b"200 mode reader\r\n").await;
                                    } else if req.contains("COMPRESS") {
                                        let _ = w.write_all(b"503 nope\r\n").await;
                                    }
                                }
                            }
                        }
                    });
                }
            })
        };
        let stub1 = spawn_stub(listener_evict);
        let stub2 = spawn_stub(listener_keep);

        let config = Config {
            servers: vec![
                Server::builder("127.0.0.1", Port::try_new(port_evict).unwrap())
                    .name("Short Evict")
                    .max_connections(MaxConnections::try_new(2).unwrap())
                    .backend_idle_timeout(Duration::from_millis(5))
                    .build()
                    .unwrap(),
                Server::builder("127.0.0.1", Port::try_new(port_keep).unwrap())
                    .name("Zero Disabled")
                    .max_connections(MaxConnections::try_new(2).unwrap())
                    .backend_idle_timeout(Duration::ZERO)
                    .build()
                    .unwrap(),
            ],
            ..Default::default()
        };
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();
        proxy.increment_active_clients();

        let c1 = proxy.connection_providers[0]
            .checkout_connection_guard()
            .await
            .unwrap();
        let c2 = proxy.connection_providers[1]
            .checkout_connection_guard()
            .await
            .unwrap();
        c1.release();
        c2.release();

        tokio::time::sleep(Duration::from_millis(20)).await;
        // Whole-proxy stale clearing still skips when clients are active.
        assert!(!proxy.check_and_clear_stale_pools());
        // Per-connection idle eviction clears only the expired non-zero backend.
        let evicted = proxy.evict_idle_backend_connections();
        assert_eq!(evicted, 1);
        assert_eq!(proxy.connection_providers[0].status_counts().available, 0);
        assert_eq!(proxy.connection_providers[1].status_counts().available, 1);

        stub1.abort();
        stub2.abort();
    }

    #[tokio::test]
    async fn stateful_session_flushes_backend_bytes_once_and_keeps_local_traffic_separate() {
        use crate::config::{Config, Server};
        use crate::types::{MaxConnections, Port};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let backend_addr = spawn_mock_backend().await;
        let config = Config {
            servers: vec![
                Server::builder(
                    backend_addr.ip().to_string(),
                    Port::try_new(backend_addr.port()).unwrap(),
                )
                .name("Test Backend")
                .max_connections(MaxConnections::try_new(2).unwrap())
                .build()
                .unwrap(),
            ],
            ..Default::default()
        };
        let proxy = Arc::new(NntpProxy::new(config, RoutingMode::Stateful).await.unwrap());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_connect = TcpStream::connect(listener.local_addr().unwrap());
        let proxy_accept = listener.accept();
        let (client_res, accept_res) = tokio::join!(client_connect, proxy_accept);
        let mut client = client_res.unwrap();
        let (proxy_stream, client_addr) = accept_res.unwrap();

        let proxy_clone = Arc::clone(&proxy);
        let session_task = tokio::spawn(async move {
            proxy_clone
                .handle_client(proxy_stream, client_addr.into())
                .await
        });

        let mut reader = BufReader::new(&mut client);
        let mut greeting = String::new();
        reader.read_line(&mut greeting).await.unwrap();
        assert_eq!(
            crate::protocol::StatusCode::parse(greeting.as_bytes()),
            Some(crate::protocol::StatusCode::new(201))
        );

        reader.get_mut().write_all(b"DATE\r\n").await.unwrap();
        reader.get_mut().flush().await.unwrap();
        let mut date_reply = String::new();
        reader.read_line(&mut date_reply).await.unwrap();
        assert_eq!(date_reply, "111 20260101000000\r\n");

        reader
            .get_mut()
            .write_all(b"CAPABILITIES\r\n")
            .await
            .unwrap();
        reader.get_mut().flush().await.unwrap();
        let expected_caps = crate::session::backend::capabilities_without_authinfo_response();
        let mut caps_buf = vec![0u8; expected_caps.len()];
        reader.read_exact(&mut caps_buf).await.unwrap();
        assert_eq!(caps_buf, expected_caps);
        let caps_bytes = caps_buf.len();

        reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();
        reader.get_mut().flush().await.unwrap();
        let mut quit_reply = Vec::new();
        reader.read_until(b'\n', &mut quit_reply).await.unwrap();
        assert_eq!(quit_reply, crate::protocol::CONNECTION_CLOSING);
        let mut eof = [0u8; 1];
        assert_eq!(reader.read(&mut eof).await.unwrap(), 0);
        drop(reader);
        drop(client);

        session_task.await.unwrap().unwrap();

        let snapshot = proxy.metrics().snapshot(None);
        assert_eq!(
            snapshot.backend_stats[0].bytes_sent.as_u64(),
            (b"DATE\r\n".len() + b"CAPABILITIES\r\n".len()) as u64,
            "stateful backend bytes_sent must include the upstream DATE and CAPABILITIES probe"
        );
        assert_eq!(
            snapshot.backend_stats[0].bytes_received.as_u64(),
            (b"111 20260101000000\r\n".len() + b"200 OK\r\n".len()) as u64,
            "stateful backend bytes_received must include the upstream DATE and CAPABILITIES probe replies and exclude local replies"
        );
        assert_eq!(snapshot.backend_stats[0].errors.get(), 0);

        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        assert_eq!(
            anon.bytes_sent.as_u64(),
            (b"DATE\r\n".len() + b"CAPABILITIES\r\n".len() + b"QUIT\r\n".len()) as u64
        );
        assert_eq!(
            anon.bytes_received.as_u64(),
            (b"111 20260101000000\r\n".len()
                + caps_bytes
                + crate::protocol::CONNECTION_CLOSING.len()) as u64
        );
    }

    proptest::proptest! {
        #[test]
        fn prop_client_disconnect_never_increments_backend_error_counters(
            events in proptest::collection::vec(
                (
                    proptest::prop_oneof![
                        proptest::strategy::Just(0u8),
                        proptest::strategy::Just(1u8),
                        proptest::strategy::Just(2u8),
                        proptest::strategy::Just(3u8),
                    ],
                    0usize..=1,
                    proptest::bool::ANY,
                ),
                1..=30,
            )
        ) {
            let mut config = create_test_config();
            if config.servers.len() < 2 {
                let mut extra = config.servers[0].clone();
                extra.name = crate::types::ServerName::try_new("test-server-extra").unwrap();
                config.servers.push(extra);
            }
            let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();
            let addr: std::net::SocketAddr = "127.0.0.1:41000".parse().unwrap();
            let session = proxy.create_session(ClientAddress::from(addr), None);

            let mut expected_errors = [0u64; 2];

            for (outcome_kind, backend_idx, stateful_mode) in events {
                let backend_id = crate::types::BackendId::from_index(backend_idx);
                let res: Result<TransferMetrics, SessionError> = match outcome_kind {
                    0 => Ok(TransferMetrics::zero()),
                    1 => Err(SessionError::ClientDisconnect(std::io::Error::from(
                        std::io::ErrorKind::BrokenPipe,
                    ))),
                    2 => Err(SessionError::ClientDisconnect(std::io::Error::from(
                        std::io::ErrorKind::ConnectionReset,
                    ))),
                    _ => Err(SessionError::Backend(anyhow::anyhow!("upstream failure"))),
                };

                if stateful_mode {
                    if matches!(outcome_kind, 3) {
                        expected_errors[backend_idx] += 1;
                    }
                    let recorded = proxy.finalize_stateful_session(
                        res,
                        ClientAddress::from(addr),
                        "test-session",
                        &session,
                        backend_id,
                    );
                    proptest::prop_assert_eq!(recorded.is_ok(), outcome_kind == 0);
                } else {
                    let recorded = proxy.finalize_per_command_session(
                        res,
                        ClientAddress::from(addr),
                        "test-session",
                        &session,
                    );
                    proptest::prop_assert_eq!(recorded.is_ok(), outcome_kind == 0);
                }
            }

            let snapshot = proxy.metrics().snapshot(None);
            for idx in 0..2 {
                proptest::prop_assert_eq!(snapshot.backend_stats[idx].errors.get(), expected_errors[idx]);
                proptest::prop_assert_eq!(snapshot.backend_stats[idx].errors_4xx.get(), 0);
                proptest::prop_assert_eq!(snapshot.backend_stats[idx].errors_5xx.get(), 0);
            }
        }
    }

    #[test]
    fn finalize_stateful_session_ignores_client_and_local_pipe_errors_for_backend_metrics() {
        let config = create_test_config();
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();
        let addr = ClientAddress::from("127.0.0.1:41001".parse::<std::net::SocketAddr>().unwrap());
        let session = proxy.create_session(addr, None);
        let bid = crate::types::BackendId::from_index(0);

        let non_backend_errors = [
            SessionError::from_client_io(std::io::Error::from(std::io::ErrorKind::TimedOut)),
            SessionError::from_client_error(anyhow::anyhow!("auth failure")),
            SessionError::from(
                crate::session::response_transfer::ResponseTransferError::LocalPipe(
                    anyhow::anyhow!("pipe discard error"),
                )
                .after_client_delivery(),
            ),
        ];
        for err in non_backend_errors {
            assert!(
                proxy
                    .finalize_stateful_session(Err(err), addr, "s1", &session, bid)
                    .is_err()
            );
        }
        assert_eq!(
            proxy.metrics().snapshot(None).backend_stats[0].errors.get(),
            0
        );

        let backend_err = SessionError::from_backend_error(
            std::io::Error::from(std::io::ErrorKind::ConnectionReset).into(),
        );
        assert!(
            proxy
                .finalize_stateful_session(Err(backend_err), addr, "s2", &session, bid)
                .is_err()
        );
        assert_eq!(
            proxy.metrics().snapshot(None).backend_stats[0].errors.get(),
            1
        );
    }

    #[tokio::test]
    async fn acquire_stateful_connection_retries_next_eligible_backend() {
        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead_listener.local_addr().unwrap().port();
        drop(dead_listener);

        let live_addr = spawn_mock_backend().await;

        let mut config = create_test_config();
        config.servers = vec![
            crate::config::Server::builder(
                "127.0.0.1",
                crate::types::Port::try_new(dead_port).unwrap(),
            )
            .name("dead-tier0")
            .max_connections(crate::types::MaxConnections::try_new(1).unwrap())
            .tier(0)
            .build()
            .unwrap(),
            crate::config::Server::builder(
                "127.0.0.1",
                crate::types::Port::try_new(live_addr.port()).unwrap(),
            )
            .name("live-tier1")
            .max_connections(crate::types::MaxConnections::try_new(1).unwrap())
            .tier(1)
            .build()
            .unwrap(),
        ];
        let proxy = NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_fut = TcpStream::connect(listener.local_addr().unwrap());
        let (client_stream, accept_res) = tokio::join!(client_fut, listener.accept());
        let _client_stream = client_stream.unwrap();
        let (server_stream, client_addr) = accept_res.unwrap();

        let (backend_id, _reservation, conn_guard) = proxy
            .acquire_stateful_connection(&mut server_stream.into(), client_addr.into())
            .await
            .expect("should fall back to live tier-1 backend");
        assert_eq!(backend_id, crate::types::BackendId::from_index(1));
        conn_guard.fail_client();
    }

    #[test]
    fn test_log_session_outcome_structured_and_disconnect_silent() {
        let config = create_test_config();
        let backend_name = config.servers[0].name.to_string();
        let proxy = Arc::new(NntpProxy::new_sync(config, RoutingMode::Stateful).unwrap());
        let client_addr =
            ClientAddress::from("127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap());
        let session = proxy.create_session(client_addr, None);
        let session_id = NntpProxy::generate_session_id(&session);

        let log_buffer = crate::tui::LogBuffer::new();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(crate::tui::LogMakeWriter::new(log_buffer.clone()))
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            proxy.log_session_outcome(
                &Err(SessionError::ClientDisconnect(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "peer reset",
                ))),
                client_addr,
                &session_id,
                &session,
                Some(crate::types::BackendId::from_index(0)),
            );
            assert!(
                log_buffer.all_lines().is_empty(),
                "client disconnect must stay silent at warn/error"
            );

            proxy.log_session_outcome(
                &Err(SessionError::Backend(anyhow::anyhow!("upstream boom"))),
                client_addr,
                &session_id,
                &session,
                Some(crate::types::BackendId::from_index(0)),
            );
        });

        let entries = log_buffer.all_lines();
        assert_eq!(entries.len(), 1);
        let msg = &entries[0];
        assert!(msg.contains(&format!("session_id={session_id}")), "{msg}");
        assert!(msg.contains(&format!("backend={backend_name}")), "{msg}");
        assert!(msg.contains("upstream boom"), "{msg}");
    }

    #[test]
    fn create_session_threads_configured_routing_timeouts() {
        let mut config = create_test_config();
        config.routing.article_lookup_timeout = Duration::from_secs(45);
        config.routing.pipeline_write_idle_timeout = Duration::from_secs(12);
        let proxy = NntpProxy::new_sync(config, RoutingMode::PerCommand).unwrap();
        let addr = ClientAddress::from("127.0.0.1:19410".parse::<std::net::SocketAddr>().unwrap());
        let session = proxy.create_session(addr, Some(proxy.router.clone()));
        assert_eq!(session.article_lookup_timeout(), Duration::from_secs(45));
        assert_eq!(
            session.pipeline_write_idle_timeout(),
            Duration::from_secs(12)
        );
    }
}
