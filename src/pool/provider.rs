//! Connection pool provider implementation
//!
//! This module contains the `DeadpoolConnectionProvider` which manages a pool of
//! NNTP connections using the deadpool library. It provides:
//! - Connection pooling with configurable size
//! - Automatic connection recycling
//! - Periodic health checks for idle connections
//! - Graceful shutdown with QUIT commands

use super::connection_trait::ConnectionProvider;
use super::deadpool_connection::{Pool, PooledConnection, TcpManager, TcpManagerOptions};
use super::health_check::{HealthCheckMetrics, check_date_response};
use crate::pool::PoolStatus;
use crate::tls::TlsConfig;
use anyhow::Result;
use deadpool::managed;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Notify, broadcast, watch};
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatMissingPolicy {
    Disabled,
    Probe,
}

impl StatMissingPolicy {
    const fn from_enabled(enabled: bool) -> Self {
        if enabled { Self::Probe } else { Self::Disabled }
    }

    const fn is_enabled(self) -> bool {
        matches!(self, Self::Probe)
    }
}

impl From<bool> for StatMissingPolicy {
    fn from(enabled: bool) -> Self {
        Self::from_enabled(enabled)
    }
}

/// Policy controlling whether a checkout may borrow an idle stateful socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutPolicy {
    /// Only check out unowned connections from deadpool.
    Standard,
    /// Allow borrowing an idle stateful socket when deadpool is saturated.
    AllowIdleStatefulBorrow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReclaimError {
    Retired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatefulExitDisposition {
    RetireClient,
    RetireBackend,
}

#[derive(Debug, Clone, Copy)]
enum LoanSlotPhase {
    Active,
    Available,
    Borrowed { owner_waiting: bool },
    Retired,
    OwnerExitedWhileBorrowed,
}

#[derive(Debug)]
struct LoanSlotInner {
    phase: LoanSlotPhase,
    conn: Option<PooledConnection>,
}

#[derive(Debug)]
pub(crate) struct StatefulLoanSlot {
    state: std::sync::Mutex<LoanSlotInner>,
    in_queue: AtomicBool,
    watch_tx: watch::Sender<u64>,
}

impl StatefulLoanSlot {
    pub(crate) fn new_active() -> Self {
        let (watch_tx, _rx) = watch::channel(0u64);
        Self {
            state: std::sync::Mutex::new(LoanSlotInner {
                phase: LoanSlotPhase::Active,
                conn: None,
            }),
            in_queue: AtomicBool::new(false),
            watch_tx,
        }
    }

    fn notify_watchers(&self) {
        self.watch_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    pub(crate) fn park(
        self: &Arc<Self>,
        conn: PooledConnection,
        provider: &DeadpoolConnectionProvider,
    ) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match state.phase {
                LoanSlotPhase::Active => {
                    state.phase = LoanSlotPhase::Available;
                    state.conn = Some(conn);
                    provider.enqueue_stateful_loan(self);
                }
                _ => unreachable!("stateful slot must be Active before parking"),
            }
        }
        provider.notify_stateful_borrower();
    }

    fn try_take_for_borrow(&self) -> Option<PooledConnection> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.phase {
            LoanSlotPhase::Available => {
                let conn = state
                    .conn
                    .take()
                    .expect("Available slot must hold a connection");
                state.phase = LoanSlotPhase::Borrowed {
                    owner_waiting: false,
                };
                Some(conn)
            }
            _ => None,
        }
    }

    pub(crate) fn return_borrowed(
        self: &Arc<Self>,
        conn: PooledConnection,
        provider: &DeadpoolConnectionProvider,
    ) {
        enum ReturnAction {
            None,
            NotifyBorrower,
            RetireDetached,
        }

        let (action, detached_conn) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match state.phase {
                LoanSlotPhase::Borrowed { owner_waiting } => {
                    state.phase = LoanSlotPhase::Available;
                    state.conn = Some(conn);
                    self.notify_watchers();
                    let action = if owner_waiting {
                        ReturnAction::None
                    } else {
                        provider.enqueue_stateful_loan(self);
                        ReturnAction::NotifyBorrower
                    };
                    (action, None)
                }
                LoanSlotPhase::OwnerExitedWhileBorrowed => {
                    state.phase = LoanSlotPhase::Retired;
                    provider.remove_stateful_loan_slot(self);
                    self.notify_watchers();
                    (ReturnAction::RetireDetached, Some(conn))
                }
                _ => unreachable!("borrowed connection returned from non-borrowed slot"),
            }
        };

        match action {
            ReturnAction::None => {}
            ReturnAction::NotifyBorrower => provider.notify_stateful_borrower(),
            ReturnAction::RetireDetached => {
                if let Some(conn) = detached_conn {
                    provider.remove_without_cooldown(conn);
                }
            }
        }
    }

    pub(crate) fn retire_borrowed(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.phase = LoanSlotPhase::Retired;
        state.conn = None;
        self.notify_watchers();
    }

    fn retire_during_borrow_check(
        &self,
        conn: PooledConnection,
        provider: &DeadpoolConnectionProvider,
    ) {
        let owner_exited = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let exited = matches!(state.phase, LoanSlotPhase::OwnerExitedWhileBorrowed);
            state.phase = LoanSlotPhase::Retired;
            state.conn = None;
            self.notify_watchers();
            exited
        };
        if owner_exited {
            provider.remove_without_cooldown(conn);
        } else {
            provider.remove_with_cooldown(conn);
        }
    }

    fn check_parked_liveness(
        self: &Arc<Self>,
        provider: &DeadpoolConnectionProvider,
    ) -> LoanSlotPhase {
        let (phase, dead_conn) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let LoanSlotPhase::Available = state.phase {
                let live = state
                    .conn
                    .as_mut()
                    .is_some_and(|conn| crate::pool::health_check::check_tcp_alive(conn).is_ok());
                if !live {
                    let conn = state.conn.take();
                    state.phase = LoanSlotPhase::Retired;
                    provider.remove_stateful_loan_slot(self);
                    self.notify_watchers();
                    (LoanSlotPhase::Retired, conn)
                } else {
                    (LoanSlotPhase::Available, None)
                }
            } else {
                (state.phase, None)
            }
        };
        if let Some(conn) = dead_conn {
            provider.remove_with_cooldown(conn);
        }
        phase
    }

    pub(crate) async fn wait_for_retirement(
        self: &Arc<Self>,
        provider: &DeadpoolConnectionProvider,
    ) {
        const IDLE_LIVENESS_POLL_INTERVAL: std::time::Duration =
            std::time::Duration::from_millis(250);

        let mut rx = self.watch_tx.subscribe();
        loop {
            // Mark the current watch sequence as seen before inspecting state.phase
            // so transitions happening after check_parked_liveness releases the
            // mutex advance watch_tx past rx and wake rx.changed().
            let _ = rx.borrow_and_update();
            let phase = self.check_parked_liveness(provider);
            match phase {
                LoanSlotPhase::Retired => return,
                LoanSlotPhase::Available => {
                    tokio::select! {
                        changed = rx.changed() => {
                            if changed.is_err() {
                                return;
                            }
                        }
                        () = tokio::time::sleep(IDLE_LIVENESS_POLL_INTERVAL) => {}
                    }
                }
                _ => {
                    if rx.changed().await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    pub(crate) async fn reclaim(
        self: &Arc<Self>,
        provider: &DeadpoolConnectionProvider,
    ) -> Result<PooledConnection, ReclaimError> {
        struct OwnerWaitingResetGuard<'a> {
            slot: &'a Arc<StatefulLoanSlot>,
            provider: &'a DeadpoolConnectionProvider,
            active: bool,
        }

        impl Drop for OwnerWaitingResetGuard<'_> {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                let should_notify = {
                    let mut state = self.slot.state.lock().unwrap_or_else(|e| e.into_inner());
                    match &mut state.phase {
                        LoanSlotPhase::Borrowed { owner_waiting } => {
                            *owner_waiting = false;
                            false
                        }
                        LoanSlotPhase::Available => {
                            self.provider.enqueue_stateful_loan(self.slot);
                            true
                        }
                        LoanSlotPhase::Active
                        | LoanSlotPhase::Retired
                        | LoanSlotPhase::OwnerExitedWhileBorrowed => false,
                    }
                };
                if should_notify {
                    self.provider.notify_stateful_borrower();
                }
            }
        }

        let mut rx = self.watch_tx.subscribe();
        let mut guard = OwnerWaitingResetGuard {
            slot: self,
            provider,
            active: true,
        };
        loop {
            let mut wait_conn: Option<PooledConnection> = None;
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                match state.phase {
                    LoanSlotPhase::Available => {
                        let conn = state
                            .conn
                            .take()
                            .expect("Available slot must hold a connection");
                        state.phase = LoanSlotPhase::Active;
                        provider.remove_stateful_loan_slot(self);
                        guard.active = false;
                        wait_conn = Some(conn);
                    }
                    LoanSlotPhase::Retired => {
                        provider.remove_stateful_loan_slot(self);
                        guard.active = false;
                        return Err(ReclaimError::Retired);
                    }
                    LoanSlotPhase::Borrowed { .. } => {
                        state.phase = LoanSlotPhase::Borrowed {
                            owner_waiting: true,
                        };
                        let _ = rx.borrow_and_update();
                    }
                    _ => unreachable!("invalid slot state during owner reclaim"),
                }
            }
            if let Some(mut conn) = wait_conn {
                return match crate::pool::health_check::check_tcp_alive(&mut conn) {
                    Ok(()) => Ok(conn),
                    Err(err) => {
                        debug!(
                            pool = %provider.name,
                            error = %err,
                            "Parked stateful connection failed reclaim liveness check; retiring"
                        );
                        {
                            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                            state.phase = LoanSlotPhase::Retired;
                            self.notify_watchers();
                        }
                        provider.remove_with_cooldown(conn);
                        Err(ReclaimError::Retired)
                    }
                };
            }
            if rx.changed().await.is_err() {
                guard.active = false;
                return Err(ReclaimError::Retired);
            }
        }
    }

    pub(crate) fn release_on_owner_exit(
        self: &Arc<Self>,
        provider: &DeadpoolConnectionProvider,
        disposition: StatefulExitDisposition,
    ) {
        let parked_conn = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            provider.remove_stateful_loan_slot(self);
            match state.phase {
                LoanSlotPhase::Available => {
                    state.phase = LoanSlotPhase::Retired;
                    state.conn.take()
                }
                LoanSlotPhase::Borrowed { .. } | LoanSlotPhase::OwnerExitedWhileBorrowed => {
                    state.phase = LoanSlotPhase::OwnerExitedWhileBorrowed;
                    None
                }
                LoanSlotPhase::Active | LoanSlotPhase::Retired => {
                    state.phase = LoanSlotPhase::Retired;
                    None
                }
            }
        };
        if let Some(conn) = parked_conn {
            match disposition {
                StatefulExitDisposition::RetireClient => provider.remove_without_cooldown(conn),
                StatefulExitDisposition::RetireBackend => provider.remove_with_cooldown(conn),
            }
        }
    }
}

#[derive(Debug, Default)]
struct StatefulLoanRegistry {
    available: std::sync::Mutex<VecDeque<Arc<StatefulLoanSlot>>>,
    borrower_notify: Notify,
}

impl StatefulLoanRegistry {
    fn enqueue(&self, slot: &Arc<StatefulLoanSlot>) {
        let mut queue = self.available.lock().unwrap_or_else(|e| e.into_inner());
        if !slot.in_queue.load(Ordering::Relaxed) {
            slot.in_queue.store(true, Ordering::Relaxed);
            queue.push_back(Arc::clone(slot));
        }
    }

    fn notify_borrower(&self) {
        self.borrower_notify.notify_one();
    }

    fn pop_available(&self) -> Option<Arc<StatefulLoanSlot>> {
        let mut queue = self.available.lock().unwrap_or_else(|e| e.into_inner());
        let slot = queue.pop_front()?;
        slot.in_queue.store(false, Ordering::Relaxed);
        Some(slot)
    }

    fn remove(&self, slot: &Arc<StatefulLoanSlot>) {
        let mut queue = self.available.lock().unwrap_or_else(|e| e.into_inner());
        if slot.in_queue.load(Ordering::Relaxed) {
            queue.retain(|entry| !Arc::ptr_eq(entry, slot));
            slot.in_queue.store(false, Ordering::Relaxed);
        }
    }
}

/// Connection provider using deadpool for connection pooling
#[derive(Debug, Clone)]
pub struct DeadpoolConnectionProvider {
    pool: Pool,
    name: Arc<str>,
    stat_missing: StatMissingPolicy,
    /// Shutdown signal sender for background health check task.
    /// Stored to keep the channel alive - when dropped, the background task will terminate.
    /// Used by `shutdown()` method to gracefully stop health checks.
    shutdown_tx: Option<broadcast::Sender<()>>,
    /// Metrics for health check operations (lock-free)
    pub health_check_metrics: Arc<HealthCheckMetrics>,
    /// Original max pool size (before any cooldown reductions)
    original_max_size: usize,
    /// Number of active cooldown timers reducing pool size
    active_cooldowns: Arc<std::sync::atomic::AtomicUsize>,
    /// Connection replacement cooldown duration (None = disabled)
    replacement_cooldown: Option<std::time::Duration>,
    /// Set once process shutdown begins so teardown doesn't look like backend damage.
    is_shutting_down: Arc<std::sync::atomic::AtomicBool>,
    /// Registry of idle stateful sockets available to cursor-preserving pooled callers.
    stateful_loans: Arc<StatefulLoanRegistry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeadpoolStatusCounts {
    pub available: usize,
    pub size: usize,
    pub max_size: usize,
    pub waiting: usize,
}

/// Builder for constructing `DeadpoolConnectionProvider` instances
///
/// Provides a fluent API for creating connection providers with optional TLS configuration.
///
/// # Examples
///
/// ```no_run
/// use nntp_proxy::pool::DeadpoolConnectionProvider;
/// use nntp_proxy::tls::TlsConfig;
///
/// // Basic provider without TLS
/// let provider = DeadpoolConnectionProvider::builder("news.example.com", 119)
///     .name("Example Server")
///     .max_connections(10)
///     .build()
///     .unwrap();
///
/// // Provider with TLS and authentication
/// let tls_config = TlsConfig::builder()
///     .enabled(true)
///     .verify_cert(true)
///     .build();
///
/// let provider = DeadpoolConnectionProvider::builder("secure.example.com", 563)
///     .name("Secure Server")
///     .max_connections(20)
///     .username("user")
///     .password("pass")
///     .tls_config(tls_config)
///     .build()
///     .unwrap();
/// ```
pub struct Builder {
    host: String,
    port: u16,
    name: Option<String>,
    max_size: usize,
    stat_missing: StatMissingPolicy,
    username: Option<String>,
    password: Option<String>,
    tls_config: Option<TlsConfig>,
}

impl Builder {
    /// Create a new builder with required connection parameters
    ///
    /// # Arguments
    /// * `host` - Backend server hostname or IP address
    /// * `port` - Backend server port number
    #[must_use]
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
            name: None,
            max_size: 10, // Default max connections
            stat_missing: StatMissingPolicy::Disabled,
            username: None,
            password: None,
            tls_config: None,
        }
    }

    /// Set a friendly name for logging (defaults to "host:port")
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Set the maximum number of concurrent connections in the pool
    #[must_use]
    pub const fn max_connections(mut self, max_size: usize) -> Self {
        self.max_size = max_size;
        self
    }

    /// Enable/disable `STAT` pre-probing on article-missing retries.
    #[must_use]
    pub const fn stat_missing(mut self, stat_missing: bool) -> Self {
        self.stat_missing = StatMissingPolicy::from_enabled(stat_missing);
        self
    }

    /// Set authentication username
    #[must_use]
    pub fn username(mut self, username: impl Into<String>) -> Self {
        self.username = Some(username.into());
        self
    }

    /// Set authentication password
    #[must_use]
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }

    /// Configure TLS settings for secure connections
    #[must_use]
    pub fn tls_config(mut self, config: TlsConfig) -> Self {
        self.tls_config = Some(config);
        self
    }

    /// Build the connection provider
    ///
    /// # Errors
    ///
    /// Returns an error if TLS initialization fails when TLS is enabled
    pub fn build(self) -> Result<DeadpoolConnectionProvider> {
        let name = self
            .name
            .unwrap_or_else(|| format!("{}:{}", self.host, self.port));

        let manager = TcpManager::new(
            self.host,
            self.port,
            name.clone(),
            TcpManagerOptions {
                username: self.username,
                password: self.password,
                tls_config: self.tls_config,
                ..TcpManagerOptions::default()
            },
        )?;

        Ok(DeadpoolConnectionProvider::from_manager(
            manager,
            name,
            self.max_size,
            self.stat_missing,
        ))
    }
}

impl DeadpoolConnectionProvider {
    /// Create a builder for constructing a connection provider
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use nntp_proxy::pool::DeadpoolConnectionProvider;
    ///
    /// let provider = DeadpoolConnectionProvider::builder("news.example.com", 119)
    ///     .name("Example")
    ///     .max_connections(15)
    ///     .build()
    ///     .unwrap();
    /// ```
    #[must_use]
    pub fn builder(host: impl Into<String>, port: u16) -> Builder {
        Builder::new(host, port)
    }

    /// Create a simple connection provider with defaults
    ///
    /// Useful for testing and simple use cases. Uses 10 connections, no auth.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use nntp_proxy::pool::DeadpoolConnectionProvider;
    ///
    /// let provider = DeadpoolConnectionProvider::simple("news.example.com", 119)?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    ///
    /// # Errors
    /// Returns any validation or pool-construction error from the builder.
    pub fn simple(host: impl Into<String>, port: u16) -> Result<Self> {
        Self::builder(host, port).build()
    }

    /// Create a connection provider with authentication
    ///
    /// Convenience constructor for the common case of username/password auth.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use nntp_proxy::pool::DeadpoolConnectionProvider;
    ///
    /// let provider = DeadpoolConnectionProvider::with_auth(
    ///     "news.example.com",
    ///     119,
    ///     "myuser",
    ///     "mypass",
    /// )?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    ///
    /// # Errors
    /// Returns any validation or pool-construction error from the builder.
    pub fn with_auth(
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self> {
        Self::builder(host, port)
            .username(username)
            .password(password)
            .build()
    }

    /// Create a TLS-enabled connection provider
    ///
    /// Uses default TLS settings (verify certificates, system CA store).
    /// For NNTPS (port 563) or STARTTLS.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use nntp_proxy::pool::DeadpoolConnectionProvider;
    ///
    /// let provider = DeadpoolConnectionProvider::with_tls("news.example.com", 563)?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    ///
    /// # Errors
    /// Returns any TLS initialization, validation, or pool-construction error.
    pub fn with_tls(host: impl Into<String>, port: u16) -> Result<Self> {
        Self::builder(host, port)
            .tls_config(TlsConfig::default())
            .build()
    }

    /// Create a TLS-enabled connection provider with authentication
    ///
    /// Combines TLS with username/password auth - the most common setup
    /// for commercial Usenet providers.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use nntp_proxy::pool::DeadpoolConnectionProvider;
    ///
    /// let provider = DeadpoolConnectionProvider::with_tls_auth(
    ///     "news.example.com",
    ///     563,
    ///     "myuser",
    ///     "mypass",
    /// )?;
    /// # Ok::<(), anyhow::Error>(())
    /// ```
    ///
    /// # Errors
    /// Returns any TLS initialization, validation, or pool-construction error.
    pub fn with_tls_auth(
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self> {
        Self::builder(host, port)
            .username(username)
            .password(password)
            .tls_config(TlsConfig::default())
            .build()
    }

    /// Create a new connection provider (plain TCP, no TLS)
    ///
    /// For TLS support, use `new_with_tls()` or the builder API.
    #[must_use]
    ///
    /// # Panics
    /// Panics only if plain `TcpManager` construction unexpectedly becomes
    /// fallible or deadpool rejects the requested pool size.
    pub fn new(
        host: String,
        port: u16,
        name: String,
        max_size: usize,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        // Plain TCP (no TLS) cannot fail during TcpManager construction
        Self::from_manager(
            TcpManager::new(
                host,
                port,
                name.clone(),
                TcpManagerOptions {
                    username,
                    password,
                    ..TcpManagerOptions::default()
                },
            )
            .expect("Plain TCP TcpManager creation cannot fail"),
            name,
            max_size,
            StatMissingPolicy::Disabled,
        )
    }

    /// Create a new connection provider with TLS support
    ///
    /// # Errors
    /// Returns any TLS initialization or provider-construction error.
    pub fn new_with_tls(
        host: String,
        port: u16,
        name: String,
        max_size: usize,
        username: Option<String>,
        password: Option<String>,
        tls_config: TlsConfig,
    ) -> Result<Self> {
        let manager = TcpManager::new(
            host,
            port,
            name.clone(),
            TcpManagerOptions {
                username,
                password,
                tls_config: Some(tls_config),
                ..TcpManagerOptions::default()
            },
        )?;
        Ok(Self::from_manager(
            manager,
            name,
            max_size,
            StatMissingPolicy::Disabled,
        ))
    }

    /// Construct a provider from a pre-built `TcpManager`
    fn from_manager(
        manager: TcpManager,
        name: String,
        max_size: usize,
        stat_missing: StatMissingPolicy,
    ) -> Self {
        let pool = super::deadpool_connection::configured_pool(manager, max_size);

        Self {
            pool,
            name: Arc::from(name),
            stat_missing,
            shutdown_tx: None,
            health_check_metrics: Arc::new(HealthCheckMetrics::new()),
            original_max_size: max_size,
            active_cooldowns: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            replacement_cooldown: None, // Default: no cooldown
            is_shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stateful_loans: Arc::new(StatefulLoanRegistry::default()),
        }
    }

    /// Create a connection provider from a server configuration
    ///
    /// This avoids unnecessary cloning of individual fields.
    ///
    /// # Errors
    /// Returns any TLS initialization or manager-construction error implied by
    /// the server configuration.
    ///
    /// # Panics
    /// Panics only if deadpool rejects the validated pool size.
    pub fn from_server_config(
        server: &crate::config::Server,
        recv_buffer_size: usize,
        send_buffer_size: usize,
    ) -> Result<Self> {
        let tls_builder = TlsConfig::builder()
            .enabled(server.use_tls)
            .verify_cert(server.tls_verify_cert);

        // Use functional approach to conditionally add cert_path
        let tls_builder = server
            .tls_cert_path
            .as_ref()
            .map(|cert_path| tls_builder.clone().cert_path(cert_path.as_str()))
            .unwrap_or(tls_builder);

        let tls_config = tls_builder.build();

        let manager = TcpManager::new(
            server.host.to_string(),
            server.port.get(),
            server.name.to_string(),
            TcpManagerOptions {
                username: server.username.clone(),
                password: server.password.clone(),
                tls_config: Some(tls_config),
                recv_buffer_size,
                send_buffer_size,
                compress: server.compress,
                compress_level: server.compress_level,
                ..TcpManagerOptions::default()
            },
        )?;
        let max_size = server.max_connections.get();
        let pool = super::deadpool_connection::configured_pool(manager, max_size);

        let keepalive_interval = server.connection_keepalive;

        // Create metrics and shutdown channel if keepalive is enabled
        let metrics = Arc::new(HealthCheckMetrics::new());
        let shutdown_tx = keepalive_interval.map_or_else(
            || None,
            |interval| {
                let (tx, rx) = broadcast::channel(1);

                // Spawn background health check task
                let pool_clone = pool.clone();
                let name_clone = server.name.to_string();
                let metrics_clone = metrics.clone();
                tokio::spawn(async move {
                    Self::run_periodic_health_checks(
                        pool_clone,
                        name_clone,
                        interval,
                        rx,
                        metrics_clone,
                    )
                    .await;
                });

                Some(tx)
            },
        );

        Ok(Self {
            pool,
            name: Arc::from(server.name.to_string()),
            stat_missing: server.stat_missing_enabled().into(),
            shutdown_tx,
            health_check_metrics: metrics,
            original_max_size: max_size,
            active_cooldowns: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            replacement_cooldown: server.replacement_cooldown,
            is_shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stateful_loans: Arc::new(StatefulLoanRegistry::default()),
        })
    }

    /// Get a connection from the pool (automatically returned when dropped)
    ///
    /// # Errors
    /// Returns [`crate::connection_error::ConnectionError`] if deadpool cannot
    /// provide a healthy backend connection.
    pub(in crate::pool) async fn get_pooled_connection(
        &self,
    ) -> Result<PooledConnection, crate::connection_error::ConnectionError> {
        use crate::connection_error::ConnectionError;

        // Deadpool's wait timer ends when a slot is taken, and its create
        // timer starts then. A checkout that never takes a slot is an empty
        // pool. A setup that starts after the wait, including one that takes
        // the slot as the wait timer elapses, keeps the setup timeout.
        let err = match self.pool.get().await {
            Ok(connection) => {
                let status = self.pool.status();
                if status.available == 0 && status.size >= status.max_size {
                    self.stateful_loans.borrower_notify.notify_waiters();
                }
                return Ok(connection);
            }
            Err(error) => match error {
                deadpool::managed::PoolError::Backend(conn_err) => conn_err,
                deadpool::managed::PoolError::Timeout(managed::TimeoutType::Wait) => {
                    ConnectionError::PoolExhausted {
                        backend: self.name.to_string(),
                        max_size: self.pool.status().max_size,
                    }
                }
                deadpool::managed::PoolError::Timeout(
                    managed::TimeoutType::Create | managed::TimeoutType::Recycle,
                ) => ConnectionError::IoError(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("Backend '{}' connection setup timed out", self.name),
                )),
                deadpool::managed::PoolError::Closed => ConnectionError::PoolClosed {
                    backend: self.name.to_string(),
                },
                deadpool::managed::PoolError::NoRuntimeSpecified => {
                    ConnectionError::IoError(std::io::Error::other(format!(
                        "Backend '{}' pool has no async runtime",
                        self.name
                    )))
                }
                deadpool::managed::PoolError::PostCreateHook(hook) => match hook {
                    deadpool::managed::HookError::Backend(conn_err) => conn_err,
                    deadpool::managed::HookError::Message(message) => {
                        ConnectionError::IoError(std::io::Error::other(message.to_string()))
                    }
                },
            },
        };
        let status = self.pool.status();
        warn!(
            pool = %self.name,
            max_size = status.max_size,
            available = status.available,
            current_size = status.size,
            waiting = status.waiting,
            error = %err,
            "Connection acquisition failed"
        );
        Err(err)
    }

    /// Checkout a pooled connection in the idle state.
    ///
    /// Callers outside `crate::pool` should use this entrypoint instead of accessing
    /// raw pooled objects directly.
    ///
    /// # Errors
    /// Returns [`crate::connection_error::ConnectionError`] when no healthy backend
    /// connection can be acquired.
    pub async fn checkout_connection_guard(
        &self,
    ) -> Result<
        crate::pool::connection_guard::IdleConnection,
        crate::connection_error::ConnectionError,
    > {
        self.checkout_connection_guard_with_policy(CheckoutPolicy::Standard)
            .await
    }

    /// Checkout a pooled connection for a specific parsed NNTP request.
    ///
    /// Cursor-preserving requests may borrow an idle stateful socket when the
    /// pool has no idle unowned connection available at capacity.
    ///
    /// # Errors
    /// Returns [`crate::connection_error::ConnectionError`] when no healthy backend
    /// connection can be acquired.
    pub async fn checkout_connection_guard_for_request(
        &self,
        request: &crate::protocol::RequestContext,
    ) -> Result<
        crate::pool::connection_guard::IdleConnection,
        crate::connection_error::ConnectionError,
    > {
        let policy = if request.is_cursor_preserving_pooled() {
            CheckoutPolicy::AllowIdleStatefulBorrow
        } else {
            CheckoutPolicy::Standard
        };
        self.checkout_connection_guard_with_policy(policy).await
    }

    async fn checkout_connection_guard_with_policy(
        &self,
        policy: CheckoutPolicy,
    ) -> Result<
        crate::pool::connection_guard::IdleConnection,
        crate::connection_error::ConnectionError,
    > {
        match policy {
            CheckoutPolicy::Standard => {
                let conn = self.get_pooled_connection().await?;
                Ok(crate::pool::connection_guard::IdleConnection::new(
                    conn,
                    self.clone(),
                ))
            }
            CheckoutPolicy::AllowIdleStatefulBorrow => {
                if self.can_borrow_parked_stateful(self.pool.status())
                    && let Some(borrowed) = self.try_borrow_stateful_connection()
                {
                    return Ok(borrowed);
                }

                let pooled_fut = self.get_pooled_connection();
                let borrow_fut = self.wait_and_borrow_stateful_connection();
                tokio::pin!(pooled_fut);
                tokio::pin!(borrow_fut);
                tokio::select! {
                    biased;
                    res = &mut pooled_fut => res.map(|conn| {
                        crate::pool::connection_guard::IdleConnection::new(conn, self.clone())
                    }),
                    borrowed = &mut borrow_fut => Ok(borrowed),
                }
            }
        }
    }

    pub(super) fn enqueue_stateful_loan(&self, slot: &Arc<StatefulLoanSlot>) {
        self.stateful_loans.enqueue(slot);
    }

    pub(super) fn notify_stateful_borrower(&self) {
        self.stateful_loans.notify_borrower();
    }

    pub(super) fn remove_stateful_loan_slot(&self, slot: &Arc<StatefulLoanSlot>) {
        self.stateful_loans.remove(slot);
    }

    fn can_borrow_parked_stateful(&self, status: managed::Status) -> bool {
        !self.pool.is_closed()
            && !self.is_shutting_down.load(Ordering::Acquire)
            && status.available == 0
            && status.size >= status.max_size
    }

    fn try_borrow_stateful_connection(
        &self,
    ) -> Option<crate::pool::connection_guard::IdleConnection> {
        loop {
            let slot = self.stateful_loans.pop_available()?;
            let Some(mut conn) = slot.try_take_for_borrow() else {
                continue;
            };
            match crate::pool::health_check::check_tcp_alive(&mut conn) {
                Ok(()) => {
                    return Some(
                        crate::pool::connection_guard::IdleConnection::new_borrowed_stateful(
                            conn,
                            self.clone(),
                            slot,
                        ),
                    );
                }
                Err(err) => {
                    debug!(
                        pool = %self.name,
                        error = %err,
                        "Parked stateful connection failed pre-borrow liveness check; retiring"
                    );
                    slot.retire_during_borrow_check(conn, self);
                    if !self.can_borrow_parked_stateful(self.pool.status()) {
                        return None;
                    }
                }
            }
        }
    }

    async fn wait_and_borrow_stateful_connection(
        &self,
    ) -> crate::pool::connection_guard::IdleConnection {
        loop {
            let notified = self.stateful_loans.borrower_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if self.can_borrow_parked_stateful(self.pool.status())
                && let Some(conn) = self.try_borrow_stateful_connection()
            {
                return conn;
            }

            notified.await;
        }
    }

    #[must_use]
    pub const fn stat_missing_enabled(&self) -> bool {
        self.stat_missing.is_enabled()
    }

    /// Clear all idle connections from the pool
    ///
    /// This drops all idle connections by resizing the pool to 0 and back.
    /// Active (checked-out) connections are not affected - they will be discarded
    /// when returned instead of being recycled.
    ///
    /// Use this to clear potentially stale connections after an idle period.
    pub fn clear_idle_connections(&self) {
        let available = self.pool.status().available;

        if available > 0 {
            debug!(
                pool = %self.name,
                available = available,
                "Clearing idle connections from pool"
            );

            // Calculate target max based on original size minus active cooldowns
            let cooldowns = self.active_cooldowns.load(Ordering::Acquire);
            let target_max = self.original_max_size.saturating_sub(cooldowns).max(1);

            // Resize to 0 drops all idle connections
            self.pool.resize(0);
            // Resize back to target allows new connections
            self.pool.resize(target_max);
        }
    }

    /// Remove a connection without temporarily reducing pool size.
    ///
    /// Use this when the connection cannot be safely returned to the pool, but
    /// the backend did not fail. For example, a client disconnect can leave
    /// unread backend response bytes in flight, making the socket dirty without
    /// implying that replacement connections should be throttled.
    pub(super) fn remove_without_cooldown(&self, conn: PooledConnection) {
        shutdown_and_drop(conn);
    }

    /// Remove a broken connection and temporarily reduce pool size.
    ///
    /// Gives the backend time to release the old connection's slot before
    /// deadpool creates a replacement. Prevents connection count from
    /// exceeding the backend's limit during high churn.
    ///
    /// If `replacement_cooldown` is None or `Duration::ZERO` (disabled), immediately drops
    /// the connection without cooldown (behaves like normal pool removal).
    ///
    /// CRITICAL: When cooldown is active, we resize the pool BEFORE dropping the
    /// connection. Otherwise, between `drop(conn)` and `pool.resize()`, any waiter
    /// calling `pool.get()` sees `size < max_size` and immediately creates a
    /// replacement — defeating the cooldown entirely.
    ///
    /// The ordering invariant is enforced at compile time: `conn` is moved into
    /// either [`shutdown_and_drop`] or [`resize_then_drop`], so the caller cannot
    /// accidentally `drop(conn)` before `pool.resize()`. Any attempt to reorder
    /// would be a use-after-move error.
    pub(super) fn remove_with_cooldown(&self, conn: PooledConnection) {
        if self.is_shutting_down.load(Ordering::Acquire) {
            shutdown_and_drop(conn);
            return;
        }

        // If cooldown is disabled (None or zero duration), just shut down and drop
        let Some(cooldown) = self.replacement_cooldown.filter(|d| !d.is_zero()) else {
            shutdown_and_drop(conn);
            return;
        };

        // Cap cooldowns to prevent pool collapse: never reduce below half original size.
        // If >50% of connections fail simultaneously, it's a systemic backend issue
        // (restart, network partition). Continuing to reduce would starve all clients.
        // Better to keep half the pool and let failed connections return errors.
        let max_reduction = self.original_max_size / 2;
        let current = self.active_cooldowns.load(Ordering::Acquire);
        if current >= max_reduction {
            // Already at max reduction — just shut down and drop without further cooldown
            shutdown_and_drop(conn);
            return;
        }

        // Reduce pool max, THEN drop. `conn` is moved into `resize_then_drop`,
        // making it a compile error to drop conn before resize.
        let cooldowns = self.active_cooldowns.fetch_add(1, Ordering::AcqRel) + 1;
        let new_max = self.original_max_size.saturating_sub(cooldowns).max(1);
        resize_then_drop(&self.pool, conn, new_max);

        warn!(
            pool = %self.name,
            new_max_size = new_max,
            original_max_size = self.original_max_size,
            active_cooldowns = cooldowns,
            cooldown_secs = cooldown.as_secs(),
            "Connection removed, pool size temporarily reduced"
        );

        // Schedule restoration with Drop guard to ensure fetch_sub runs
        let active_cooldowns = self.active_cooldowns.clone();
        let pool = self.pool.clone();
        let original_max = self.original_max_size;
        let name = self.name.clone();
        tokio::spawn(async move {
            // Drop guard ensures fetch_sub runs even if task is cancelled
            struct CooldownGuard {
                active_cooldowns: Arc<std::sync::atomic::AtomicUsize>,
                pool: Pool,
                original_max: usize,
                name: Arc<str>,
            }
            impl Drop for CooldownGuard {
                fn drop(&mut self) {
                    let remaining = self.active_cooldowns.fetch_sub(1, Ordering::AcqRel) - 1;
                    let restored_max = self.original_max.saturating_sub(remaining);
                    self.pool.resize(restored_max);
                    debug!(
                        pool = %self.name,
                        restored_max_size = restored_max,
                        remaining_cooldowns = remaining,
                        "Connection cooldown expired, pool size restored"
                    );
                }
            }
            let _guard = CooldownGuard {
                active_cooldowns,
                pool,
                original_max,
                name,
            };
            tokio::time::sleep(cooldown).await;
            // _guard drops here, running fetch_sub + resize
        });
    }

    /// Get the maximum pool size
    #[must_use]
    #[inline]
    pub fn max_size(&self) -> usize {
        self.pool.status().max_size
    }

    /// Get the name/identifier of this connection pool
    #[must_use]
    #[inline]
    pub fn name(&self) -> &str {
        self.name.as_ref()
    }

    #[must_use]
    pub fn status_counts(&self) -> DeadpoolStatusCounts {
        let status = self.pool.status();
        DeadpoolStatusCounts {
            available: status.available,
            size: status.size,
            max_size: status.max_size,
            waiting: status.waiting,
        }
    }

    /// Get the backend host this pool connects to
    #[must_use]
    #[inline]
    pub fn host(&self) -> &str {
        &self.pool.manager().host
    }

    /// Get the backend port this pool connects to
    #[must_use]
    #[inline]
    pub fn port(&self) -> u16 {
        self.pool.manager().port
    }

    /// Get a reference to the health check metrics
    #[must_use]
    pub fn health_check_metrics(&self) -> &HealthCheckMetrics {
        &self.health_check_metrics
    }

    /// Gracefully shutdown the periodic health check task
    ///
    /// This sends a shutdown signal to the background health check task.
    /// The task will complete its current cycle and then terminate.
    pub fn shutdown(&self) {
        self.is_shutting_down.store(true, Ordering::Release);
        if let Some(tx) = &self.shutdown_tx {
            let _ = tx.send(());
        }
    }

    /// Run periodic health checks on idle connections
    ///
    /// This task runs in the background checking a limited number of idle connections
    /// each cycle. It can be gracefully shut down via the `shutdown_rx` channel.
    /// Health check metrics are recorded in the provided metrics object.
    async fn run_periodic_health_checks(
        pool: Pool,
        name: String,
        interval: std::time::Duration,
        mut shutdown_rx: broadcast::Receiver<()>,
        metrics: Arc<HealthCheckMetrics>,
    ) {
        use crate::constants::pool::{
            HEALTH_CHECK_POOL_TIMEOUT_MS, MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE,
        };
        use tokio::time::{Duration, sleep};

        info!(
            pool = %name,
            interval_secs = interval.as_secs(),
            "Starting periodic health checks"
        );

        loop {
            tokio::select! {
                () = sleep(interval) => {
                    // Time to run health check
                }
                _ = shutdown_rx.recv() => {
                    info!(pool = %name, "Shutting down periodic health check task");
                    break;
                }
            }

            let status = pool.status();
            if status.available == 0 {
                continue;
            }

            debug!(
                pool = %name,
                available = status.available,
                max_check = MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE,
                "Running health check cycle"
            );

            // Check up to MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE idle connections per cycle
            let check_count =
                std::cmp::min(status.available, MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE);
            let mut checked = 0;
            let mut failed = 0;

            let mut timeouts = managed::Timeouts::new();
            timeouts.wait = Some(Duration::from_millis(HEALTH_CHECK_POOL_TIMEOUT_MS));

            for _ in 0..check_count {
                if let Ok(mut conn_obj) = pool.timeout_get(&timeouts).await {
                    checked += 1;

                    // Perform DATE health check
                    if let Err(e) = check_date_response(&mut *conn_obj).await {
                        failed += 1;
                        warn!(
                            pool = %name,
                            error = %e,
                            "Health check failed, discarding connection"
                        );
                        // Shut down the raw TCP socket so recycle reliably detects it as dead
                        let _ = socket2::SockRef::from(conn_obj.underlying_tcp_stream())
                            .shutdown(std::net::Shutdown::Both);
                    }
                    // Return to pool normally — deadpool drops it before creating a replacement
                    drop(conn_obj);
                } else {
                    break;
                }
            }

            if checked > 0 {
                // Record metrics (lock-free)
                metrics.record_cycle(checked, failed);

                debug!(
                    pool = %name,
                    checked = checked,
                    failed = failed,
                    "Health check cycle complete"
                );
            }
        }

        info!(pool = %name, "Periodic health check task terminated");
    }

    /// Gracefully shutdown the pool
    pub async fn graceful_shutdown(&self) {
        use deadpool::managed::Object;

        self.shutdown();

        let status = self.pool.status();
        info!(
            "Shutting down pool '{}' ({} idle connections)",
            self.name, status.available
        );

        // Send QUIT to idle connections with minimal timeout
        let mut timeouts = managed::Timeouts::new();
        timeouts.wait = Some(crate::constants::timeout::SHUTDOWN_POOL_GET);

        let mut idle_connections = Vec::with_capacity(status.available);
        for _ in 0..status.available {
            if let Ok(conn_obj) = self.pool.timeout_get(&timeouts).await {
                idle_connections.push(Object::take(conn_obj));
            } else {
                break;
            }
        }

        shutdown_connections_concurrently(idle_connections, |mut conn| async move {
            // Timeout the write: a half-closed backend connection can block indefinitely
            let request = crate::protocol::RequestContext::from_verb_args(b"QUIT", b"");
            let _ = tokio::time::timeout(
                crate::constants::timeout::SHUTDOWN_QUIT_WRITE,
                request.send_to(&mut conn),
            )
            .await;
        })
        .await;

        self.pool.close();
    }
}

async fn shutdown_connections_concurrently<T, F, Fut>(connections: Vec<T>, shutdown_one: F)
where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut pending = connections
        .into_iter()
        .map(shutdown_one)
        .collect::<FuturesUnordered<_>>();

    while pending.next().await.is_some() {}
}

/// Resize pool max THEN shut down and drop the connection.
///
/// **This function exists to make the wrong ordering a compile error.**
/// Because `conn` is moved in, the caller cannot `drop(conn)` before `pool.resize()`.
/// Any attempt to reorder operations would produce a use-after-move error.
///
/// The ordering matters: if we dropped first, waiters would see
/// `pool.size < pool.max_size` and immediately create a replacement,
/// defeating the cooldown.
fn resize_then_drop(pool: &Pool, conn: PooledConnection, new_max: usize) {
    pool.resize(new_max);
    shutdown_and_drop(conn);
}

fn shutdown_and_drop(conn: PooledConnection) {
    let _ = socket2::SockRef::from(conn.underlying_tcp_stream()).shutdown(std::net::Shutdown::Both);
    // `Object::drop` returns the object to deadpool. Take it first so a retired
    // socket cannot re-enter the idle pool after its file descriptor is closed.
    drop(deadpool::managed::Object::take(conn));
}

impl ConnectionProvider for DeadpoolConnectionProvider {
    fn status(&self) -> PoolStatus {
        use crate::types::{AvailableConnections, CreatedConnections, MaxPoolSize};
        let status = self.pool.status();
        PoolStatus {
            available: AvailableConnections::new(status.available),
            max_size: MaxPoolSize::new(status.max_size),
            created: CreatedConnections::new(status.size),
        }
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp)] // These tests compare exact derived failure-rate fixtures.
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    fn assert_setup_deadline(
        result: &Result<
            crate::pool::connection_guard::IdleConnection,
            crate::connection_error::ConnectionError,
        >,
    ) {
        assert!(
            matches!(
                result,
                Err(crate::connection_error::ConnectionError::IoError(error))
                    if error.kind() == std::io::ErrorKind::TimedOut
                        && error.to_string().contains("connection setup timed out")
            ),
            "setup did not surface its deadline: {}",
            match result {
                Ok(_) => "checkout returned a connection".to_string(),
                Err(error) => error.to_string(),
            }
        );
    }

    async fn arm_setup_deadline<T>(task: &tokio::task::JoinHandle<T>) {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!task.is_finished(), "setup finished before its deadline");
        tokio::time::advance(
            crate::constants::timeout::CONNECTION + std::time::Duration::from_millis(1),
        )
        .await;
        for _ in 0..16 {
            if task.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            task.is_finished(),
            "setup was not polled through its deadline"
        );
    }

    fn hold_socket(socket: tokio::net::TcpStream) {
        tokio::spawn(async move {
            let _held = socket;
            std::future::pending::<()>().await;
        });
    }

    #[tokio::test]
    async fn closed_pool_is_not_an_empty_pool() {
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", 1)
            .max_connections(1)
            .build()
            .unwrap();
        provider.pool.close();

        let error = provider.get_pooled_connection().await.unwrap_err();
        assert!(
            matches!(
                error,
                crate::connection_error::ConnectionError::PoolClosed { .. }
            ),
            "closed pool was reported as {error}"
        );
    }

    #[tokio::test]
    async fn saturated_pool_acquisition_has_a_deadline() {
        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 1, None);
        let held = provider.get_pooled_connection().await.unwrap();
        tokio::time::pause();
        let result = tokio::time::timeout(
            crate::constants::timeout::CONNECTION * 2,
            provider.get_pooled_connection(),
        )
        .await
        .expect("pool acquisition did not enforce its deadline");
        let error = result.expect_err("a saturated pool must not return a connection");
        assert!(
            matches!(
                error,
                crate::connection_error::ConnectionError::PoolExhausted { max_size: 1, .. }
            ),
            "a wait for the only slot was reported as {error}"
        );
        drop(held);
        tokio::time::resume();
        assert!(provider.get_pooled_connection().await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn setup_that_starts_after_waiting_is_a_setup_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(1)
            .build()
            .unwrap();

        let holder = provider.clone();
        let mut holder_task = tokio::spawn(async move { holder.checkout_connection_guard().await });
        let (socket, _) = tokio::select! {
            accepted = listener.accept() => accepted.unwrap(),
            _ = &mut holder_task => panic!("holder finished before the backend accepted"),
        };
        hold_socket(socket);

        let waiter = provider.clone();
        let mut waiter_task = tokio::spawn(async move { waiter.checkout_connection_guard().await });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !waiter_task.is_finished(),
            "the waiter finished while the slot was held"
        );

        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        holder_task.abort();
        let _ = holder_task.await;

        let (socket, _) = tokio::select! {
            accepted = listener.accept() => accepted.unwrap(),
            _ = &mut waiter_task => panic!("the waiter finished when the slot became free"),
        };
        hold_socket(socket);
        assert!(
            !waiter_task.is_finished(),
            "setup was reported before its own deadline"
        );

        tokio::time::advance(
            crate::constants::timeout::CONNECTION + std::time::Duration::from_millis(1),
        )
        .await;
        for _ in 0..16 {
            if waiter_task.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            waiter_task.is_finished(),
            "setup that started after the wait was not polled through its deadline"
        );
        let result = waiter_task.await.expect("waiter panicked");
        assert_setup_deadline(&result);
        assert_eq!(ConnectionProvider::status(&provider).created.get(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_creation_times_out_and_frees_the_pool_slot() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(1)
            .build()
            .unwrap();

        // The creator blocks in a socket read, so a paused clock does not
        // auto-advance. The creator's setup deadline and the waiter's wait
        // deadline start together. If the waiter takes the freed slot in that
        // same instant, its setup timer starts then and needs another deadline.
        let creator = provider.clone();
        let mut creator_task =
            tokio::spawn(async move { creator.checkout_connection_guard().await });
        let (socket, _) = tokio::select! {
            accepted = listener.accept() => accepted.unwrap(),
            _ = &mut creator_task => panic!("checkout finished before the backend accepted"),
        };
        tokio::spawn(async move {
            let _held = socket;
            std::future::pending::<()>().await;
        });

        let waiter = provider.clone();
        let waiter_task = tokio::spawn(async move { waiter.checkout_connection_guard().await });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !creator_task.is_finished(),
            "stalled creation finished before its deadline"
        );
        assert!(
            !waiter_task.is_finished(),
            "the waiter finished before the stalled creation reached its deadline"
        );

        let step = crate::constants::timeout::CONNECTION + std::time::Duration::from_millis(1);
        tokio::time::advance(step).await;
        for _ in 0..16 {
            if creator_task.is_finished() {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            creator_task.is_finished(),
            "stalled creation was not polled through its deadline"
        );
        if !waiter_task.is_finished() {
            tokio::time::advance(step).await;
            for _ in 0..16 {
                if waiter_task.is_finished() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
        assert!(
            waiter_task.is_finished(),
            "the waiter was not polled through its deadline"
        );

        let first = creator_task.await.expect("stalled creation panicked");
        assert_setup_deadline(&first);
        let second = waiter_task.await.expect("waiter panicked");
        let waited_for_the_slot = matches!(
            second,
            Err(crate::connection_error::ConnectionError::PoolExhausted { max_size: 1, .. })
        );
        let started_setup = matches!(
            &second,
            Err(crate::connection_error::ConnectionError::IoError(error))
                if error.kind() == std::io::ErrorKind::TimedOut
                    && error.to_string().contains("connection setup timed out")
        );
        assert!(
            waited_for_the_slot || started_setup,
            "waiter was not bounded by the single slot: {}",
            match &second {
                Ok(_) => "checkout returned a connection".to_string(),
                Err(error) => error.to_string(),
            }
        );
        assert_eq!(ConnectionProvider::status(&provider).created.get(), 0);
        assert_eq!(provider.status_counts().waiting, 0);

        tokio::time::resume();
        while let Ok(Ok(_)) =
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept()).await
        {
        }

        let third = provider.checkout_connection_guard();
        tokio::pin!(third);
        let replacement =
            tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept());
        tokio::pin!(replacement);
        tokio::select! {
            accepted = &mut replacement => {
                accepted
                    .expect("the stalled creation still occupied the only pool slot")
                    .unwrap();
            }
            _ = &mut third => panic!("replacement checkout finished before the backend accepted"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn backend_setup_has_a_deadline_when_connect_stalls() {
        // TEST-NET-1 (RFC 5737) does not answer when the host has a route to it.
        // A closed local port resets immediately. Without a route, connect fails
        // at once with an unreachable error and never reaches the setup deadline.
        // UDP connect only checks that route; it does not send a packet.
        if std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|socket| socket.connect("192.0.2.1:9"))
            .is_err()
        {
            eprintln!("skipping: no route to 192.0.2.1");
            return;
        }
        let provider = DeadpoolConnectionProvider::builder("192.0.2.1", 9)
            .max_connections(1)
            .build()
            .unwrap();
        let checkout = provider.clone();
        let task = tokio::spawn(async move { checkout.checkout_connection_guard().await });

        arm_setup_deadline(&task).await;

        let result = task.await.expect("connect stall panicked");
        assert_setup_deadline(&result);
        assert_eq!(ConnectionProvider::status(&provider).created.get(), 0);
        assert_eq!(provider.status_counts().waiting, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn backend_setup_has_a_deadline_when_tls_handshake_stalls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(1)
            .tls_config(
                TlsConfig::builder()
                    .enabled(true)
                    .verify_cert(false)
                    .build(),
            )
            .build()
            .unwrap();
        let checkout = provider.clone();
        let mut task = tokio::spawn(async move { checkout.checkout_connection_guard().await });
        let (mut socket, _) = tokio::select! {
            accepted = listener.accept() => accepted.unwrap(),
            _ = &mut task => panic!("checkout finished before the backend accepted"),
        };
        let mut hello = [0u8; 1];
        tokio::select! {
            read = socket.read(&mut hello) => {
                assert_eq!(read.expect("client hello read"), 1);
                assert_eq!(hello[0], 0x16, "expected a TLS handshake record");
            }
            _ = &mut task => panic!("checkout finished before the TLS handshake started"),
        }
        hold_socket(socket);

        arm_setup_deadline(&task).await;

        let result = task.await.expect("tls stall panicked");
        assert_setup_deadline(&result);
        assert_eq!(ConnectionProvider::status(&provider).created.get(), 0);
        assert_eq!(provider.status_counts().waiting, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn backend_setup_has_a_deadline_when_auth_stalls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .username("stall-user")
            .max_connections(1)
            .build()
            .unwrap();
        let checkout = provider.clone();
        let mut task = tokio::spawn(async move { checkout.checkout_connection_guard().await });
        let (socket, _) = tokio::select! {
            accepted = listener.accept() => accepted.unwrap(),
            _ = &mut task => panic!("checkout finished before the backend accepted"),
        };
        let (read, mut write) = socket.into_split();
        let mut reader = tokio::io::BufReader::new(read);
        write.write_all(b"200 Ready\r\n").await.unwrap();
        let mut line = String::new();
        tokio::select! {
            read = reader.read_line(&mut line) => {
                assert!(read.expect("auth command read") > 0, "backend closed before AUTHINFO");
            }
            _ = &mut task => panic!("checkout finished before AUTHINFO USER"),
        }
        assert_eq!(
            line.trim(),
            "AUTHINFO USER stall-user",
            "stall was not at authentication"
        );
        tokio::spawn(async move {
            let _held_read = reader;
            let _held_write = write;
            std::future::pending::<()>().await;
        });

        arm_setup_deadline(&task).await;

        let result = task.await.expect("auth stall panicked");
        assert_setup_deadline(&result);
        assert_eq!(ConnectionProvider::status(&provider).created.get(), 0);
        assert_eq!(provider.status_counts().waiting, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn backend_setup_has_a_deadline_when_mode_reader_stalls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(1)
            .build()
            .unwrap();
        let checkout = provider.clone();
        let mut task = tokio::spawn(async move { checkout.checkout_connection_guard().await });
        let (socket, _) = tokio::select! {
            accepted = listener.accept() => accepted.unwrap(),
            _ = &mut task => panic!("checkout finished before the backend accepted"),
        };
        let (read, mut write) = socket.into_split();
        let mut reader = tokio::io::BufReader::new(read);
        write.write_all(b"200 Ready\r\n").await.unwrap();
        let mut line = String::new();
        tokio::select! {
            read = reader.read_line(&mut line) => {
                assert!(read.expect("mode reader read") > 0, "backend closed before MODE READER");
            }
            _ = &mut task => panic!("checkout finished before MODE READER"),
        }
        assert_eq!(line.trim(), "MODE READER", "stall was not at MODE READER");
        tokio::spawn(async move {
            let _held_read = reader;
            let _held_write = write;
            std::future::pending::<()>().await;
        });

        arm_setup_deadline(&task).await;

        let result = task.await.expect("mode reader stall panicked");
        assert_setup_deadline(&result);
        assert_eq!(ConnectionProvider::status(&provider).created.get(), 0);
        assert_eq!(provider.status_counts().waiting, 0);
    }

    #[test]
    fn test_builder_new() {
        let builder = Builder::new("news.example.com", 119);
        assert_eq!(builder.host, "news.example.com");
        assert_eq!(builder.port, 119);
        assert_eq!(builder.max_size, 10); // Default
        assert_eq!(builder.stat_missing, StatMissingPolicy::Disabled);
        assert!(builder.name.is_none());
        assert!(builder.username.is_none());
        assert!(builder.password.is_none());
        assert!(builder.tls_config.is_none());
    }

    #[test]
    fn test_builder_with_name() {
        let builder = Builder::new("example.com", 119).name("Test Server");
        assert_eq!(builder.name, Some("Test Server".to_string()));
    }

    #[test]
    fn test_builder_with_max_connections() {
        let builder = Builder::new("example.com", 119).max_connections(25);
        assert_eq!(builder.max_size, 25);
    }

    #[test]
    fn test_builder_with_stat_missing() {
        let builder = Builder::new("example.com", 119).stat_missing(true);
        assert_eq!(builder.stat_missing, StatMissingPolicy::Probe);
    }

    #[test]
    fn test_builder_with_username() {
        let builder = Builder::new("example.com", 119).username("testuser");
        assert_eq!(builder.username, Some("testuser".to_string()));
    }

    #[test]
    fn test_builder_with_password() {
        let builder = Builder::new("example.com", 119).password("testpass");
        assert_eq!(builder.password, Some("testpass".to_string()));
    }

    #[test]
    fn test_builder_with_tls_config() {
        let tls_config = TlsConfig::builder().enabled(true).build();
        let builder = Builder::new("example.com", 563).tls_config(tls_config);
        assert!(builder.tls_config.is_some());
    }

    #[test]
    fn test_builder_chaining() {
        let builder = Builder::new("news.example.com", 119)
            .name("Chained Server")
            .max_connections(30)
            .username("user")
            .password("pass");

        assert_eq!(builder.name, Some("Chained Server".to_string()));
        assert_eq!(builder.max_size, 30);
        assert_eq!(builder.username, Some("user".to_string()));
        assert_eq!(builder.password, Some("pass".to_string()));
    }

    #[test]
    fn test_builder_default_name_from_host_port() {
        let provider = Builder::new("test.example.com", 8119)
            .max_connections(5)
            .build()
            .unwrap();

        // Default name should be "host:port"
        assert_eq!(provider.name(), "test.example.com:8119");
    }

    #[test]
    fn test_builder_custom_name_used() {
        let provider = Builder::new("test.example.com", 8119)
            .name("Custom Name")
            .build()
            .unwrap();

        assert_eq!(provider.name(), "Custom Name");
    }

    #[test]
    fn test_provider_builder_method() {
        let builder = DeadpoolConnectionProvider::builder("example.com", 119);
        assert_eq!(builder.host, "example.com");
        assert_eq!(builder.port, 119);
    }

    #[test]
    fn test_provider_status_conversion() {
        let provider = DeadpoolConnectionProvider::builder("localhost", 119)
            .max_connections(15)
            .build()
            .unwrap();

        let status = ConnectionProvider::status(&provider);
        assert_eq!(status.max_size.get(), 15);
        // Initially no connections created
        assert_eq!(status.created.get(), 0);
    }

    #[test]
    fn test_provider_inherent_methods() {
        let provider = DeadpoolConnectionProvider::builder("localhost", 119)
            .build()
            .unwrap();

        // Test inherent methods
        assert_eq!(provider.name(), "localhost:119");
        assert_eq!(provider.host(), "localhost");
        assert_eq!(provider.port(), 119);
    }

    #[test]
    fn test_provider_with_all_builder_options() {
        let tls_config = TlsConfig::builder().enabled(false).build();

        let provider = DeadpoolConnectionProvider::builder("news.test.com", 563)
            .name("Full Test")
            .max_connections(42)
            .username("testuser")
            .password("testpass")
            .tls_config(tls_config)
            .build()
            .unwrap();

        assert_eq!(provider.name(), "Full Test");
        assert_eq!(provider.host(), "news.test.com");
        assert_eq!(provider.port(), 563);

        let status = ConnectionProvider::status(&provider);
        assert_eq!(status.max_size.get(), 42);
    }

    #[test]
    fn test_health_check_metrics_initialization() {
        let provider = DeadpoolConnectionProvider::builder("localhost", 119)
            .build()
            .unwrap();

        let metrics = &provider.health_check_metrics;
        assert_eq!(metrics.cycles_run(), 0);
        assert_eq!(metrics.connections_checked(), 0);
        assert_eq!(metrics.connections_failed(), 0);
        assert_eq!(metrics.failure_rate(), 0.0);
    }

    #[test]
    fn test_builder_accepts_string_types() {
        // Test that builder accepts &str
        let _ = Builder::new("example.com", 119);

        // Test that builder accepts String
        let _ = Builder::new(String::from("example.com"), 119);

        // Test that name accepts &str
        let _ = Builder::new("example.com", 119).name("test");

        // Test that name accepts String
        let _ = Builder::new("example.com", 119).name(String::from("test"));
    }

    #[test]
    fn test_builder_zero_max_connections() {
        // Should allow zero (deadpool will handle it)
        let provider = Builder::new("localhost", 119)
            .max_connections(0)
            .build()
            .unwrap();

        let status = ConnectionProvider::status(&provider);
        assert_eq!(status.max_size.get(), 0);
    }

    #[test]
    fn test_builder_large_max_connections() {
        let provider = Builder::new("localhost", 119)
            .max_connections(1000)
            .build()
            .unwrap();

        let status = ConnectionProvider::status(&provider);
        assert_eq!(status.max_size.get(), 1000);
    }

    #[test]
    fn test_provider_name_special_characters() {
        let provider = Builder::new("example.com", 119)
            .name("Server-123_Test.Name")
            .build()
            .unwrap();

        assert_eq!(provider.name(), "Server-123_Test.Name");
    }

    #[test]
    fn test_provider_name_unicode() {
        let provider = Builder::new("example.com", 119)
            .name("测试服务器")
            .build()
            .unwrap();

        assert_eq!(provider.name(), "测试服务器");
    }

    #[test]
    fn test_provider_empty_name() {
        let provider = Builder::new("example.com", 119).name("").build().unwrap();

        assert_eq!(provider.name(), "");
    }

    #[test]
    fn test_builder_idempotent_chaining() {
        // Setting the same value multiple times should use the last value
        let builder = Builder::new("example.com", 119)
            .name("First")
            .name("Second")
            .max_connections(10)
            .max_connections(20);

        assert_eq!(builder.name, Some("Second".to_string()));
        assert_eq!(builder.max_size, 20);
    }

    /// Helper: spawn a mock NNTP server that greets each connection and keeps it alive.
    /// Returns the address to connect to.
    async fn spawn_mock_nntp_server() -> std::net::SocketAddr {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);

                    let _ = write_half.write_all(b"200 mock\r\n").await;

                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let cmd = line.trim().to_ascii_uppercase();
                                if cmd == "COMPRESS DEFLATE" {
                                    let _ = write_half.write_all(b"500 Not supported\r\n").await;
                                } else if cmd.starts_with("MODE") {
                                    let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                } else if cmd.starts_with("QUIT") {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                } else if cmd.starts_with("DATE") {
                                    let _ = write_half.write_all(b"111 20240101000000\r\n").await;
                                } else {
                                    let _ = write_half.write_all(b"200 OK\r\n").await;
                                }
                            }
                        }
                    }
                });
            }
        });

        addr
    }

    /// Helper: create a provider with cooldown for testing
    fn provider_with_cooldown(
        addr: std::net::SocketAddr,
        max_size: usize,
        cooldown: Option<std::time::Duration>,
    ) -> DeadpoolConnectionProvider {
        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            format!("test-{}", addr.port()),
            TcpManagerOptions {
                compress: Some(false), // Disable compression — mock doesn't handle it
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        let pool = crate::pool::deadpool_connection::configured_pool(manager, max_size);

        DeadpoolConnectionProvider {
            pool,
            name: Arc::from(format!("test-{}", addr.port())),
            stat_missing: StatMissingPolicy::Disabled,
            shutdown_tx: None,
            health_check_metrics: Arc::new(crate::pool::health_check::HealthCheckMetrics::new()),
            original_max_size: max_size,
            active_cooldowns: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            replacement_cooldown: cooldown,
            is_shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stateful_loans: Arc::new(StatefulLoanRegistry::default()),
        }
    }

    /// Verify that `remove_with_cooldown` reduces pool `max_size` BEFORE releasing
    /// the connection. This is the fix for the race where waiters would see
    /// size < `max_size` and create a replacement connection.
    #[tokio::test]
    async fn test_remove_with_cooldown_resize_before_drop() {
        let addr = spawn_mock_nntp_server().await;
        let cooldown = std::time::Duration::from_secs(10);
        let max_size = 4;
        let provider = provider_with_cooldown(addr, max_size, Some(cooldown));

        let conn = provider.get_pooled_connection().await.unwrap();
        assert_eq!(provider.pool.status().max_size, max_size);

        // Remove with cooldown — this should reduce max_size BEFORE dropping conn
        provider.remove_with_cooldown(conn);

        // After remove_with_cooldown, max_size must be reduced immediately
        let status = provider.pool.status();
        assert_eq!(
            status.max_size,
            max_size - 1,
            "Pool max_size should be reduced to {} after remove_with_cooldown, got {}",
            max_size - 1,
            status.max_size
        );
        assert_eq!(provider.active_cooldowns.load(Ordering::Acquire), 1);
    }

    /// Verify the cooldown cap: never reduce below half original size
    #[tokio::test]
    async fn test_remove_with_cooldown_cap() {
        let addr = spawn_mock_nntp_server().await;
        let cooldown = std::time::Duration::from_secs(10);
        let max_size = 4;
        let provider = provider_with_cooldown(addr, max_size, Some(cooldown));

        // max_reduction = 4 / 2 = 2, so after 2 cooldowns it should stop reducing
        let conn1 = provider.get_pooled_connection().await.unwrap();
        let conn2 = provider.get_pooled_connection().await.unwrap();
        let conn3 = provider.get_pooled_connection().await.unwrap();

        provider.remove_with_cooldown(conn1);
        assert_eq!(provider.pool.status().max_size, 3);

        provider.remove_with_cooldown(conn2);
        assert_eq!(provider.pool.status().max_size, 2);

        // Third removal should NOT further reduce (at cap)
        provider.remove_with_cooldown(conn3);
        assert_eq!(
            provider.pool.status().max_size,
            2,
            "Pool max_size should not drop below half (2) of original (4)"
        );
    }

    /// Verify no cooldown when cooldown is disabled (None)
    #[tokio::test]
    async fn test_remove_with_cooldown_disabled() {
        let addr = spawn_mock_nntp_server().await;
        let max_size = 4;
        let provider = provider_with_cooldown(addr, max_size, None);

        let conn = provider.get_pooled_connection().await.unwrap();
        provider.remove_with_cooldown(conn);

        // With cooldown disabled, max_size should NOT be reduced
        assert_eq!(provider.pool.status().max_size, max_size);
        assert_eq!(provider.active_cooldowns.load(Ordering::Acquire), 0);
    }

    /// Verify explicit no-cooldown removal closes a dirty connection without
    /// reducing capacity even when replacement cooldown is configured.
    #[tokio::test]
    async fn test_remove_without_cooldown_preserves_pool_size() {
        let addr = spawn_mock_nntp_server().await;
        let cooldown = std::time::Duration::from_secs(10);
        let max_size = 4;
        let provider = provider_with_cooldown(addr, max_size, Some(cooldown));

        let conn = provider.get_pooled_connection().await.unwrap();
        provider.remove_without_cooldown(conn);

        assert_eq!(provider.pool.status().max_size, max_size);
        assert_eq!(provider.pool.status().size, 0);
        assert_eq!(provider.active_cooldowns.load(Ordering::Acquire), 0);
    }

    /// Verify cooldown restoration after timer expires.
    ///
    /// Note: Cannot use `start_paused = true` here because the mock NNTP server
    /// uses real TCP I/O which doesn't work with paused time (auto-advance
    /// would resolve the Notify/sleep before the TCP handshake completes).
    /// Instead we use a very short real cooldown.
    #[tokio::test]
    async fn test_remove_with_cooldown_restores_after_timer() {
        let addr = spawn_mock_nntp_server().await;
        let cooldown = std::time::Duration::from_millis(100);
        let max_size = 4;
        let provider = provider_with_cooldown(addr, max_size, Some(cooldown));

        let conn = provider.get_pooled_connection().await.unwrap();
        provider.remove_with_cooldown(conn);

        assert_eq!(provider.pool.status().max_size, 3);
        assert_eq!(provider.active_cooldowns.load(Ordering::Acquire), 1);

        // Wait for the cooldown timer to restore the pool
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert_eq!(
            provider.pool.status().max_size,
            max_size,
            "Pool max_size should be restored after cooldown expires"
        );
        assert_eq!(provider.active_cooldowns.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn test_remove_with_cooldown_skips_reduction_during_shutdown() {
        let addr = spawn_mock_nntp_server().await;
        let cooldown = std::time::Duration::from_secs(10);
        let max_size = 4;
        let provider = provider_with_cooldown(addr, max_size, Some(cooldown));

        provider.shutdown();

        let conn = provider.get_pooled_connection().await.unwrap();
        provider.remove_with_cooldown(conn);

        assert_eq!(provider.pool.status().max_size, max_size);
        assert_eq!(provider.active_cooldowns.load(Ordering::Acquire), 0);
        assert!(provider.is_shutting_down.load(Ordering::Acquire));
    }

    #[tokio::test(start_paused = true)]
    async fn test_shutdown_connections_concurrently_runs_all_writes_together() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let completed = Arc::new(AtomicUsize::new(0));
        let completed_clone = completed.clone();
        let task = tokio::spawn(async move {
            shutdown_connections_concurrently(vec![1_u8, 2, 3], move |_| {
                let completed = completed_clone.clone();
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    completed.fetch_add(1, AtomicOrdering::Relaxed);
                }
            })
            .await;
        });

        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_millis(499)).await;
        assert_eq!(completed.load(AtomicOrdering::Relaxed), 0);
        assert!(!task.is_finished());

        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        task.await.unwrap();
        assert_eq!(completed.load(AtomicOrdering::Relaxed), 3);
    }
}
