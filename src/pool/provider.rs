//! Connection pool provider implementation
//!
//! This module contains the `DeadpoolConnectionProvider` which manages a pool of
//! NNTP connections using the deadpool library. It provides:
//! - Connection pooling with configurable size
//! - Automatic connection recycling
//! - Periodic health checks for idle connections
//! - Graceful shutdown with QUIT commands

use super::connection_trait::ConnectionProvider;
use super::deadpool_connection::{
    DEFAULT_CAPACITY_LIMIT_COOLDOWN, Pool, PoolSlotTracker, PooledConnection, TcpManager,
    TcpManagerOptions,
};
use super::health_check::{HealthCheckMetrics, check_date_response};
use super::stateful_loan::{CheckoutPolicy, StatefulLoanRegistry};
use crate::pool::PoolStatus;
use crate::tls::TlsConfig;
use anyhow::Result;
use deadpool::managed;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use tokio::sync::{Notify, broadcast};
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

#[derive(Debug, Default)]
struct CheckoutWaiters {
    count: AtomicUsize,
    backpressure_count: AtomicUsize,
    notify: Notify,
}

/// Marks a task waiting on router backpressure so retained batch leases yield
/// back to the pool even while no direct pool checkout is blocked.
#[derive(Debug)]
pub(crate) struct BackpressureWaitGuard {
    waiters: Arc<CheckoutWaiters>,
}

impl Drop for BackpressureWaitGuard {
    fn drop(&mut self) {
        self.waiters
            .backpressure_count
            .fetch_sub(1, Ordering::SeqCst);
    }
}

/// Cooldown after a transient `CAPABILITIES` probe failure before re-probing.
const EXTENSION_CAPS_TRANSIENT_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(30);

fn extension_caps_now_ms() -> u64 {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let elapsed_ms = EPOCH
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis();
    // Add 1 so 0 remains the sentinel for "no cooldown active".
    u64::try_from(elapsed_ms)
        .unwrap_or(u64::MAX - 1)
        .saturating_add(1)
}

#[derive(Debug)]
struct PoolResizeState {
    /// Current effective max pool size (mirrored atomically to avoid `pool.status()` locks)
    current_max_size: AtomicUsize,
    /// Number of active cooldown timers reducing pool size
    active_cooldowns: AtomicUsize,
    /// Shared slot ledger enforcing live + in_setup + cooling <= target_max_size
    slot_tracker: Arc<PoolSlotTracker>,
    /// Configured per-connection idle timeout (`Duration::ZERO` disables idle eviction).
    backend_idle_timeout: std::time::Duration,
    /// Serializes rare pool resize/close transitions with `current_max_size` updates.
    lock: std::sync::Mutex<()>,
    /// Lazily probed upstream `OVER`/`HDR` extension capabilities (encoded `ExtensionCaps`, `0` = unknown).
    extension_caps: AtomicU8,
    /// Monotonic millisecond deadline (offset from `extension_caps_now_ms`, `0` = ready)
    /// suppressing repeated `CAPABILITIES` probes after transient failures.
    extension_caps_retry_after_ms: AtomicU64,
}

impl PoolResizeState {
    fn new(
        max_size: usize,
        slot_tracker: Arc<PoolSlotTracker>,
        backend_idle_timeout: std::time::Duration,
    ) -> Self {
        Self {
            current_max_size: AtomicUsize::new(max_size),
            active_cooldowns: AtomicUsize::new(0),
            slot_tracker,
            backend_idle_timeout,
            lock: std::sync::Mutex::new(()),
            extension_caps: AtomicU8::new(0),
            extension_caps_retry_after_ms: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    /// Shared resize/cooldown state for `max_size()` and serialized pool resizing.
    resize_state: Arc<PoolResizeState>,
    /// Connection replacement cooldown duration (None = disabled)
    replacement_cooldown: Option<std::time::Duration>,
    /// Set once process shutdown begins so teardown doesn't look like backend damage.
    is_shutting_down: Arc<std::sync::atomic::AtomicBool>,
    /// Registry of idle stateful sockets available to cursor-preserving pooled callers.
    stateful_loans: Arc<StatefulLoanRegistry>,
    /// Waiter count and wakeup signal for idle retained batch leases.
    checkout_waiters: Arc<CheckoutWaiters>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeadpoolStatusCounts {
    pub available: usize,
    pub size: usize,
    pub max_size: usize,
    pub waiting: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolSlotAccounting {
    pub live: usize,
    pub in_setup: usize,
    pub cooling: usize,
    pub target_max_size: usize,
    pub effective_max_size: usize,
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
    backend_idle_timeout: std::time::Duration,
    capacity_limit_cooldown: std::time::Duration,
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
            backend_idle_timeout: std::time::Duration::ZERO,
            capacity_limit_cooldown: DEFAULT_CAPACITY_LIMIT_COOLDOWN,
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

    /// Set the idle timeout for pooled backend connections (`Duration::ZERO` disables eviction).
    #[must_use]
    pub const fn backend_idle_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.backend_idle_timeout = timeout;
        self
    }

    /// Set the cooldown window between canary probes after a backend `482` capacity refusal.
    #[must_use]
    pub const fn capacity_limit_cooldown(mut self, cooldown: std::time::Duration) -> Self {
        self.capacity_limit_cooldown = cooldown;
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
                capacity_limit_cooldown: self.capacity_limit_cooldown,
                ..TcpManagerOptions::default()
            },
        )?;

        DeadpoolConnectionProvider::try_from_manager_with_idle_timeout(
            manager,
            name,
            self.max_size,
            self.stat_missing,
            self.backend_idle_timeout,
        )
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
        Self::try_from_manager(manager, name, max_size, StatMissingPolicy::Disabled)
    }

    /// Construct a provider from a pre-built `TcpManager`, rejecting pool sizes above Tokio's limit.
    fn try_from_manager(
        manager: TcpManager,
        name: String,
        max_size: usize,
        stat_missing: StatMissingPolicy,
    ) -> Result<Self> {
        Self::try_from_manager_with_idle_timeout(
            manager,
            name,
            max_size,
            stat_missing,
            std::time::Duration::ZERO,
        )
    }

    fn try_from_manager_with_idle_timeout(
        manager: TcpManager,
        name: String,
        max_size: usize,
        stat_missing: StatMissingPolicy,
        backend_idle_timeout: std::time::Duration,
    ) -> Result<Self> {
        let pool = super::deadpool_connection::try_configured_pool(manager, max_size)?;
        Ok(Self::with_pool(
            pool,
            name,
            max_size,
            stat_missing,
            backend_idle_timeout,
        ))
    }

    /// Construct a provider from a pre-built `TcpManager`
    fn from_manager(
        manager: TcpManager,
        name: String,
        max_size: usize,
        stat_missing: StatMissingPolicy,
    ) -> Self {
        Self::from_manager_with_idle_timeout(
            manager,
            name,
            max_size,
            stat_missing,
            std::time::Duration::ZERO,
        )
    }

    fn from_manager_with_idle_timeout(
        manager: TcpManager,
        name: String,
        max_size: usize,
        stat_missing: StatMissingPolicy,
        backend_idle_timeout: std::time::Duration,
    ) -> Self {
        let pool = super::deadpool_connection::configured_pool(manager, max_size);
        Self::with_pool(pool, name, max_size, stat_missing, backend_idle_timeout)
    }

    fn with_pool(
        pool: Pool,
        name: String,
        max_size: usize,
        stat_missing: StatMissingPolicy,
        backend_idle_timeout: std::time::Duration,
    ) -> Self {
        let slot_tracker = Arc::clone(&pool.manager().slot_tracker);
        Self {
            pool,
            name: Arc::from(name),
            stat_missing,
            shutdown_tx: None,
            health_check_metrics: Arc::new(HealthCheckMetrics::new()),
            resize_state: Arc::new(PoolResizeState::new(
                max_size,
                slot_tracker,
                backend_idle_timeout,
            )),
            replacement_cooldown: None, // Default: no cooldown
            is_shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stateful_loans: Arc::new(StatefulLoanRegistry::default()),
            checkout_waiters: Arc::new(CheckoutWaiters::default()),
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
        let pool = super::deadpool_connection::try_configured_pool(manager, max_size)?;
        let slot_tracker = Arc::clone(&pool.manager().slot_tracker);

        let keepalive_interval = server.connection_keepalive.filter(|d| !d.is_zero());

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
                let slot_tracker_clone = Arc::clone(&slot_tracker);
                tokio::spawn(async move {
                    Self::run_periodic_health_checks(
                        pool_clone,
                        slot_tracker_clone,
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
            resize_state: Arc::new(PoolResizeState::new(
                max_size,
                slot_tracker,
                server.backend_idle_timeout,
            )),
            replacement_cooldown: server.replacement_cooldown,
            is_shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stateful_loans: Arc::new(StatefulLoanRegistry::default()),
            checkout_waiters: Arc::new(CheckoutWaiters::default()),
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
        self.get_pooled_connection_with_wait_deadline(None).await
    }

    async fn wait_for_slot_change(
        &self,
        deadline: tokio::time::Instant,
        sleep: std::pin::Pin<&mut tokio::time::Sleep>,
        notified: impl Future<Output = ()>,
    ) -> Result<(), crate::connection_error::ConnectionError> {
        use crate::connection_error::ConnectionError;

        let notified_fired = tokio::select! {
            biased;
            () = notified => true,
            () = sleep => false,
        };
        if self.pool.is_closed() {
            return Err(ConnectionError::PoolClosed {
                backend: self.name.to_string(),
            });
        }
        // Tokio can poll the notification first when both it and the timer
        // are ready. An expired waiter must leave the slot for a live request
        // and pass its single-slot wakeup to the next waiter.
        if !notified_fired || tokio::time::Instant::now() >= deadline {
            if notified_fired {
                self.resize_state.slot_tracker.notify_one();
            }
            return Err(ConnectionError::PoolExhausted {
                backend: self.name.to_string(),
                max_size: self.max_size(),
            });
        }
        Ok(())
    }

    pub(in crate::pool) async fn get_pooled_connection_with_wait_deadline(
        &self,
        outer_wait_deadline: Option<tokio::time::Instant>,
    ) -> Result<PooledConnection, crate::connection_error::ConnectionError> {
        use crate::connection_error::ConnectionError;

        struct StatefulLoanWakeGuard<'a> {
            provider: &'a DeadpoolConnectionProvider,
        }

        impl Drop for StatefulLoanWakeGuard<'_> {
            fn drop(&mut self) {
                let loans = &self.provider.stateful_loans;
                if (loans.has_parked_lendable() || loans.has_waiting_borrowers())
                    && self.provider.can_borrow_parked_stateful()
                {
                    if loans.has_parked_lendable() {
                        loans.notify_waiters();
                    }
                    if loans.has_waiting_borrowers() {
                        loans.notify_borrower_arrived();
                    }
                }
            }
        }

        struct CheckoutWaitGuard<'a> {
            waiters: &'a CheckoutWaiters,
        }

        impl Drop for CheckoutWaitGuard<'_> {
            fn drop(&mut self) {
                self.waiters.count.fetch_sub(1, Ordering::SeqCst);
            }
        }

        // Notify waiting stateful borrowers on exit or cancellation if this checkout
        // leaves the pool saturated with no idle deadpool slots.
        let _wake_guard = StatefulLoanWakeGuard { provider: self };

        if self.pool.is_closed() {
            return Err(ConnectionError::PoolClosed {
                backend: self.name.to_string(),
            });
        }

        let slot_tracker = &self.resize_state.slot_tracker;
        let mut wait_deadline: Option<tokio::time::Instant> = outer_wait_deadline.map(|outer| {
            outer.min(tokio::time::Instant::now() + crate::constants::timeout::CONNECTION)
        });

        loop {
            let lease = match slot_tracker.try_acquire_lease() {
                Some(lease) => lease,
                None => {
                    self.evict_excess_idle_connections_if_needed();
                    if let Some(lease) = slot_tracker.try_acquire_lease() {
                        lease
                    } else {
                        let deadline = *wait_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now() + crate::constants::timeout::CONNECTION
                        });
                        if tokio::time::Instant::now() >= deadline {
                            return Err(ConnectionError::PoolExhausted {
                                backend: self.name.to_string(),
                                max_size: self.max_size(),
                            });
                        }
                        self.checkout_waiters.count.fetch_add(1, Ordering::SeqCst);
                        let _checkout_wait_guard = CheckoutWaitGuard {
                            waiters: &self.checkout_waiters,
                        };
                        self.checkout_waiters.notify.notify_waiters();

                        let sleep = tokio::time::sleep_until(deadline);
                        tokio::pin!(sleep);
                        loop {
                            let notified = slot_tracker.notified();
                            tokio::pin!(notified);
                            notified.as_mut().enable();
                            self.evict_excess_idle_connections_if_needed();
                            if let Some(lease) = slot_tracker.try_acquire_lease() {
                                break lease;
                            }
                            if self.pool.is_closed() {
                                return Err(ConnectionError::PoolClosed {
                                    backend: self.name.to_string(),
                                });
                            }
                            self.wait_for_slot_change(deadline, sleep.as_mut(), notified)
                                .await?;
                        }
                    }
                }
            };

            let active_deadline = wait_deadline;
            let pool_result = {
                let get_fut = async {
                    if let Some(deadline) = active_deadline {
                        let remaining =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        let mut timeouts = self.pool.timeouts();
                        timeouts.wait = Some(remaining);
                        self.pool.timeout_get(&timeouts).await
                    } else {
                        self.pool.get().await
                    }
                };
                tokio::pin!(get_fut);
                match futures::poll!(&mut get_fut) {
                    std::task::Poll::Ready(result) => result,
                    std::task::Poll::Pending => {
                        // Deadpool counts in-flight `try_create()` callers in `status.waiting`
                        // before `slots.size` increments, so `size + waiting > max_size`
                        // distinguishes true semaphore saturation from non-saturated setup.
                        let status = self.pool.status();
                        let _checkout_wait_guard = if status.waiting > 0
                            && status.size + status.waiting > status.max_size
                        {
                            self.checkout_waiters.count.fetch_add(1, Ordering::SeqCst);
                            let guard = CheckoutWaitGuard {
                                waiters: &self.checkout_waiters,
                            };
                            self.checkout_waiters.notify.notify_waiters();
                            Some(guard)
                        } else {
                            None
                        };
                        get_fut.await
                    }
                }
            };

            let err = match pool_result {
                Ok(connection) => {
                    return Ok(PooledConnection::new(connection, lease));
                }
                Err(deadpool::managed::PoolError::Backend(
                    conn_err @ ConnectionError::PoolExhausted { .. },
                )) if !self.pool.is_closed() => {
                    drop(lease);
                    let retry_revision = slot_tracker.revision();
                    let deadline = *wait_deadline.get_or_insert_with(|| {
                        tokio::time::Instant::now() + crate::constants::timeout::CONNECTION
                    });
                    if tokio::time::Instant::now() >= deadline {
                        conn_err
                    } else {
                        self.checkout_waiters.count.fetch_add(1, Ordering::SeqCst);
                        let _checkout_wait_guard = CheckoutWaitGuard {
                            waiters: &self.checkout_waiters,
                        };
                        self.checkout_waiters.notify.notify_waiters();

                        let sleep = tokio::time::sleep_until(deadline);
                        tokio::pin!(sleep);
                        loop {
                            let notified = slot_tracker.notified();
                            tokio::pin!(notified);
                            notified.as_mut().enable();
                            let (live, in_setup, _, _, effective) = slot_tracker.snapshot();
                            if slot_tracker.revision() != retry_revision
                                || live + in_setup < effective
                                || self.pool.status().available > 0
                            {
                                break;
                            }
                            if self.pool.is_closed() {
                                return Err(ConnectionError::PoolClosed {
                                    backend: self.name.to_string(),
                                });
                            }
                            self.wait_for_slot_change(deadline, sleep.as_mut(), notified)
                                .await?;
                        }
                        continue;
                    }
                }
                Err(deadpool::managed::PoolError::Backend(
                    conn_err @ ConnectionError::ConnectionLimitExceeded { .. },
                )) if !self.pool.is_closed() => {
                    drop(lease);
                    let capacity_gate = &self.pool.manager().capacity_gate;
                    let gate_snapshot = capacity_gate.snapshot();
                    let (live, in_setup, _, _, _) = slot_tracker.snapshot();
                    let now = tokio::time::Instant::now();
                    // Fail fast when no healthy leases exist, no canary is running,
                    // and the cooldown is still active so callers can route elsewhere.
                    if live == 0
                        && in_setup == 0
                        && !gate_snapshot.canary_in_flight
                        && gate_snapshot.blocked_until.is_some_and(|until| now < until)
                    {
                        conn_err
                    } else {
                        let deadline = *wait_deadline.get_or_insert_with(|| {
                            tokio::time::Instant::now() + crate::constants::timeout::CONNECTION
                        });
                        if tokio::time::Instant::now() >= deadline {
                            conn_err
                        } else {
                            self.checkout_waiters.count.fetch_add(1, Ordering::SeqCst);
                            let _checkout_wait_guard = CheckoutWaitGuard {
                                waiters: &self.checkout_waiters,
                            };
                            self.checkout_waiters.notify.notify_waiters();

                            let mut armed_sleep_until = deadline;
                            let sleep = tokio::time::sleep_until(armed_sleep_until);
                            tokio::pin!(sleep);
                            let mut slot_notified_fired = false;
                            loop {
                                let slot_notified = slot_tracker.notified();
                                let gate_notified = capacity_gate.notified();
                                tokio::pin!(slot_notified);
                                tokio::pin!(gate_notified);
                                slot_notified.as_mut().enable();
                                gate_notified.as_mut().enable();

                                if self.pool.is_closed()
                                    || self.is_shutting_down.load(Ordering::Acquire)
                                {
                                    return Err(ConnectionError::PoolClosed {
                                        backend: self.name.to_string(),
                                    });
                                }

                                let now = tokio::time::Instant::now();
                                if now >= deadline {
                                    if slot_notified_fired {
                                        slot_tracker.notify_one();
                                    }
                                    return Err(conn_err);
                                }
                                let snap = capacity_gate.snapshot();
                                let (live, in_setup, _, _, _) = slot_tracker.snapshot();
                                if self.pool.status().available > 0
                                    || !snap.active
                                    || (!snap.canary_in_flight
                                        && snap.blocked_until.is_none_or(|until| now >= until))
                                {
                                    break;
                                }
                                if live == 0
                                    && in_setup == 0
                                    && !snap.canary_in_flight
                                    && snap.blocked_until.is_some_and(|until| now < until)
                                {
                                    if slot_notified_fired {
                                        slot_tracker.notify_one();
                                    }
                                    return Err(conn_err);
                                }
                                let sleep_until = if snap.canary_in_flight {
                                    deadline
                                } else {
                                    snap.blocked_until
                                        .map_or(deadline, |until| until.min(deadline))
                                };
                                if sleep_until != armed_sleep_until {
                                    armed_sleep_until = sleep_until;
                                    sleep.as_mut().reset(sleep_until);
                                }
                                slot_notified_fired = tokio::select! {
                                    () = &mut slot_notified => true,
                                    () = &mut gate_notified => false,
                                    () = sleep.as_mut() => false,
                                };
                            }
                            continue;
                        }
                    }
                }
                Err(error) => {
                    drop(lease);
                    match error {
                        deadpool::managed::PoolError::Backend(conn_err) => conn_err,
                        deadpool::managed::PoolError::Timeout(managed::TimeoutType::Wait) => {
                            ConnectionError::PoolExhausted {
                                backend: self.name.to_string(),
                                max_size: self.pool.status().max_size,
                            }
                        }
                        deadpool::managed::PoolError::Timeout(managed::TimeoutType::Create) => {
                            ConnectionError::SetupTimeout {
                                backend: self.name.to_string(),
                                stage: crate::connection_error::SetupTimeoutStage::Create,
                            }
                        }
                        deadpool::managed::PoolError::Timeout(managed::TimeoutType::Recycle) => {
                            ConnectionError::SetupTimeout {
                                backend: self.name.to_string(),
                                stage: crate::connection_error::SetupTimeoutStage::Recycle,
                            }
                        }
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
                    }
                }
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
            return Err(err);
        }
    }

    /// Checkout a pooled connection without waiting for an occupied slot.
    ///
    /// # Errors
    /// Returns [`crate::connection_error::ConnectionError::PoolExhausted`]
    /// immediately if no pool slot is available.
    pub async fn try_checkout_connection_guard(
        &self,
    ) -> Result<
        crate::pool::connection_guard::IdleConnection,
        crate::connection_error::ConnectionError,
    > {
        use crate::connection_error::ConnectionError;

        if self.pool.is_closed() {
            return Err(ConnectionError::PoolClosed {
                backend: self.name.to_string(),
            });
        }

        let slot_tracker = &self.resize_state.slot_tracker;
        let Some(lease) = slot_tracker.try_acquire_lease() else {
            return Err(ConnectionError::PoolExhausted {
                backend: self.name.to_string(),
                max_size: self.max_size(),
            });
        };

        let mut timeouts = self.pool.timeouts();
        timeouts.wait = Some(std::time::Duration::ZERO);
        let conn = self
            .pool
            .timeout_get(&timeouts)
            .await
            .map_err(|error| match error {
                deadpool::managed::PoolError::Backend(conn_err) => conn_err,
                deadpool::managed::PoolError::Timeout(managed::TimeoutType::Wait) => {
                    ConnectionError::PoolExhausted {
                        backend: self.name.to_string(),
                        max_size: self.max_size(),
                    }
                }
                deadpool::managed::PoolError::Timeout(managed::TimeoutType::Create) => {
                    ConnectionError::SetupTimeout {
                        backend: self.name.to_string(),
                        stage: crate::connection_error::SetupTimeoutStage::Create,
                    }
                }
                deadpool::managed::PoolError::Timeout(managed::TimeoutType::Recycle) => {
                    ConnectionError::SetupTimeout {
                        backend: self.name.to_string(),
                        stage: crate::connection_error::SetupTimeoutStage::Recycle,
                    }
                }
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
            })?;
        Ok(crate::pool::connection_guard::IdleConnection::new(
            PooledConnection::new(conn, lease),
            self.clone(),
        ))
    }

    /// Wake one opportunistic probe without joining the foreground checkout queue.
    pub(crate) fn slot_available(&self) -> tokio::sync::futures::Notified<'_> {
        self.resize_state.slot_tracker.idle.notified()
    }

    /// Claim a warm socket without creating one or taking a slot from a waiting request.
    pub(crate) async fn try_checkout_spare_connection_guard(
        &self,
        reserve: usize,
    ) -> Result<
        crate::pool::connection_guard::IdleConnection,
        crate::connection_error::ConnectionError,
    > {
        use crate::connection_error::ConnectionError;

        if self.pool.is_closed()
            || self.pool.status().available <= reserve
            || self.has_checkout_waiters()
        {
            return Err(ConnectionError::PoolExhausted {
                backend: self.name.to_string(),
                max_size: self.max_size(),
            });
        }

        let slot_tracker = &self.resize_state.slot_tracker;
        let Some(lease) = slot_tracker.try_acquire_spare_lease(reserve) else {
            return Err(ConnectionError::PoolExhausted {
                backend: self.name.to_string(),
                max_size: self.max_size(),
            });
        };

        let mut timeouts = self.pool.timeouts();
        timeouts.wait = Some(std::time::Duration::ZERO);
        // An idle object may be discarded during recycling; do not let this
        // speculative checkout replace it by opening a new backend connection.
        timeouts.create = Some(std::time::Duration::ZERO);
        let conn = self
            .pool
            .timeout_get(&timeouts)
            .await
            .map_err(|error| match error {
                deadpool::managed::PoolError::Backend(conn_err) => conn_err,
                deadpool::managed::PoolError::Timeout(managed::TimeoutType::Wait) => {
                    ConnectionError::PoolExhausted {
                        backend: self.name.to_string(),
                        max_size: self.max_size(),
                    }
                }
                deadpool::managed::PoolError::Timeout(managed::TimeoutType::Create) => {
                    ConnectionError::SetupTimeout {
                        backend: self.name.to_string(),
                        stage: crate::connection_error::SetupTimeoutStage::Create,
                    }
                }
                deadpool::managed::PoolError::Timeout(managed::TimeoutType::Recycle) => {
                    ConnectionError::SetupTimeout {
                        backend: self.name.to_string(),
                        stage: crate::connection_error::SetupTimeoutStage::Recycle,
                    }
                }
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
            })?;
        let idle = crate::pool::connection_guard::IdleConnection::new(
            PooledConnection::new(conn, lease),
            self.clone(),
        );
        // Recycling may discard an unhealthy socket and hand us the last
        // healthy one. Recheck before committing it to background work.
        let status = self.pool.status();
        if status.available < reserve || status.size < 2 || self.has_checkout_waiters() {
            idle.release();
            return Err(ConnectionError::PoolExhausted {
                backend: self.name.to_string(),
                max_size: self.max_size(),
            });
        }
        Ok(idle)
    }

    fn evict_excess_idle_connections_locked(&self, effective: usize) {
        let mut to_drop = self
            .resize_state
            .slot_tracker
            .excess_over_effective(effective);
        if to_drop > 0 {
            let evicted = self.pool.retain(|_, _| {
                if to_drop > 0 {
                    to_drop -= 1;
                    false
                } else {
                    true
                }
            });
            drop(evicted);
        }
    }

    fn evict_excess_idle_connections_if_needed(&self) {
        let effective = self.resize_state.slot_tracker.effective_max_size();
        if self.pool.status().available == 0
            || self
                .resize_state
                .slot_tracker
                .excess_over_effective(effective)
                == 0
        {
            return;
        }
        let _resize_guard = self.resize_state.lock();
        if self.pool.is_closed() {
            return;
        }
        let effective = self.resize_state.slot_tracker.effective_max_size();
        self.evict_excess_idle_connections_locked(effective);
    }

    fn apply_target_resize_locked(&self, new_target: usize) {
        let effective = self
            .resize_state
            .slot_tracker
            .set_target_max_size(new_target);
        self.pool.resize(effective);
        self.resize_state
            .current_max_size
            .store(effective, Ordering::Release);
        self.evict_excess_idle_connections_locked(effective);
    }

    pub fn shrink_target(&self, new_target: usize) {
        {
            let _resize_guard = self.resize_state.lock();
            if self.pool.is_closed() {
                return;
            }
            let (_, _, _, current_target, _) = self.resize_state.slot_tracker.snapshot();
            let bounded = new_target.max(1).min(current_target);
            self.apply_target_resize_locked(bounded);
        }
        self.resize_state.slot_tracker.notify_waiters();
    }

    pub fn grow_target(&self, new_target: usize) {
        {
            let _resize_guard = self.resize_state.lock();
            if self.pool.is_closed() {
                return;
            }
            let (_, _, _, current_target, _) = self.resize_state.slot_tracker.snapshot();
            let bounded = new_target.max(current_target).max(1);
            self.apply_target_resize_locked(bounded);
        }
        self.resize_state.slot_tracker.notify_waiters();
    }

    #[must_use]
    pub fn slot_accounting(&self) -> PoolSlotAccounting {
        let (live, in_setup, cooling, target_max_size, mut effective_max_size) =
            self.resize_state.slot_tracker.snapshot();
        if self.pool.is_closed() {
            effective_max_size = 0;
        }
        PoolSlotAccounting {
            live,
            in_setup,
            cooling,
            target_max_size,
            effective_max_size,
        }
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
        self.checkout_connection_guard_with_policy(CheckoutPolicy::Standard, None)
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
        self.checkout_connection_guard_for_request_with_wait_deadline(request, None)
            .await
    }

    /// Checkout a connection guard for `request`, bounding slot and stateful-loan
    /// wait time by `wait_timeout` while leaving connection setup and recycling
    /// under [`crate::constants::timeout::CONNECTION`].
    ///
    /// # Errors
    /// Returns [`crate::connection_error::ConnectionError::PoolExhausted`] if no
    /// slot or eligible stateful loan becomes available before `wait_timeout`.
    pub async fn checkout_connection_guard_for_request_with_wait_timeout(
        &self,
        request: &crate::protocol::RequestContext,
        wait_timeout: std::time::Duration,
    ) -> Result<
        crate::pool::connection_guard::IdleConnection,
        crate::connection_error::ConnectionError,
    > {
        self.checkout_connection_guard_for_request_with_wait_deadline(
            request,
            Some(tokio::time::Instant::now() + wait_timeout),
        )
        .await
    }

    /// Checkout a connection guard for `request`, bounding slot and stateful-loan
    /// wait time by `outer_wait_deadline` while leaving connection setup under its
    /// own timeout.
    pub async fn checkout_connection_guard_for_request_with_wait_deadline(
        &self,
        request: &crate::protocol::RequestContext,
        outer_wait_deadline: Option<tokio::time::Instant>,
    ) -> Result<
        crate::pool::connection_guard::IdleConnection,
        crate::connection_error::ConnectionError,
    > {
        let policy = if request.is_cursor_preserving_pooled() {
            CheckoutPolicy::AllowIdleStatefulBorrow
        } else {
            CheckoutPolicy::Standard
        };
        self.checkout_connection_guard_with_policy(policy, outer_wait_deadline)
            .await
    }

    async fn checkout_connection_guard_with_policy(
        &self,
        policy: CheckoutPolicy,
        outer_wait_deadline: Option<tokio::time::Instant>,
    ) -> Result<
        crate::pool::connection_guard::IdleConnection,
        crate::connection_error::ConnectionError,
    > {
        match policy {
            CheckoutPolicy::Standard => {
                let conn = self
                    .get_pooled_connection_with_wait_deadline(outer_wait_deadline)
                    .await?;
                Ok(crate::pool::connection_guard::IdleConnection::new(
                    conn,
                    self.clone(),
                ))
            }
            CheckoutPolicy::AllowIdleStatefulBorrow => {
                if self.stateful_loans.has_parked_lendable()
                    && self.can_borrow_parked_stateful()
                    && let Some(borrowed) = self.stateful_loans.try_borrow(self)
                {
                    return Ok(borrowed);
                }

                let pooled_fut = self.get_pooled_connection_with_wait_deadline(outer_wait_deadline);
                let borrow_fut = self.stateful_loans.wait_and_borrow(self);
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

    pub(super) fn stateful_loans(&self) -> &StatefulLoanRegistry {
        &self.stateful_loans
    }

    pub(crate) fn stateful_loans_arc(&self) -> Arc<StatefulLoanRegistry> {
        Arc::clone(&self.stateful_loans)
    }

    #[must_use]
    pub(crate) fn has_checkout_waiters(&self) -> bool {
        self.checkout_waiters.count.load(Ordering::SeqCst) > 0
    }

    #[must_use]
    pub(crate) fn has_lease_waiters(&self) -> bool {
        self.has_checkout_waiters()
            || self
                .checkout_waiters
                .backpressure_count
                .load(Ordering::SeqCst)
                > 0
    }

    #[must_use]
    pub(crate) fn enter_backpressure_wait(&self) -> BackpressureWaitGuard {
        self.checkout_waiters
            .backpressure_count
            .fetch_add(1, Ordering::SeqCst);
        self.checkout_waiters.notify.notify_waiters();
        BackpressureWaitGuard {
            waiters: Arc::clone(&self.checkout_waiters),
        }
    }

    pub(crate) fn idle_lease_release_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.checkout_waiters.notify.notified()
    }

    // Pausing throughout a loopback test can time out a healthy socket before it is readable.
    #[cfg(test)]
    pub(crate) fn advance_on_blocked_checkout(&self) {
        let provider = self.clone();
        tokio::spawn(async move {
            while !provider.has_checkout_waiters() {
                provider.idle_lease_release_notified().await;
            }
            tokio::time::pause();
            tokio::time::advance(crate::constants::timeout::CONNECTION).await;
            tokio::time::resume();
        });
    }

    #[cfg(test)]
    pub(crate) fn has_owner_waiting_to_reclaim(&self) -> bool {
        self.stateful_loans.has_owner_waiting_to_reclaim()
    }

    #[cfg(test)]
    pub(crate) fn has_waiting_stateful_borrowers(&self) -> bool {
        self.stateful_loans.has_waiting_borrowers()
    }

    pub(crate) fn can_borrow_parked_stateful(&self) -> bool {
        let status = self.pool.status();
        !self.pool.is_closed()
            && !self.is_shutting_down.load(Ordering::Acquire)
            && status.available == 0
            && status.size >= status.max_size
    }

    #[must_use]
    pub const fn stat_missing_enabled(&self) -> bool {
        self.stat_missing.is_enabled()
    }

    /// Clear all idle connections from the pool
    ///
    /// Drops all idle connections without disturbing deadpool's semaphore permits
    /// for checked-out connections. Active (checked-out) connections are not
    /// affected.
    ///
    /// Use this to clear potentially stale connections after an idle period.
    pub fn clear_idle_connections(&self) {
        {
            let _resize_guard = self.resize_state.lock();
            if self.pool.is_closed() {
                return;
            }
            let available = self.pool.status().available;
            if available > 0 {
                debug!(
                    pool = %self.name,
                    available = available,
                    "Clearing idle connections from pool"
                );
            }
            let removed = self.pool.retain(|_, _| false);
            drop(removed);
        }
        self.resize_state.slot_tracker.notify_waiters();
    }

    /// Evict pooled idle connections whose idle time exceeds the configured `backend_idle_timeout`.
    pub fn evict_idle_connections(&self) -> usize {
        self.evict_idle_connections_for(self.resize_state.backend_idle_timeout)
    }

    /// Evict pooled idle connections whose idle time exceeds `timeout` (`Duration::ZERO` disables eviction).
    pub fn evict_idle_connections_for(&self, timeout: std::time::Duration) -> usize {
        if timeout.is_zero() {
            return 0;
        }
        let evicted = {
            let _resize_guard = self.resize_state.lock();
            if self.pool.is_closed() {
                return 0;
            }
            let now = tokio::time::Instant::now();
            let removed = self
                .pool
                .retain(|conn, _metrics| conn.idle_elapsed_at(now) <= timeout);
            let count = removed.removed.len();
            drop(removed);
            count
        };
        if evicted > 0 {
            debug!(
                pool = %self.name,
                evicted = evicted,
                timeout_secs = timeout.as_secs(),
                "Evicted idle connections exceeding backend_idle_timeout"
            );
            self.resize_state.slot_tracker.notify_waiters();
        }
        evicted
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
    pub(crate) fn remove_with_cooldown(&self, conn: PooledConnection) {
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
        let (new_max, cooldowns, target_max) = {
            let _resize_guard = self.resize_state.lock();
            if self.pool.is_closed() || self.is_shutting_down.load(Ordering::Acquire) {
                drop(_resize_guard);
                shutdown_and_drop(conn);
                return;
            }
            let Some((new_max, cooldowns, target_max)) =
                self.resize_state.slot_tracker.try_begin_cooldown()
            else {
                // Already at max reduction — just shut down and drop without further cooldown
                drop(_resize_guard);
                shutdown_and_drop(conn);
                return;
            };
            self.resize_state
                .active_cooldowns
                .store(cooldowns, Ordering::Release);

            resize_then_drop(
                &self.pool,
                &self.resize_state.current_max_size,
                conn,
                new_max,
            );
            self.evict_excess_idle_connections_locked(new_max);
            (new_max, cooldowns, target_max)
        };

        warn!(
            pool = %self.name,
            new_max_size = new_max,
            original_max_size = target_max,
            active_cooldowns = cooldowns,
            cooldown_secs = cooldown.as_secs(),
            "Connection removed, pool size temporarily reduced"
        );

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            finish_cooldown_and_resize(&self.resize_state, &self.pool, &self.name);
            return;
        };

        // Schedule restoration with Drop guard to ensure slot_tracker updates
        let resize_state = self.resize_state.clone();
        let pool = self.pool.clone();
        let name = self.name.clone();
        handle.spawn(async move {
            // Drop guard ensures finish_cooldown runs even if task is cancelled
            struct CooldownGuard {
                resize_state: Arc<PoolResizeState>,
                pool: Pool,
                name: Arc<str>,
            }
            impl Drop for CooldownGuard {
                fn drop(&mut self) {
                    finish_cooldown_and_resize(&self.resize_state, &self.pool, &self.name);
                }
            }
            let _guard = CooldownGuard {
                resize_state,
                pool,
                name,
            };
            tokio::time::sleep(cooldown).await;
            // _guard drops here, running finish_cooldown + resize
        });
    }

    /// Get the maximum pool size
    #[must_use]
    #[inline]
    pub fn max_size(&self) -> usize {
        self.resize_state.current_max_size.load(Ordering::Acquire)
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

    /// Returns `true` when backend connections use plain TCP rather than TLS.
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    #[must_use]
    #[inline]
    pub(crate) fn is_plain_tcp(&self) -> bool {
        !self.pool.manager().tls_policy.is_enabled()
    }

    /// Get a reference to the health check metrics
    #[must_use]
    pub fn health_check_metrics(&self) -> &HealthCheckMetrics {
        &self.health_check_metrics
    }

    /// Return cached upstream `OVER`/`HDR` capability flags if a definitive probe succeeded.
    #[must_use]
    pub(crate) fn cached_extension_caps(&self) -> Option<crate::session::backend::ExtensionCaps> {
        crate::session::backend::ExtensionCaps::decode(
            self.resize_state.extension_caps.load(Ordering::Acquire),
        )
    }

    /// Store definitive upstream `OVER`/`HDR` capability flags for this backend pool.
    pub(crate) fn cache_extension_caps(&self, caps: crate::session::backend::ExtensionCaps) {
        self.resize_state
            .extension_caps
            .store(caps.encode(), Ordering::Release);
        self.resize_state
            .extension_caps_retry_after_ms
            .store(0, Ordering::Release);
    }

    /// Suppress repeated `CAPABILITIES` probes temporarily after a transient failure.
    pub(crate) fn record_extension_caps_transient_failure(&self) {
        let cooldown_ms =
            u64::try_from(EXTENSION_CAPS_TRANSIENT_COOLDOWN.as_millis()).unwrap_or(u64::MAX);
        let retry_after = extension_caps_now_ms().saturating_add(cooldown_ms);
        self.resize_state
            .extension_caps_retry_after_ms
            .store(retry_after, Ordering::Release);
    }

    /// Whether an uncached `CAPABILITIES` probe is currently allowed (not in transient cooldown).
    #[must_use]
    pub(crate) fn should_probe_extension_caps(&self) -> bool {
        let retry_after = self
            .resize_state
            .extension_caps_retry_after_ms
            .load(Ordering::Acquire);
        retry_after == 0 || extension_caps_now_ms() >= retry_after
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
        self.pool.manager().capacity_gate.notify_waiters();
        self.resize_state.slot_tracker.notify_waiters();
    }

    /// Run periodic health checks on idle connections
    ///
    /// This task runs in the background checking a limited number of idle connections
    /// each cycle. It can be gracefully shut down via the `shutdown_rx` channel.
    /// Health check metrics are recorded in the provided metrics object.
    async fn run_periodic_health_checks(
        pool: Pool,
        slot_tracker: Arc<super::deadpool_connection::PoolSlotTracker>,
        name: String,
        interval: std::time::Duration,
        mut shutdown_rx: broadcast::Receiver<()>,
        metrics: Arc<HealthCheckMetrics>,
    ) {
        use tokio::time::sleep;

        if interval.is_zero() {
            info!(
                pool = %name,
                "Periodic health checks disabled (zero keepalive interval)"
            );
            return;
        }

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

            Self::run_health_check_cycle(&pool, &slot_tracker, &name, &metrics).await;
        }

        info!(pool = %name, "Periodic health check task terminated");
    }

    async fn run_health_check_cycle(
        pool: &Pool,
        slot_tracker: &Arc<super::deadpool_connection::PoolSlotTracker>,
        name: &str,
        metrics: &HealthCheckMetrics,
    ) {
        use crate::constants::pool::{
            HEALTH_CHECK_POOL_TIMEOUT_MS, MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE,
        };
        use tokio::time::Duration;

        let status = pool.status();
        if status.available == 0 {
            return;
        }

        debug!(
            pool = %name,
            available = status.available,
            max_check = MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE,
            "Running health check cycle"
        );

        // Check up to MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE idle connections per cycle
        let check_count = std::cmp::min(status.available, MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE);
        let mut checked = 0;
        let mut failed = 0;

        let mut timeouts = managed::Timeouts::new();
        timeouts.wait = Some(Duration::from_millis(HEALTH_CHECK_POOL_TIMEOUT_MS));

        for _ in 0..check_count {
            if pool.status().available == 0 {
                break;
            }
            let Some(lease) = slot_tracker.try_acquire_lease() else {
                break;
            };
            if pool.status().available == 0 {
                drop(lease);
                break;
            }
            if let Ok(conn_obj) = pool.timeout_get(&timeouts).await {
                let mut pooled = PooledConnection::new(conn_obj, lease);
                checked += 1;

                // Perform DATE health check
                if let Err(e) = check_date_response(&mut **pooled).await {
                    failed += 1;
                    warn!(
                        pool = %name,
                        error = %e,
                        "Health check failed, discarding connection"
                    );
                    // Shut down the raw TCP socket so recycle reliably detects it as dead
                    let _ = socket2::SockRef::from(pooled.underlying_tcp_stream())
                        .shutdown(std::net::Shutdown::Both);
                }
                // Drops PooledConnection: retires excess sockets via try_claim_retirement()
                // or returns to deadpool before releasing lease.
                drop(pooled);
            } else {
                drop(lease);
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

    #[cfg(test)]
    async fn run_health_check_cycle_for_test(&self) {
        Self::run_health_check_cycle(
            &self.pool,
            &self.resize_state.slot_tracker,
            self.name(),
            &self.health_check_metrics,
        )
        .await;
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

        {
            let _resize_guard = self.resize_state.lock();
            self.pool.close();
            self.resize_state.slot_tracker.set_target_max_size(0);
            self.resize_state
                .current_max_size
                .store(0, Ordering::Release);
        }
        self.resize_state.slot_tracker.notify_waiters();
        self.stateful_loans.notify_waiters();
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
fn resize_then_drop(
    pool: &Pool,
    current_max_size: &AtomicUsize,
    conn: PooledConnection,
    new_max: usize,
) {
    pool.resize(new_max);
    current_max_size.store(new_max, Ordering::Release);
    shutdown_and_drop(conn);
}

fn shutdown_and_drop(conn: PooledConnection) {
    conn.retire();
}

fn finish_cooldown_and_resize(resize_state: &PoolResizeState, pool: &Pool, name: &str) {
    {
        let _resize_guard = resize_state.lock();
        let (restored_max, remaining) = resize_state.slot_tracker.finish_cooldown();
        resize_state
            .active_cooldowns
            .store(remaining, Ordering::Release);
        if !pool.is_closed() {
            pool.resize(restored_max);
            resize_state
                .current_max_size
                .store(restored_max, Ordering::Release);
            debug!(
                pool = %name,
                restored_max_size = restored_max,
                remaining_cooldowns = remaining,
                "Connection cooldown expired, pool size restored"
            );
        }
    }
    resize_state.slot_tracker.notify_waiters();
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
                Err(crate::connection_error::ConnectionError::SetupTimeout {
                    stage: crate::connection_error::SetupTimeoutStage::Create,
                    ..
                })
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
            Err(crate::connection_error::ConnectionError::SetupTimeout {
                stage: crate::connection_error::SetupTimeoutStage::Create,
                ..
            })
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

    #[tokio::test]
    async fn bounded_slot_wait_expires_full_pool_and_preserves_pinned_timeout() {
        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 1, None);
        let held = provider.checkout_connection_guard().await.unwrap();

        let article_req =
            crate::protocol::RequestContext::parse(b"ARTICLE <slot-wait@example.com>\r\n")
                .expect("valid article request");
        let mode_req = crate::protocol::RequestContext::parse(b"MODE READER\r\n")
            .expect("valid mode reader request");
        assert!(article_req.is_cursor_preserving_pooled());
        assert!(!mode_req.is_cursor_preserving_pooled());

        tokio::time::pause();
        let short_wait = std::time::Duration::from_millis(250);

        for req in [&article_req, &mode_req] {
            let started = tokio::time::Instant::now();
            let err = provider
                .checkout_connection_guard_for_request_with_wait_timeout(req, short_wait)
                .await
                .err()
                .expect("full pool must expire at caller slot-wait limit");
            let elapsed = started.elapsed();
            assert!(
                matches!(
                    err,
                    crate::connection_error::ConnectionError::PoolExhausted { max_size: 1, .. }
                ),
                "expected PoolExhausted, got {err:?}"
            );
            assert!(
                elapsed >= short_wait
                    && elapsed < short_wait + std::time::Duration::from_millis(100),
                "expected expiry near {short_wait:?}, got {elapsed:?}"
            );
            assert!(!provider.has_checkout_waiters());
            assert!(!provider.has_waiting_stateful_borrowers());
            assert_eq!(provider.status_counts().waiting, 0);
        }

        // Pinned checkout (checkout_connection_guard) must still wait up to CONNECTION (10s).
        let pinned_provider = provider.clone();
        let pinned_task =
            tokio::spawn(async move { pinned_provider.checkout_connection_guard().await });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(short_wait + std::time::Duration::from_secs(1)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !pinned_task.is_finished(),
            "pinned checkout must preserve CONNECTION wait timeout"
        );
        tokio::time::advance(crate::constants::timeout::CONNECTION).await;
        let pinned_err = pinned_task
            .await
            .expect("pinned task panicked")
            .err()
            .expect("pinned checkout should expire at CONNECTION");
        assert!(matches!(
            pinned_err,
            crate::connection_error::ConnectionError::PoolExhausted { max_size: 1, .. }
        ));
        assert!(!provider.has_checkout_waiters());
        assert_eq!(provider.status_counts().waiting, 0);

        held.release();
        tokio::time::resume();
        provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .release();
    }

    #[tokio::test]
    async fn bounded_slot_wait_allows_slow_setup_after_waiting_for_slot() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let setup_delay = std::time::Duration::from_secs(3);
        let accepted_count = Arc::new(AtomicUsize::new(0));
        let accepted_for_server = Arc::clone(&accepted_count);
        let (second_accepted_tx, second_accepted_rx) = tokio::sync::oneshot::channel();
        let mut second_accepted_tx = Some(second_accepted_tx);

        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let conn_idx = accepted_for_server.fetch_add(1, Ordering::SeqCst);
                let notify_second = if conn_idx == 1 {
                    second_accepted_tx.take()
                } else {
                    None
                };
                tokio::spawn(async move {
                    if let Some(tx) = notify_second {
                        let _ = tx.send(());
                        // Slow greeting/login exceeding the 200ms slot-wait limit, well under CONNECTION (10s).
                        tokio::time::sleep(setup_delay).await;
                    }
                    let (r, mut w) = stream.into_split();
                    if w.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let reply = match crate::protocol::RequestContext::parse(line.as_bytes())
                            .map(|r| r.kind())
                        {
                            Some(crate::protocol::RequestKind::Mode) => {
                                b"200 reader\r\n".as_slice()
                            }
                            Some(crate::protocol::RequestKind::Compress) => {
                                b"500 unsupported\r\n".as_slice()
                            }
                            Some(crate::protocol::RequestKind::Date) => {
                                b"111 20261212120000\r\n".as_slice()
                            }
                            _ => b"200 ok\r\n".as_slice(),
                        };
                        if w.write_all(reply).await.is_err() {
                            break;
                        }
                        line.clear();
                    }
                });
            }
        });

        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(1)
            .build()
            .unwrap();
        let holder = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let request =
            crate::protocol::RequestContext::parse(b"ARTICLE <slow-after-wait@example.com>\r\n")
                .expect("valid request");

        tokio::time::pause();
        let short_wait = std::time::Duration::from_millis(200);
        let waiter_provider = provider.clone();
        let waiter_req = request.clone_for_background_probe();
        let waiter_task = tokio::spawn(async move {
            waiter_provider
                .checkout_connection_guard_for_request_with_wait_timeout(&waiter_req, short_wait)
                .await
        });

        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(provider.has_checkout_waiters());
        assert!(provider.has_waiting_stateful_borrowers());

        // Advance partway through the slot wait, then retire holder so waiter must create a new connection.
        tokio::time::advance(std::time::Duration::from_millis(100)).await;
        holder.fail_backend();

        tokio::time::timeout(std::time::Duration::from_secs(2), second_accepted_rx)
            .await
            .expect("waiter should wake early and start setup after holder retires")
            .unwrap();

        // Advance past the 200ms slot wait; setup must still be running under CONNECTION (10s).
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !waiter_task.is_finished(),
            "slow setup after acquiring slot must not fail at slot-wait limit"
        );

        // Advance past the 3s setup delay so the backend finishes greeting/setup.
        tokio::time::advance(setup_delay).await;
        let idle = waiter_task
            .await
            .expect("waiter panicked")
            .expect("slow successful setup after wait must return a usable connection");
        assert!(!provider.has_checkout_waiters());
        assert!(!provider.has_waiting_stateful_borrowers());
        assert_eq!(provider.status_counts().waiting, 0);

        tokio::time::resume();
        let mut active = idle.activate();
        active.stream_mut().write_all(b"DATE\r\n").await.unwrap();
        let mut reply = [0u8; 64];
        let n = active.stream_mut().read(&mut reply).await.unwrap();
        assert_eq!(
            crate::protocol::StatusCode::parse(&reply[..n]).map(|code| code.as_u16()),
            Some(111),
            "connection returned after slow setup must remain usable"
        );
        active.mark_response_complete();
        active.complete_success();
        server.abort();
    }

    #[tokio::test]
    async fn bounded_slot_wait_wakes_early_on_release_and_stateful_park() {
        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 1, None);
        let request =
            crate::protocol::RequestContext::parse(b"ARTICLE <early-wake@example.com>\r\n")
                .expect("valid request");

        // 1. Early wake on pooled release.
        let held = provider.checkout_connection_guard().await.unwrap();
        tokio::time::pause();
        let wait = std::time::Duration::from_secs(2);
        let started = tokio::time::Instant::now();
        let waiter_provider = provider.clone();
        let waiter_req = request.clone_for_background_probe();
        let waiter = tokio::spawn(async move {
            waiter_provider
                .checkout_connection_guard_for_request_with_wait_timeout(&waiter_req, wait)
                .await
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(std::time::Duration::from_millis(50)).await;
        held.release();
        let conn = waiter
            .await
            .expect("waiter panicked")
            .expect("early release must satisfy waiting checkout");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "waiter should wake immediately on release, elapsed={:?}",
            started.elapsed()
        );
        assert!(!provider.has_checkout_waiters());
        assert!(!provider.has_waiting_stateful_borrowers());
        conn.release();
        tokio::time::resume();

        // 2. Early wake on idle stateful socket park (AllowIdleStatefulBorrow).
        let stateful_conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut stateful =
            crate::pool::stateful_loan::StatefulConnectionSession::new(stateful_conn);

        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let waiter_provider = provider.clone();
        let waiter_req = request.clone_for_background_probe();
        let waiter = tokio::spawn(async move {
            waiter_provider
                .checkout_connection_guard_for_request_with_wait_timeout(&waiter_req, wait)
                .await
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(provider.has_checkout_waiters());
        assert!(provider.has_waiting_stateful_borrowers());
        tokio::time::advance(std::time::Duration::from_millis(50)).await;
        stateful.park();

        let borrowed = waiter
            .await
            .expect("waiter panicked")
            .expect("parking an idle stateful socket must wake AllowIdleStatefulBorrow waiter");
        assert!(borrowed.is_borrowed_stateful());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "waiter should wake immediately on stateful park, elapsed={:?}",
            started.elapsed()
        );
        assert!(!provider.has_checkout_waiters());
        assert!(!provider.has_waiting_stateful_borrowers());
        borrowed.release();
        stateful.finish(crate::pool::StatefulExitDisposition::RetireClient);
        tokio::time::resume();
    }

    #[tokio::test]
    async fn bounded_slot_wait_rejects_a_release_polled_after_the_deadline() {
        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 1, None);
        let held = provider.checkout_connection_guard().await.unwrap();
        tokio::time::pause();
        let wait = crate::constants::timeout::PROBE_POOL_WAIT;
        let checkout = provider
            .get_pooled_connection_with_wait_deadline(Some(tokio::time::Instant::now() + wait));
        tokio::pin!(checkout);
        assert!(futures::poll!(&mut checkout).is_pending());
        assert!(provider.has_checkout_waiters());

        // Both the timer and the notification are ready on the next poll.
        tokio::time::advance(wait + std::time::Duration::from_millis(1)).await;
        held.release();
        tokio::time::resume();
        assert!(matches!(
            checkout.await,
            Err(crate::connection_error::ConnectionError::PoolExhausted { .. })
        ));
        assert!(!provider.has_checkout_waiters());
        provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .release();
    }

    #[tokio::test]
    async fn bounded_slot_wait_cancellation_balances_waiter_counts() {
        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 1, None);
        let held = provider.checkout_connection_guard().await.unwrap();
        let request = crate::protocol::RequestContext::parse(b"BODY <cancel@example.com>\r\n")
            .expect("valid request");

        tokio::time::pause();
        {
            let fut = provider.checkout_connection_guard_for_request_with_wait_timeout(
                &request,
                std::time::Duration::from_secs(2),
            );
            tokio::pin!(fut);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(20), &mut fut)
                    .await
                    .is_err()
            );
            assert!(provider.has_checkout_waiters());
            assert!(provider.has_waiting_stateful_borrowers());
        }
        assert!(
            !provider.has_checkout_waiters(),
            "cancelled checkout must decrement checkout_waiters"
        );
        assert!(
            !provider.has_waiting_stateful_borrowers(),
            "cancelled AllowIdleStatefulBorrow checkout must decrement waiting_borrowers"
        );
        assert_eq!(provider.status_counts().waiting, 0);

        held.release();
        tokio::time::resume();
        provider
            .checkout_connection_guard_for_request_with_wait_timeout(
                &request,
                std::time::Duration::ZERO,
            )
            .await
            .expect("freed slot must be usable after cancelled waiter")
            .release();
    }

    #[tokio::test]
    async fn zero_wait_checkout_handles_full_empty_slow_setup_and_parked_stateful() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let request =
            crate::protocol::RequestContext::parse(b"ARTICLE <zero-wait@example.com>\r\n")
                .expect("valid request");

        // 1. Empty pool with slow setup: zero slot wait still acquires the free slot and finishes setup under CONNECTION.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
        let slow_server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let _ = accepted_tx.send(());
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                let (r, mut w) = stream.into_split();
                if w.write_all(b"200 Ready\r\n").await.is_err() {
                    return;
                }
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let reply = match crate::protocol::RequestContext::parse(line.as_bytes())
                        .map(|r| r.kind())
                    {
                        Some(crate::protocol::RequestKind::Compress) => {
                            b"500 unsupported\r\n".as_slice()
                        }
                        _ => b"200 ok\r\n".as_slice(),
                    };
                    if w.write_all(reply).await.is_err() {
                        break;
                    }
                    line.clear();
                }
            }
        });
        let slow_provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(1)
            .build()
            .unwrap();
        tokio::time::pause();
        let p = slow_provider.clone();
        let req = request.clone_for_background_probe();
        let zero_wait_create = tokio::spawn(async move {
            p.checkout_connection_guard_for_request_with_wait_timeout(
                &req,
                std::time::Duration::ZERO,
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), accepted_rx)
            .await
            .expect("zero-wait checkout on empty pool should start connection setup")
            .unwrap();
        tokio::time::advance(
            std::time::Duration::from_secs(2) + std::time::Duration::from_millis(10),
        )
        .await;
        let conn = zero_wait_create
            .await
            .expect("zero-wait task panicked")
            .expect("zero-wait checkout must succeed when a slot is free even with slow setup");
        conn.release();
        tokio::time::resume();
        slow_server.abort();

        // 2. Full pool without parked stateful socket -> immediate PoolExhausted, zero waiters.
        let fast_addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(fast_addr, 1, None);
        let held = provider.checkout_connection_guard().await.unwrap();
        let err = provider
            .checkout_connection_guard_for_request_with_wait_timeout(
                &request,
                std::time::Duration::ZERO,
            )
            .await
            .err()
            .expect("full pool with zero wait must fail immediately");
        assert!(matches!(
            err,
            crate::connection_error::ConnectionError::PoolExhausted { max_size: 1, .. }
        ));
        assert!(!provider.has_checkout_waiters());
        assert!(!provider.has_waiting_stateful_borrowers());
        held.release();

        // 3. Full pool with an already-parked stateful socket -> immediate borrow succeeds.
        let stateful_conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut stateful =
            crate::pool::stateful_loan::StatefulConnectionSession::new(stateful_conn);
        stateful.park();
        let borrowed = provider
            .checkout_connection_guard_for_request_with_wait_timeout(
                &request,
                std::time::Duration::ZERO,
            )
            .await
            .expect("zero-wait AllowIdleStatefulBorrow must borrow an already-parked socket");
        assert!(borrowed.is_borrowed_stateful());
        borrowed.release();
        stateful.finish(crate::pool::StatefulExitDisposition::RetireClient);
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
        reader.read_line(&mut line).await.unwrap();
        if line.trim() == "MODE READER" {
            write.write_all(b"200 Posting allowed\r\n").await.unwrap();
            line.clear();
        }
        if line.is_empty() {
            tokio::select! {
                read = reader.read_line(&mut line) => {
                    assert!(read.expect("auth command read") > 0, "backend closed before AUTHINFO");
                }
                _ = &mut task => panic!("checkout finished before AUTHINFO USER"),
            }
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
    fn test_provider_is_plain_tcp_reflects_effective_tls_policy() {
        let plain_default = DeadpoolConnectionProvider::builder("localhost", 119)
            .build()
            .unwrap();
        assert!(plain_default.is_plain_tcp());

        let tls_disabled = DeadpoolConnectionProvider::builder("localhost", 119)
            .tls_config(TlsConfig::builder().enabled(false).build())
            .build()
            .unwrap();
        assert!(tls_disabled.is_plain_tcp());

        let tls_enabled = DeadpoolConnectionProvider::builder("localhost", 563)
            .tls_config(
                TlsConfig::builder()
                    .enabled(true)
                    .verify_cert(false)
                    .build(),
            )
            .build()
            .unwrap();
        assert!(!tls_enabled.is_plain_tcp());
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
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = tokio::io::BufReader::new(read_half);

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
        let slot_tracker = Arc::clone(&pool.manager().slot_tracker);

        DeadpoolConnectionProvider {
            pool,
            name: Arc::from(format!("test-{}", addr.port())),
            stat_missing: StatMissingPolicy::Disabled,
            shutdown_tx: None,
            health_check_metrics: Arc::new(crate::pool::health_check::HealthCheckMetrics::new()),
            resize_state: Arc::new(PoolResizeState::new(
                max_size,
                slot_tracker,
                std::time::Duration::ZERO,
            )),
            replacement_cooldown: cooldown,
            is_shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stateful_loans: Arc::new(StatefulLoanRegistry::default()),
            checkout_waiters: Arc::new(CheckoutWaiters::default()),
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
        assert_eq!(provider.max_size(), max_size - 1);
        assert_eq!(
            provider
                .resize_state
                .active_cooldowns
                .load(Ordering::Acquire),
            1
        );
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

    #[tokio::test]
    async fn speculative_checkout_preserves_the_only_warm_socket() {
        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 2, None);
        provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .release();
        assert!(matches!(
            provider.try_checkout_spare_connection_guard(0).await,
            Err(crate::connection_error::ConnectionError::PoolExhausted { .. })
        ));
        assert_eq!(provider.status_counts().available, 1);
        assert_eq!(provider.status_counts().size, 1);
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
        assert_eq!(
            provider
                .resize_state
                .active_cooldowns
                .load(Ordering::Acquire),
            0
        );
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
        assert_eq!(
            provider
                .resize_state
                .active_cooldowns
                .load(Ordering::Acquire),
            0
        );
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
        assert_eq!(
            provider
                .resize_state
                .active_cooldowns
                .load(Ordering::Acquire),
            1
        );

        // Wait for the cooldown timer to restore the pool
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        assert_eq!(
            provider.pool.status().max_size,
            max_size,
            "Pool max_size should be restored after cooldown expires"
        );
        assert_eq!(
            provider
                .resize_state
                .active_cooldowns
                .load(Ordering::Acquire),
            0
        );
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
        assert_eq!(
            provider
                .resize_state
                .active_cooldowns
                .load(Ordering::Acquire),
            0
        );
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

    #[tokio::test]
    async fn wait_and_borrow_wakes_when_transient_available_slot_is_consumed_or_cancelled() {
        use crate::pool::{StatefulConnectionSession, StatefulExitDisposition};
        use std::future::Future;
        use std::sync::atomic::AtomicBool;
        use std::task::{Context, Poll, Wake, Waker};

        struct FlagWaker(AtomicBool);

        impl Wake for FlagWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 2, None);

        // Park slot #1 as stateful and leave slot #2 idle in deadpool (available == 1, size == 2).
        let stateful_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut session = StatefulConnectionSession::new(stateful_guard);
        session.park();

        let conn2 = provider.pool.get().await.unwrap();
        drop(conn2);
        assert_eq!(provider.status_counts().available, 1);
        assert!(!provider.can_borrow_parked_stateful());

        // Case 1: wait_and_borrow sleeps while available > 0, then wakes when get_pooled_connection
        // consumes the idle deadpool slot and exits with Ok.
        {
            let woken = Arc::new(FlagWaker(AtomicBool::new(false)));
            let waker = Waker::from(Arc::clone(&woken));
            let mut cx = Context::from_waker(&waker);
            let mut wait_fut = Box::pin(provider.stateful_loans().wait_and_borrow(&provider));
            assert!(matches!(wait_fut.as_mut().poll(&mut cx), Poll::Pending));
            assert!(!woken.0.load(Ordering::SeqCst));

            let held = provider.get_pooled_connection().await.unwrap();
            assert!(provider.can_borrow_parked_stateful());
            assert!(
                woken.0.load(Ordering::SeqCst),
                "StatefulLoanWakeGuard must wake wait_and_borrow when last idle slot is consumed"
            );

            let Poll::Ready(borrowed) = wait_fut.as_mut().poll(&mut cx) else {
                panic!("wait_and_borrow must borrow parked slot after wake");
            };
            borrowed.release();
            drop(held);
            assert_eq!(provider.status_counts().available, 1);
        }

        // Case 2: wait_and_borrow sleeps while available > 0; another caller consumes the idle
        // deadpool slot directly and a concurrent get_pooled_connection future is dropped/cancelled
        // while the pool is saturated -> drop guard must wake wait_and_borrow.
        {
            let woken = Arc::new(FlagWaker(AtomicBool::new(false)));
            let waker = Waker::from(Arc::clone(&woken));
            let mut cx = Context::from_waker(&waker);
            let mut wait_fut = Box::pin(provider.stateful_loans().wait_and_borrow(&provider));
            assert!(matches!(wait_fut.as_mut().poll(&mut cx), Poll::Pending));
            assert!(!woken.0.load(Ordering::SeqCst));

            let held = provider.pool.get().await.unwrap();
            assert!(provider.can_borrow_parked_stateful());
            assert!(
                !woken.0.load(Ordering::SeqCst),
                "direct pool.get() must not wake wait_and_borrow"
            );

            let mut stalled_get = Box::pin(provider.get_pooled_connection());
            let mut noop_cx = Context::from_waker(Waker::noop());
            assert!(matches!(
                stalled_get.as_mut().poll(&mut noop_cx),
                Poll::Pending
            ));
            assert!(!woken.0.load(Ordering::SeqCst));
            drop(stalled_get);

            assert!(
                woken.0.load(Ordering::SeqCst),
                "dropping cancelled get_pooled_connection must wake wait_and_borrow"
            );

            let Poll::Ready(borrowed) = wait_fut.as_mut().poll(&mut cx) else {
                panic!("wait_and_borrow must borrow parked slot after cancellation wake");
            };
            borrowed.release();
            drop(held);
        }

        session.reclaim().await.unwrap();
        session.finish(StatefulExitDisposition::RetireClient);
    }

    #[tokio::test]
    async fn non_saturated_creation_does_not_notify_checkout_waiters() {
        use std::future::Future;
        use std::sync::atomic::AtomicBool;
        use std::task::{Context, Poll, Wake, Waker};

        struct FlagWaker(AtomicBool);

        impl Wake for FlagWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(2)
            .build()
            .unwrap();

        let accept_task = tokio::spawn(async move {
            // Connection 1: handle greeting + setup handshake so checkout #1 succeeds.
            let (s1, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = s1.into_split();
            let s1_task = tokio::spawn(async move {
                let mut reader = tokio::io::BufReader::new(read_half);
                write_half.write_all(b"200 Ready\r\n").await.unwrap();
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let cmd = line.trim().to_ascii_uppercase();
                    if cmd == "COMPRESS DEFLATE" {
                        let _ = write_half.write_all(b"500 Not supported\r\n").await;
                    } else if cmd.get(..4) == Some("MODE") {
                        let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                    } else {
                        let _ = write_half.write_all(b"200 OK\r\n").await;
                    }
                    line.clear();
                }
            });
            // Connection 2: withhold greeting so Manager::create() returns Poll::Pending.
            let (s2, _) = listener.accept().await.unwrap();
            (s1_task, s2)
        });

        let held1 = provider.get_pooled_connection().await.unwrap();

        let lease_woken = Arc::new(FlagWaker(AtomicBool::new(false)));
        let lease_waker = Waker::from(Arc::clone(&lease_woken));
        let mut lease_cx = Context::from_waker(&lease_waker);
        let mut release_notified = Box::pin(provider.idle_lease_release_notified());
        assert!(matches!(
            release_notified.as_mut().poll(&mut lease_cx),
            Poll::Pending
        ));

        let mut pending_create = Box::pin(provider.get_pooled_connection());
        let mut noop_cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            pending_create.as_mut().poll(&mut noop_cx),
            Poll::Pending
        ));
        assert!(
            !provider.has_checkout_waiters(),
            "non-saturated Manager::create() must not register a checkout waiter"
        );
        assert!(
            !lease_woken.0.load(Ordering::SeqCst),
            "non-saturated Manager::create() must not evict retained idle leases"
        );

        // Now saturate the pool (users = 3 > max_size = 2); a saturated caller must notify.
        let mut saturated_waiter = Box::pin(provider.get_pooled_connection());
        assert!(matches!(
            saturated_waiter.as_mut().poll(&mut noop_cx),
            Poll::Pending
        ));
        assert!(
            provider.has_checkout_waiters(),
            "saturated checkout must register a checkout waiter"
        );
        assert!(
            lease_woken.0.load(Ordering::SeqCst),
            "saturated checkout must notify retained idle leases"
        );

        drop(saturated_waiter);
        drop(pending_create);
        drop(held1);
        let (s1_task, _s2) = accept_task.await.unwrap();
        s1_task.abort();
    }

    #[tokio::test]
    async fn backpressure_wait_guard_wakes_idle_lease_without_checkout_waiters() {
        use std::future::Future;
        use std::sync::atomic::AtomicBool;
        use std::task::{Context, Poll, Wake, Waker};

        struct FlagWaker(AtomicBool);

        impl Wake for FlagWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", 119)
            .max_connections(1)
            .build()
            .unwrap();

        let lease_woken = Arc::new(FlagWaker(AtomicBool::new(false)));
        let lease_waker = Waker::from(Arc::clone(&lease_woken));
        let mut lease_cx = Context::from_waker(&lease_waker);
        let mut release_notified = Box::pin(provider.idle_lease_release_notified());
        assert!(matches!(
            release_notified.as_mut().poll(&mut lease_cx),
            Poll::Pending
        ));
        assert!(!provider.has_checkout_waiters());
        assert!(!provider.has_lease_waiters());

        let guard = provider.enter_backpressure_wait();
        assert!(
            !provider.has_checkout_waiters(),
            "backpressure waiters must stay distinct from pool checkout waiters"
        );
        assert!(
            provider.has_lease_waiters(),
            "backpressure waiters must trigger retained lease release"
        );
        assert!(
            lease_woken.0.load(Ordering::SeqCst),
            "entering backpressure wait must notify retained idle leases"
        );
        assert!(matches!(
            release_notified.as_mut().poll(&mut lease_cx),
            Poll::Ready(())
        ));

        drop(guard);
        assert!(!provider.has_lease_waiters());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn single_slot_release_wakes_only_one_checkout_waiter() {
        use std::future::Future;
        use std::sync::atomic::AtomicBool;
        use std::task::{Context, Poll, Wake, Waker};

        struct FlagWaker(AtomicBool);

        impl Wake for FlagWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 1, None);
        let held = provider.get_pooled_connection().await.unwrap();

        let slot_tracker = &provider.resize_state.slot_tracker;
        let mut flags = Vec::new();
        let mut futures = Vec::new();
        for _ in 0..4 {
            let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
            let waker = Waker::from(Arc::clone(&flag));
            let mut cx = Context::from_waker(&waker);
            let mut notified = Box::pin(slot_tracker.notified());
            assert!(matches!(notified.as_mut().poll(&mut cx), Poll::Pending));
            flags.push(flag);
            futures.push(notified);
        }

        drop(held);

        let woken_count = flags
            .iter()
            .filter(|flag| flag.0.load(Ordering::SeqCst))
            .count();
        assert_eq!(
            woken_count, 1,
            "dropping a single slot lease must wake only one queued waiter"
        );
        let mut ready_count = 0;
        for (notified, flag) in futures.iter_mut().zip(flags.iter()) {
            let waker = Waker::from(Arc::clone(flag));
            let mut cx = Context::from_waker(&waker);
            if matches!(notified.as_mut().poll(&mut cx), Poll::Ready(())) {
                ready_count += 1;
            }
        }
        assert_eq!(ready_count, 1);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn expired_slot_waiter_relays_notify_one_to_live_waiter() {
        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 1, None);
        let held = provider.get_pooled_connection().await.unwrap();

        tokio::time::pause();
        let now = tokio::time::Instant::now();
        let short_deadline = now + std::time::Duration::from_millis(50);
        let long_deadline = now + std::time::Duration::from_secs(5);

        let p1 = provider.clone();
        let expired_waiter = tokio::spawn(async move {
            p1.get_pooled_connection_with_wait_deadline(Some(short_deadline))
                .await
        });
        // Ensure expired_waiter queues ahead of live_waiter on slot_tracker.notify.
        while !provider.has_checkout_waiters() {
            tokio::task::yield_now().await;
        }

        let p2 = provider.clone();
        let live_waiter = tokio::spawn(async move {
            p2.get_pooled_connection_with_wait_deadline(Some(long_deadline))
                .await
        });
        while provider.checkout_waiters.count.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }

        // Advance past short_deadline and release the single held connection in the
        // same step so the expired head waiter receives the notify_one() wakeup.
        tokio::time::advance(std::time::Duration::from_millis(60)).await;
        drop(held);

        let expired_res = expired_waiter.await.unwrap();
        assert!(
            matches!(
                expired_res,
                Err(crate::connection_error::ConnectionError::PoolExhausted { .. })
            ),
            "expired waiter must reject late release, got {expired_res:?}"
        );

        let live_conn = tokio::time::timeout(std::time::Duration::from_secs(1), live_waiter)
            .await
            .expect("live waiter must receive relayed notify_one() wakeup")
            .unwrap()
            .expect("live waiter must acquire the released connection");
        drop(live_conn);
    }

    #[tokio::test]
    async fn wait_and_borrow_does_not_wake_uncontended_stateful_until_saturated() {
        use std::future::Future;
        use std::sync::atomic::AtomicBool;
        use std::task::{Context, Poll, Wake, Waker};

        struct FlagWaker(AtomicBool);

        impl Wake for FlagWaker {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 2, None);

        // Hold slot #1 (representing an active/idle uncontended stateful session)
        // and leave slot #2 idle in deadpool (`available == 1`, `size == 2`).
        let _stateful_slot = provider.get_pooled_connection().await.unwrap();
        let idle_slot = provider.pool.get().await.unwrap();
        drop(idle_slot);
        assert!(!provider.can_borrow_parked_stateful());

        let woken = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&woken));
        let mut cx = Context::from_waker(&waker);
        let mut arrived_notified = Box::pin(provider.stateful_loans().borrower_arrived_notified());
        assert!(matches!(
            arrived_notified.as_mut().poll(&mut cx),
            Poll::Pending
        ));

        let mut wait_fut = Box::pin(provider.stateful_loans().wait_and_borrow(&provider));
        let mut noop_cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            wait_fut.as_mut().poll(&mut noop_cx),
            Poll::Pending
        ));
        assert!(
            !woken.0.load(Ordering::SeqCst),
            "wait_and_borrow must not wake uncontended stateful sessions while an idle slot exists"
        );

        // Consuming the last idle slot saturates the pool; StatefulLoanWakeGuard must wake
        // the uncontended stateful session via borrower_arrived_notify.
        let _held2 = provider.get_pooled_connection().await.unwrap();
        assert!(provider.can_borrow_parked_stateful());
        assert!(
            woken.0.load(Ordering::SeqCst),
            "StatefulLoanWakeGuard must wake waiting stateful sessions when pool becomes saturated"
        );
    }

    #[tokio::test]
    async fn concurrent_cooldown_and_clear_keep_current_max_size_consistent() {
        let addr = spawn_mock_nntp_server().await;
        let provider = provider_with_cooldown(addr, 6, Some(std::time::Duration::from_millis(25)));

        let mut conns = Vec::new();
        for _ in 0..6 {
            conns.push(provider.get_pooled_connection().await.unwrap());
        }
        let idle = conns.pop().unwrap();
        drop(idle);

        let handle = tokio::runtime::Handle::current();
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for conn in conns.drain(..3) {
            let p = provider.clone();
            let b = Arc::clone(&barrier);
            let h = handle.clone();
            handles.push(std::thread::spawn(move || {
                let _enter = h.enter();
                b.wait();
                p.remove_with_cooldown(conn);
            }));
        }
        {
            let p = provider.clone();
            let b = Arc::clone(&barrier);
            let h = handle.clone();
            handles.push(std::thread::spawn(move || {
                let _enter = h.enter();
                b.wait();
                p.clear_idle_connections();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        assert_eq!(provider.max_size(), provider.pool.status().max_size);

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(provider.max_size(), 6);
        assert_eq!(provider.pool.status().max_size, 6);
    }

    mod prop_tests {
        use super::*;
        use crate::pool::connection_guard::ConnectionGuard;
        use proptest::prelude::*;
        use std::collections::VecDeque;
        use std::sync::atomic::AtomicBool;
        use tokio::net::TcpListener;

        #[derive(Clone, Debug)]
        enum PoolOp {
            AcquireBlocking,
            AcquireZeroWait,
            CompleteSuccess(usize),
            FailBackend(usize),
            FailClient(usize),
            CancelWaitingOrSetup(usize),
            ReleaseStalledSetup,
            ShrinkTarget(usize),
            GrowTarget(usize),
            ClearIdle,
            WaitCooldown,
        }

        async fn spawn_controllable_nntp_server(
            stall_greetings: Arc<AtomicBool>,
            release_notify: Arc<tokio::sync::Notify>,
        ) -> std::net::SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let stall = Arc::clone(&stall_greetings);
                    let notify = Arc::clone(&release_notify);
                    tokio::spawn(async move {
                        let (read_half, mut write_half) = stream.into_split();
                        let mut reader = tokio::io::BufReader::new(read_half);
                        if stall.load(Ordering::Acquire) {
                            notify.notified().await;
                        }
                        if write_half.write_all(b"200 mock\r\n").await.is_err() {
                            return;
                        }
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            let cmd = line.trim().to_ascii_uppercase();
                            if cmd == "COMPRESS DEFLATE" {
                                let _ = write_half.write_all(b"500 Not supported\r\n").await;
                            } else if cmd.get(..4) == Some("MODE") {
                                let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                            } else if cmd.get(..4) == Some("QUIT") {
                                let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                break;
                            } else if cmd.get(..4) == Some("DATE") {
                                let _ = write_half.write_all(b"111 20240101000000\r\n").await;
                            } else {
                                let _ = write_half.write_all(b"200 OK\r\n").await;
                            }
                            line.clear();
                        }
                    });
                }
            });
            addr
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn prop_pool_slot_accounting_across_checkouts_cooldowns_resizes_and_cancellations(
                initial_max in 2usize..=6,
                ops in prop::collection::vec(
                    prop_oneof![
                        3 => Just(PoolOp::AcquireBlocking),
                        2 => Just(PoolOp::AcquireZeroWait),
                        3 => any::<usize>().prop_map(PoolOp::CompleteSuccess),
                        2 => any::<usize>().prop_map(PoolOp::FailBackend),
                        2 => any::<usize>().prop_map(PoolOp::FailClient),
                        2 => any::<usize>().prop_map(PoolOp::CancelWaitingOrSetup),
                        1 => Just(PoolOp::ReleaseStalledSetup),
                        2 => (1usize..=6).prop_map(PoolOp::ShrinkTarget),
                        2 => (2usize..=8).prop_map(PoolOp::GrowTarget),
                        1 => Just(PoolOp::ClearIdle),
                        1 => Just(PoolOp::WaitCooldown),
                    ],
                    10..=32,
                ),
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let stall = Arc::new(AtomicBool::new(false));
                    let release_notify = Arc::new(tokio::sync::Notify::new());
                    let addr = spawn_controllable_nntp_server(
                        Arc::clone(&stall),
                        Arc::clone(&release_notify),
                    )
                    .await;
                    let cooldown = std::time::Duration::from_millis(12);
                    let provider = provider_with_cooldown(addr, initial_max, Some(cooldown));

                    let mut held: VecDeque<ConnectionGuard> = VecDeque::new();
                    let mut pending_tasks: VecDeque<
                        tokio::task::JoinHandle<
                            Result<
                                crate::pool::connection_guard::IdleConnection,
                                crate::connection_error::ConnectionError,
                            >,
                        >,
                    > = VecDeque::new();
                    let mut target_max = initial_max;
                    let mut drain_ceiling = initial_max;

                    for op in ops {
                        // Collect any pending tasks that finished naturally.
                        let mut still_pending = VecDeque::new();
                        while let Some(task) = pending_tasks.pop_front() {
                            if task.is_finished() {
                                if let Ok(Ok(idle)) = task.await {
                                    held.push_back(idle.activate());
                                }
                            } else {
                                still_pending.push_back(task);
                            }
                        }
                        pending_tasks = still_pending;

                        match op {
                            PoolOp::AcquireBlocking => {
                                // Stall greeting briefly when capacity exists so setups can overlap with resizes/cancellations.
                                stall.store(true, Ordering::Release);
                                let p = provider.clone();
                                let handle = tokio::spawn(async move {
                                    p.checkout_connection_guard().await
                                });
                                pending_tasks.push_back(handle);
                                for _ in 0..4 {
                                    tokio::task::yield_now().await;
                                }
                                stall.store(false, Ordering::Release);
                            }
                            PoolOp::AcquireZeroWait => {
                                stall.store(false, Ordering::Release);
                                let acct_before = provider.slot_accounting();
                                let expect_admitted = acct_before.live + acct_before.in_setup
                                    <= acct_before.effective_max_size
                                    && held.len() + acct_before.in_setup
                                        < acct_before.effective_max_size;
                                let wait_budget = if expect_admitted {
                                    crate::constants::timeout::CONNECTION
                                } else {
                                    std::time::Duration::from_millis(200)
                                };
                                let res = tokio::time::timeout(
                                    wait_budget,
                                    provider.try_checkout_connection_guard(),
                                )
                                .await
                                .expect("zero-wait checkout must not hang beyond setup deadline");
                                match res {
                                    Ok(idle) => {
                                        prop_assert!(
                                            expect_admitted,
                                            "zero-wait checkout succeeded when saturated/cooling/shrunk: before={:?}, held={}, target_max={}",
                                            acct_before,
                                            held.len(),
                                            target_max
                                        );
                                        held.push_back(idle.activate());
                                    }
                                    Err(crate::connection_error::ConnectionError::PoolExhausted { .. }) => {
                                        prop_assert!(
                                            !expect_admitted,
                                            "zero-wait checkout unexpectedly rejected when capacity available: before={:?}, held={}, target_max={}",
                                            acct_before,
                                            held.len(),
                                            target_max
                                        );
                                    }
                                    Err(other) => {
                                        prop_assert!(false, "unexpected zero-wait checkout error: {}", other);
                                    }
                                }
                            }
                            PoolOp::CompleteSuccess(idx) => {
                                if !held.is_empty() {
                                    let pos = idx % held.len();
                                    let mut guard = held.remove(pos).unwrap();
                                    let _ = guard.stream_mut();
                                    guard.mark_response_complete();
                                    guard.complete_success();
                                    tokio::task::yield_now().await;
                                }
                            }
                            PoolOp::FailBackend(idx) => {
                                if !held.is_empty() {
                                    let pos = idx % held.len();
                                    let guard = held.remove(pos).unwrap();
                                    guard.fail_backend();
                                    tokio::task::yield_now().await;
                                }
                            }
                            PoolOp::FailClient(idx) => {
                                if !held.is_empty() {
                                    let pos = idx % held.len();
                                    let guard = held.remove(pos).unwrap();
                                    guard.fail_client();
                                    tokio::task::yield_now().await;
                                }
                            }
                            PoolOp::CancelWaitingOrSetup(idx) => {
                                if !pending_tasks.is_empty() {
                                    let pos = idx % pending_tasks.len();
                                    let task = pending_tasks.remove(pos).unwrap();
                                    task.abort();
                                    let _ = task.await;
                                    tokio::task::yield_now().await;
                                }
                            }
                            PoolOp::ReleaseStalledSetup => {
                                stall.store(false, Ordering::Release);
                                release_notify.notify_waiters();
                                for _ in 0..8 {
                                    tokio::task::yield_now().await;
                                }
                            }
                            PoolOp::ShrinkTarget(n) => {
                                let new_target = n.min(target_max).max(1);
                                let acct_before = provider.slot_accounting();
                                target_max = new_target;
                                provider.shrink_target(new_target);
                                let acct_after = provider.slot_accounting();
                                drain_ceiling = target_max
                                    .max(acct_before.live + acct_before.in_setup + acct_before.cooling)
                                    .max(acct_after.effective_max_size + acct_after.cooling);
                                tokio::task::yield_now().await;
                            }
                            PoolOp::GrowTarget(n) => {
                                let new_target = n.max(target_max);
                                target_max = new_target;
                                drain_ceiling = drain_ceiling.max(target_max);
                                provider.grow_target(new_target);
                                release_notify.notify_waiters();
                                for _ in 0..4 {
                                    tokio::task::yield_now().await;
                                }
                            }
                            PoolOp::ClearIdle => {
                                provider.clear_idle_connections();
                            }
                            PoolOp::WaitCooldown => {
                                release_notify.notify_waiters();
                                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                            }
                        }

                        // Drain finished tasks after step.
                        let mut next_pending = VecDeque::new();
                        while let Some(task) = pending_tasks.pop_front() {
                            if task.is_finished() {
                                if let Ok(Ok(idle)) = task.await {
                                    held.push_back(idle.activate());
                                }
                            } else {
                                next_pending.push_back(task);
                            }
                        }
                        pending_tasks = next_pending;

                        let acct = provider.slot_accounting();
                        prop_assert_eq!(acct.target_max_size, target_max);
                        prop_assert!(
                            acct.effective_max_size >= 1,
                            "effective_max_size must remain >= 1: {:?}",
                            acct
                        );
                        let effective_floor_ceiling = acct.effective_max_size + acct.cooling;
                        if acct.live + acct.in_setup + acct.cooling <= target_max
                            && effective_floor_ceiling <= target_max
                        {
                            drain_ceiling = target_max;
                        }
                        let allowed_ceiling = drain_ceiling.max(effective_floor_ceiling);
                        prop_assert!(
                            acct.live + acct.in_setup + acct.cooling <= allowed_ceiling,
                            "slot accounting overflow: {:?} > allowed_ceiling={} (drain_ceiling={}, target={}, held={})",
                            acct,
                            allowed_ceiling,
                            drain_ceiling,
                            target_max,
                            held.len()
                        );
                    }

                    // Release any stalled greetings, cancel pending, return held, wait cooldowns -> zero leaked slots!
                    stall.store(false, Ordering::Release);
                    release_notify.notify_waiters();
                    for task in pending_tasks {
                        task.abort();
                        let _ = task.await;
                    }
                    while let Some(mut guard) = held.pop_front() {
                        let _ = guard.stream_mut();
                        guard.mark_response_complete();
                        guard.complete_success();
                    }
                    // The cooldown clock starts when Tokio first polls the task.
                    // Subscribe before checking so the final restoration can't be missed.
                    let drained = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                        loop {
                            let changed = provider.resize_state.slot_tracker.notified();
                            if provider.slot_accounting().cooling == 0 {
                                break;
                            }
                            changed.await;
                        }
                    }).await;
                    prop_assert!(drained.is_ok(), "timed out draining cooldowns");
                    provider.clear_idle_connections();

                    let final_acct = provider.slot_accounting();
                    prop_assert_eq!(final_acct.in_setup, 0, "cancelled/completed setups leaked in_setup");
                    prop_assert_eq!(final_acct.cooling, 0, "cooldowns leaked");
                    prop_assert_eq!(final_acct.live, 0, "idle/checked-out connections leaked after clear");
                    prop_assert_eq!(final_acct.effective_max_size, target_max);

                    // Verify pool is still usable up to target_max after all drains/cooldowns.
                    let conn = tokio::time::timeout(
                        std::time::Duration::from_millis(200),
                        provider.try_checkout_connection_guard(),
                    )
                    .await
                    .expect("zero-wait checkout after drain must not block")
                    .expect("pool must accept checkout once cooling/shrink waits drain");
                    conn.release();
                    Ok(())
                })?;
            }
        }
    }

    #[derive(Debug, Clone)]
    enum IdleEvictionOp {
        PrewarmOne,
        ExchangePooled,
        HoldCheckedOut,
        ReturnCheckedOut(usize),
        ParkStateful,
        HealthCheck,
        AdvanceSecs(u64),
        EvictIdle,
    }

    fn idle_eviction_op_strategy() -> impl proptest::strategy::Strategy<Value = IdleEvictionOp> {
        use proptest::prelude::*;
        prop_oneof![
            3 => Just(IdleEvictionOp::PrewarmOne),
            4 => Just(IdleEvictionOp::ExchangePooled),
            2 => Just(IdleEvictionOp::HoldCheckedOut),
            2 => (0usize..4).prop_map(IdleEvictionOp::ReturnCheckedOut),
            1 => Just(IdleEvictionOp::ParkStateful),
            3 => Just(IdleEvictionOp::HealthCheck),
            4 => (1u64..=6).prop_map(IdleEvictionOp::AdvanceSecs),
            4 => Just(IdleEvictionOp::EvictIdle),
        ]
    }

    async fn spawn_nntp_exchange_server() -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    if write_half.write_all(b"200 ready\r\n").await.is_err() {
                        return;
                    }
                    let mut reader = tokio::io::BufReader::new(read_half);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let cmd = line.trim();
                                if cmd.eq_ignore_ascii_case("DATE") {
                                    if write_half
                                        .write_all(b"111 20260101000000\r\n")
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                } else if cmd.eq_ignore_ascii_case("MODE READER") {
                                    if write_half.write_all(b"200 mode reader\r\n").await.is_err() {
                                        break;
                                    }
                                } else if cmd.eq_ignore_ascii_case("COMPRESS DEFLATE") {
                                    if write_half
                                        .write_all(b"503 not supported\r\n")
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                } else if cmd.eq_ignore_ascii_case("QUIT") {
                                    let _ = write_half.write_all(b"205 bye\r\n").await;
                                    break;
                                } else if write_half
                                    .write_all(b"223 0 <msg@test>\r\n")
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });
        (port, handle)
    }

    async fn run_stat_exchange(guard: &mut crate::pool::ConnectionGuard) {
        let stream = guard.stream_mut();
        stream.write_all(b"STAT <msg@test>\r\n").await.unwrap();
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0);
        guard.mark_response_complete();
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

        #[test]
        fn prop_idle_backend_eviction_vs_exchanges_health_checks_and_zero_timeouts(
            timeout_secs in proptest::prop_oneof![proptest::strategy::Just(0u64), 3u64..=10],
            ops in proptest::collection::vec(idle_eviction_op_strategy(), 4..18),
        ) {
            use proptest::prelude::*;
            use std::collections::VecDeque;

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();

            rt.block_on(async move {
                let (port, server_handle) = spawn_nntp_exchange_server().await;
                let max_size = 5usize;
                let timeout = if timeout_secs == 0 {
                    std::time::Duration::ZERO
                } else {
                    std::time::Duration::from_millis(timeout_secs * 1000 + 500)
                };
                let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .name("idle-evict-prop")
                    .max_connections(max_size)
                    .backend_idle_timeout(timeout)
                    .build()
                    .unwrap();

                tokio::time::pause();

                let mut pooled_last_exchange: VecDeque<tokio::time::Instant> = VecDeque::new();
                let mut held: Vec<crate::pool::ConnectionGuard> = Vec::new();
                let mut parked_sessions: Vec<
                    crate::pool::stateful_loan::StatefulConnectionSession,
                > = Vec::new();

                for (step, op) in ops.into_iter().enumerate() {
                    match op {
                        IdleEvictionOp::PrewarmOne => {
                            if provider.slot_accounting().live < max_size {
                                tokio::time::resume();
                                let existing_count = pooled_last_exchange.len();
                                let mut existing = Vec::with_capacity(existing_count);
                                for _ in 0..existing_count {
                                    existing.push(provider.get_pooled_connection().await.unwrap());
                                }
                                let fresh = provider.get_pooled_connection().await.unwrap();
                                tokio::time::pause();
                                let created_at = tokio::time::Instant::now();
                                drop(existing);
                                drop(fresh);
                                pooled_last_exchange.push_back(created_at);
                            }
                        }
                        IdleEvictionOp::ExchangePooled => {
                            if !pooled_last_exchange.is_empty()
                                || provider.slot_accounting().live < max_size
                            {
                                tokio::time::resume();
                                let idle = provider
                                    .try_checkout_connection_guard()
                                    .await
                                    .unwrap();
                                let mut guard = idle.activate();
                                run_stat_exchange(&mut guard).await;
                                tokio::time::pause();
                                let now = tokio::time::Instant::now();
                                let _ = pooled_last_exchange.pop_front();
                                guard.complete_success();
                                pooled_last_exchange.push_back(now);
                            }
                        }
                        IdleEvictionOp::HoldCheckedOut => {
                            if !pooled_last_exchange.is_empty()
                                || provider.slot_accounting().live < max_size
                            {
                                tokio::time::resume();
                                let idle = provider
                                    .try_checkout_connection_guard()
                                    .await
                                    .unwrap();
                                tokio::time::pause();
                                let _ = pooled_last_exchange.pop_front();
                                held.push(idle.activate());
                            }
                        }
                        IdleEvictionOp::ReturnCheckedOut(idx) => {
                            if !held.is_empty() {
                                let i = idx % held.len();
                                let mut guard = held.remove(i);
                                tokio::time::resume();
                                run_stat_exchange(&mut guard).await;
                                tokio::time::pause();
                                let now = tokio::time::Instant::now();
                                guard.complete_success();
                                pooled_last_exchange.push_back(now);
                            }
                        }
                        IdleEvictionOp::ParkStateful => {
                            if !pooled_last_exchange.is_empty()
                                || provider.slot_accounting().live < max_size
                            {
                                tokio::time::resume();
                                let idle = provider
                                    .try_checkout_connection_guard()
                                    .await
                                    .unwrap();
                                let mut guard = idle.activate();
                                run_stat_exchange(&mut guard).await;
                                tokio::time::pause();
                                let _ = pooled_last_exchange.pop_front();
                                let mut session =
                                    crate::pool::stateful_loan::StatefulConnectionSession::new(
                                        guard,
                                    );
                                session.park();
                                parked_sessions.push(session);
                            }
                        }
                        IdleEvictionOp::HealthCheck => {
                            let check_count = std::cmp::min(
                                pooled_last_exchange.len(),
                                crate::constants::pool::MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE,
                            );
                            tokio::time::resume();
                            provider.run_health_check_cycle_for_test().await;
                            tokio::time::pause();
                            // DATE health check must NOT advance/reset last_exchange_at;
                            // FIFO queue rotates by `check_count`.
                            for _ in 0..check_count {
                                if let Some(ts) = pooled_last_exchange.pop_front() {
                                    pooled_last_exchange.push_back(ts);
                                }
                            }
                        }
                        IdleEvictionOp::AdvanceSecs(secs) => {
                            tokio::time::advance(std::time::Duration::from_secs(secs)).await;
                        }
                        IdleEvictionOp::EvictIdle => {
                            let now = tokio::time::Instant::now();
                            let before_available = pooled_last_exchange.len();

                            let evicted = provider.evict_idle_connections();

                            if timeout.is_zero() {
                                prop_assert_eq!(
                                    evicted,
                                    0,
                                    "zero backend_idle_timeout must never evict at step {}",
                                    step
                                );
                            } else {
                                pooled_last_exchange.retain(|ts| {
                                    now.saturating_duration_since(*ts) <= timeout
                                });
                                let expected_evicted = before_available - pooled_last_exchange.len();
                                prop_assert_eq!(
                                    evicted,
                                    expected_evicted,
                                    "idle eviction mismatch at step {} (timeout={:?}, before={})",
                                    step,
                                    timeout,
                                    before_available
                                );
                            }
                        }
                    }

                    let status = provider.status_counts();
                    let acct = provider.slot_accounting();
                    prop_assert_eq!(
                        status.available,
                        pooled_last_exchange.len(),
                        "pooled available mismatch"
                    );
                    prop_assert_eq!(
                        acct.live,
                        pooled_last_exchange.len() + held.len() + parked_sessions.len(),
                        "checked-out or parked stateful loans were improperly evicted"
                    );
                }

                drop(held);
                drop(parked_sessions);
                provider.shutdown();
                server_handle.abort();
                Ok(())
            })?;
        }
    }

    #[tokio::test]
    async fn shrink_while_cooldown_active_clamps_effective_capacity_above_zero() {
        let (port, server_handle) = spawn_nntp_exchange_server().await;
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let provider = provider_with_cooldown(addr, 2, Some(std::time::Duration::from_millis(500)));

        let idle = provider.checkout_connection_guard().await.unwrap();
        let mut guard = idle.activate();
        let _ = guard.stream_mut();
        guard.fail_backend();

        assert_eq!(provider.slot_accounting().cooling, 1);
        assert_eq!(provider.slot_accounting().effective_max_size, 1);

        // Shrinking target to 1 (or 0, which clamps to 1) during an active cooldown must
        // keep effective capacity >= 1 so the pool never starves.
        provider.shrink_target(0);
        assert_eq!(provider.slot_accounting().target_max_size, 1);
        assert_eq!(provider.slot_accounting().effective_max_size, 1);

        // grow_target ignores smaller arguments and never shrinks without eviction.
        provider.grow_target(0);
        assert_eq!(provider.slot_accounting().target_max_size, 1);

        let replacement = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            provider.checkout_connection_guard(),
        )
        .await
        .expect("pool with effective_max_size >= 1 must allow checkout")
        .unwrap();
        replacement.release();
        provider.shutdown();
        server_handle.abort();
    }

    #[tokio::test]
    async fn concurrent_pooled_drops_retire_exact_excess() {
        let (port, server_handle) = spawn_nntp_exchange_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .name("exact-retire")
            .max_connections(3)
            .build()
            .unwrap();

        let c1 = provider.get_pooled_connection().await.unwrap();
        let c2 = provider.get_pooled_connection().await.unwrap();
        let c3 = provider.get_pooled_connection().await.unwrap();
        assert_eq!(provider.slot_accounting().live, 3);

        provider.shrink_target(2);
        drop((c1, c2, c3));

        assert_eq!(
            provider.slot_accounting().live,
            2,
            "exactly 1 excess connection must retire, keeping 2 healthy idle sockets"
        );
        assert_eq!(provider.status_counts().available, 2);

        provider.graceful_shutdown().await;
        let after_close = provider.slot_accounting();
        assert_eq!(after_close.effective_max_size, 0);
        assert_eq!(after_close.live, 0);
        server_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn paused_retirement_claim_does_not_cause_deadpool_to_discard_concurrent_return() {
        let (port, server_handle) = spawn_nntp_exchange_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .name("paused-retire")
            .max_connections(3)
            .build()
            .unwrap();

        let c1 = provider.get_pooled_connection().await.unwrap();
        let c2 = provider.get_pooled_connection().await.unwrap();
        let c3 = provider.get_pooled_connection().await.unwrap();
        provider.shrink_target(2);

        let (claimed_tx, claimed_rx) = std::sync::mpsc::channel();
        let (resume_tx, resume_rx) = std::sync::mpsc::channel();
        provider
            .resize_state
            .slot_tracker
            .set_after_claim_hook(move || {
                let _ = claimed_tx.send(());
                let _ = resume_rx.recv();
            });

        let t1 = std::thread::spawn(move || drop(c1));
        claimed_rx.recv().unwrap();

        // While t1 is paused right after claiming the sole retirement, t2 attempts a concurrent return.
        let t2 = std::thread::spawn(move || drop(c2));
        std::thread::sleep(std::time::Duration::from_millis(10));
        resume_tx.send(()).unwrap();
        t1.join().unwrap();
        t2.join().unwrap();
        drop(c3);

        assert_eq!(
            provider.slot_accounting().live,
            2,
            "concurrent normal return must not also be discarded while claimed retirement pauses"
        );
        assert_eq!(provider.status_counts().available, 2);

        provider.shutdown();
        server_handle.abort();
    }

    async fn read_auth_line_until_cr(stream: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncBufReadExt;
        let mut reader = tokio::io::BufReader::new(stream);
        let mut line = String::new();
        let _ = reader.read_line(&mut line).await;
        line
    }

    async fn drive_auth_exchange(
        mut stream: tokio::net::TcpStream,
        pass_reply: &'static [u8],
        keep_open: bool,
    ) {
        let mut user = read_auth_line_until_cr(&mut stream).await;
        if user == "MODE READER\r\n" {
            stream.write_all(b"200 Posting allowed\r\n").await.unwrap();
            user = read_auth_line_until_cr(&mut stream).await;
        }
        assert_eq!(user, "AUTHINFO USER u\r\n", "unexpected cmd: {user}");
        stream.write_all(b"381 Enter password\r\n").await.unwrap();
        let pass = read_auth_line_until_cr(&mut stream).await;
        assert_eq!(pass, "AUTHINFO PASS p\r\n", "unexpected cmd: {pass}");
        stream.write_all(pass_reply).await.unwrap();
        if keep_open {
            // Compression discovery may be skipped on later connections.
            // Reply only to commands the provider actually sends.
            loop {
                let command = read_auth_line_until_cr(&mut stream).await;
                let reply: &[u8] = match command.trim_end() {
                    "" => break,
                    "MODE READER" => b"200 Posting allowed\r\n",
                    "COMPRESS DEFLATE" => b"500 Not supported\r\n",
                    "DATE" => b"111 20261212120000\r\n",
                    other => panic!("unexpected setup command: {other}"),
                };
                if stream.write_all(reply).await.is_err() {
                    break;
                }
            }
        }
    }

    // Keep real TCP handshakes off the auto-advancing clock.
    async fn advance_capacity_clock(duration: std::time::Duration) {
        tokio::time::pause();
        tokio::time::advance(duration).await;
        tokio::time::resume();
    }

    #[tokio::test]
    async fn capacity_limit_482_coalesces_concurrent_dials_and_admits_single_periodic_canary() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let auth_mode = Arc::new(AtomicUsize::new(0)); // 0 => 482, 1 => stalled 482, 2 => 281 OK
        let canary_entered = Arc::new(tokio::sync::Notify::new());
        let canary_release = Arc::new(tokio::sync::Notify::new());

        let server_accepts = Arc::clone(&accept_count);
        let server_mode = Arc::clone(&auth_mode);
        let server_entered = Arc::clone(&canary_entered);
        let server_release = Arc::clone(&canary_release);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                server_accepts.fetch_add(1, Ordering::SeqCst);
                let mode = server_mode.load(Ordering::SeqCst);
                let entered = Arc::clone(&server_entered);
                let release = Arc::clone(&server_release);
                tokio::spawn(async move {
                    if stream
                        .write_all(b"200 CapacityMock Ready\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    match mode {
                        0 => {
                            drive_auth_exchange(
                                stream,
                                b"482 Connection limit exceeded\r\n",
                                false,
                            )
                            .await;
                        }
                        1 => {
                            let mut user = read_auth_line_until_cr(&mut stream).await;
                            if user == "MODE READER\r\n" {
                                stream.write_all(b"200 Posting allowed\r\n").await.unwrap();
                                user = read_auth_line_until_cr(&mut stream).await;
                            }
                            assert_eq!(user, "AUTHINFO USER u\r\n");
                            stream.write_all(b"381 Enter password\r\n").await.unwrap();
                            let pass = read_auth_line_until_cr(&mut stream).await;
                            assert_eq!(pass, "AUTHINFO PASS p\r\n");
                            entered.notify_one();
                            release.notified().await;
                            let _ = stream.write_all(b"482 Connection limit exceeded\r\n").await;
                        }
                        _ => {
                            drive_auth_exchange(stream, b"281 Authentication accepted\r\n", true)
                                .await;
                        }
                    }
                });
            }
        });

        let cooldown = std::time::Duration::from_secs(5);
        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(4)
            .username("u")
            .password("p")
            .capacity_limit_cooldown(cooldown)
            .build()
            .unwrap();

        // First dial triggers 482 -> activates cooldown gate.
        let err = provider.get_pooled_connection().await.unwrap_err();
        assert!(matches!(
            err,
            crate::connection_error::ConnectionError::ConnectionLimitExceeded { .. }
        ));
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        // During cooldown: repeated non-blocking and pooled checkouts must NOT dial TCP.
        advance_capacity_clock(std::time::Duration::from_secs(2)).await;
        for _ in 0..3 {
            let Err(err) = provider.try_checkout_connection_guard().await else {
                panic!("expected 482 during cooldown");
            };
            assert!(matches!(
                err,
                crate::connection_error::ConnectionError::ConnectionLimitExceeded { .. }
            ));
            let err = provider.get_pooled_connection().await.unwrap_err();
            assert!(matches!(
                err,
                crate::connection_error::ConnectionError::ConnectionLimitExceeded { .. }
            ));
        }
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        // Advance past cooldown and spawn 3 concurrent checkouts; only 1 canary must dial.
        auth_mode.store(1, Ordering::SeqCst);
        advance_capacity_clock(
            std::time::Duration::from_secs(3) + std::time::Duration::from_millis(1),
        )
        .await;
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let p = provider.clone();
            tasks.push(tokio::spawn(async move { p.get_pooled_connection().await }));
        }
        canary_entered.notified().await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "excess concurrent checkouts must coalesce behind single canary dial"
        );

        // Canary gets 482 -> all 3 coalesced callers return ConnectionLimitExceeded without re-dialing.
        canary_release.notify_waiters();
        for task in tasks {
            let err = task.await.unwrap().unwrap_err();
            assert!(matches!(
                err,
                crate::connection_error::ConnectionError::ConnectionLimitExceeded { .. }
            ));
        }
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);

        // Advance past second cooldown; canary succeeds -> full scaling to max_connections resumes.
        auth_mode.store(2, Ordering::SeqCst);
        advance_capacity_clock(cooldown + std::time::Duration::from_millis(1)).await;
        let c1 = provider.get_pooled_connection().await.unwrap();
        let c2 = provider.get_pooled_connection().await.unwrap();
        let c3 = provider.get_pooled_connection().await.unwrap();
        let c4 = provider.get_pooled_connection().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 6);
        drop((c1, c2, c3, c4));

        provider.shutdown();
        server.abort();
    }

    #[tokio::test]
    async fn capacity_limit_482_keeps_healthy_pooled_and_active_leases_selectable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let server_accepts = Arc::clone(&accept_count);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let idx = server_accepts.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    if stream
                        .write_all(b"200 HealthyLease Ready\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    if idx == 0 {
                        drive_auth_exchange(stream, b"281 Authentication accepted\r\n", true).await;
                    } else {
                        drive_auth_exchange(stream, b"482 Connection limit exceeded\r\n", false)
                            .await;
                    }
                });
            }
        });

        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(3)
            .username("u")
            .password("p")
            .capacity_limit_cooldown(std::time::Duration::from_secs(5))
            .build()
            .unwrap();

        // Hold 1 healthy lease, then let a second checkout trigger 482.
        let healthy = provider.get_pooled_connection().await.unwrap();
        let Err(err) = provider.try_checkout_connection_guard().await else {
            panic!("expected 482 on second dial");
        };
        assert!(matches!(
            err,
            crate::connection_error::ConnectionError::ConnectionLimitExceeded { .. }
        ));
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);

        // Concurrent caller while healthy lease is busy waits with zero new dials,
        // then immediately reuses healthy lease upon return.
        let waiter_provider = provider.clone();
        let waiter = tokio::spawn(async move { waiter_provider.get_pooled_connection().await });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!waiter.is_finished());
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);

        drop(healthy);
        let reused = waiter.await.unwrap().unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);

        // Idle healthy lease also works via non-blocking checkout during active 482 cooldown.
        drop(reused);
        let idle_guard = provider.try_checkout_connection_guard().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
        idle_guard.release();

        provider.shutdown();
        server.abort();
    }

    #[tokio::test]
    async fn capacity_limit_482_cancelled_canary_releases_slot_for_next_caller() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let canary_entered = Arc::new(tokio::sync::Notify::new());

        let server_accepts = Arc::clone(&accept_count);
        let server_entered = Arc::clone(&canary_entered);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let idx = server_accepts.fetch_add(1, Ordering::SeqCst);
                let entered = Arc::clone(&server_entered);
                tokio::spawn(async move {
                    if stream
                        .write_all(b"200 CancelCanary Ready\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    match idx {
                        0 => {
                            drive_auth_exchange(
                                stream,
                                b"482 Connection limit exceeded\r\n",
                                false,
                            )
                            .await;
                        }
                        1 => {
                            let mut user = read_auth_line_until_cr(&mut stream).await;
                            if user == "MODE READER\r\n" {
                                stream.write_all(b"200 Posting allowed\r\n").await.unwrap();
                                user = read_auth_line_until_cr(&mut stream).await;
                            }
                            assert_eq!(user, "AUTHINFO USER u\r\n");
                            stream.write_all(b"381 Enter password\r\n").await.unwrap();
                            let _pass = read_auth_line_until_cr(&mut stream).await;
                            entered.notify_one();
                            // Stall until caller cancels this canary task.
                            let mut buf = [0u8; 16];
                            let _ = stream.read(&mut buf).await;
                        }
                        _ => {
                            drive_auth_exchange(stream, b"281 Authentication accepted\r\n", true)
                                .await;
                        }
                    }
                });
            }
        });

        let cooldown = std::time::Duration::from_secs(5);
        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(2)
            .username("u")
            .password("p")
            .capacity_limit_cooldown(cooldown)
            .build()
            .unwrap();

        let _ = provider.get_pooled_connection().await.unwrap_err();
        advance_capacity_clock(cooldown + std::time::Duration::from_millis(1)).await;

        let p = provider.clone();
        let mut canary = tokio::spawn(async move { p.get_pooled_connection().await });
        canary_entered.notified().await;
        canary.abort();
        let _ = (&mut canary).await;

        // Replacement caller immediately gets admitted as canary and succeeds without waiting a second cooldown.
        let conn = provider.get_pooled_connection().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 3);
        drop(conn);

        provider.shutdown();
        server.abort();
    }

    #[tokio::test]
    async fn non_482_auth_and_canary_errors_do_not_activate_or_extend_capacity_gate() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(AtomicUsize::new(0)); // 0 => 481, 1 => 482, 2 => 281 OK

        let server_accepts = Arc::clone(&accept_count);
        let server_mode = Arc::clone(&mode);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                server_accepts.fetch_add(1, Ordering::SeqCst);
                let reply_mode = server_mode.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    if stream.write_all(b"200 Non482Mock Ready\r\n").await.is_err() {
                        return;
                    }
                    match reply_mode {
                        0 => {
                            drive_auth_exchange(stream, b"481 Authentication rejected\r\n", false)
                                .await;
                        }
                        1 => {
                            drive_auth_exchange(
                                stream,
                                b"482 Connection limit exceeded\r\n",
                                false,
                            )
                            .await;
                        }
                        _ => {
                            drive_auth_exchange(stream, b"281 Authentication accepted\r\n", true)
                                .await;
                        }
                    }
                });
            }
        });

        let cooldown = std::time::Duration::from_secs(5);
        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .max_connections(2)
            .username("u")
            .password("p")
            .capacity_limit_cooldown(cooldown)
            .build()
            .unwrap();

        // First 481 auth failure must NOT trigger capacity gate; it activates
        // the separate setup refusal backoff gate so the second attempt skips redial.
        let err = provider.get_pooled_connection().await.unwrap_err();
        assert!(matches!(
            err,
            crate::connection_error::ConnectionError::AuthenticationFailed { .. }
        ));
        let err = provider.get_pooled_connection().await.unwrap_err();
        assert!(matches!(
            err,
            crate::connection_error::ConnectionError::AuthenticationFailed { .. }
        ));
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);
        assert!(!provider.pool.manager().capacity_gate.snapshot().active);
        assert!(provider.pool.manager().refusal_gate.snapshot().active);

        // Advance past initial refusal backoff (1s) so the next attempt dials and hits 482.
        advance_capacity_clock(std::time::Duration::from_millis(1001)).await;
        mode.store(1, Ordering::SeqCst);
        let err = provider.get_pooled_connection().await.unwrap_err();
        assert!(matches!(
            err,
            crate::connection_error::ConnectionError::ConnectionLimitExceeded { .. }
        ));
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
        advance_capacity_clock(cooldown + std::time::Duration::from_millis(1)).await;

        // Canary returns 481: capacity gate must not extend cooldown.
        mode.store(0, Ordering::SeqCst);
        let err = provider.get_pooled_connection().await.unwrap_err();
        assert!(matches!(
            err,
            crate::connection_error::ConnectionError::AuthenticationFailed { .. }
        ));
        assert_eq!(accept_count.load(Ordering::SeqCst), 3);

        // Refusal backoff blocks an immediate redial without extending capacity cooldown.
        advance_capacity_clock(
            std::time::Duration::from_secs(2) + std::time::Duration::from_millis(1),
        )
        .await;
        mode.store(2, Ordering::SeqCst);
        let conn = provider.get_pooled_connection().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 4);
        assert!(!provider.pool.manager().capacity_gate.snapshot().active);
        assert!(!provider.pool.manager().refusal_gate.snapshot().active);
        drop(conn);

        provider.shutdown();
        server.abort();
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(20))]

        #[test]
        fn prop_fail_client_never_applies_cooldown_while_fail_backend_does(
            ops in proptest::collection::vec(0u8..3u8, 1..=15),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            if w.write_all(b"200 Ready\r\n").await.is_err() {
                                return;
                            }
                            let mut reader = tokio::io::BufReader::new(r);
                            let mut line = String::new();
                            while tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                                .await
                                .unwrap_or(0)
                                > 0
                            {
                                let upper = line.trim().to_ascii_uppercase();
                                let reply: &[u8] = if upper == "COMPRESS DEFLATE" {
                                    b"500 Unsupported\r\n"
                                } else {
                                    b"200 OK\r\n"
                                };
                                if w.write_all(reply).await.is_err() {
                                    break;
                                }
                                line.clear();
                            }
                        });
                    }
                });

                let server_cfg = crate::config::Server::builder(
                    addr.ip().to_string(),
                    crate::types::Port::try_new(addr.port()).unwrap(),
                )
                .name("prop-cooldown-srv")
                .max_connections(crate::types::MaxConnections::try_new(2).unwrap())
                .replacement_cooldown(std::time::Duration::from_millis(15))
                .build()
                .unwrap();
                let provider =
                    DeadpoolConnectionProvider::from_server_config(&server_cfg, 65_536, 65_536)
                        .unwrap();

                for op in ops {
                    match op {
                        // Clean release -> immediate reuse, full pool capacity preserved.
                        0 => {
                            let guard = provider.checkout_connection_guard().await.unwrap();
                            guard.release();
                            assert_eq!(provider.status().max_size.get(), 2);
                            let next = provider
                                .try_checkout_connection_guard()
                                .await
                                .expect("clean release keeps slot immediately reusable");
                            next.release();
                        }
                        // Client-side retirement -> NO replacement cooldown, max_size stays 2.
                        1 => {
                            let guard = provider
                                .checkout_connection_guard()
                                .await
                                .unwrap()
                                .activate();
                            guard.fail_client();
                            assert_eq!(
                                provider.status().max_size.get(),
                                2,
                                "fail_client must never shrink pool max_size for cooldown"
                            );
                            let next = provider
                                .try_checkout_connection_guard()
                                .await
                                .expect("fail_client must not impose replacement cooldown");
                            next.release();
                        }
                        // Backend-side failure -> shrinks pool max_size under cooldown, then restores.
                        _ => {
                            let guard = provider
                                .checkout_connection_guard()
                                .await
                                .unwrap()
                                .activate();
                            guard.fail_backend();
                            assert_eq!(
                                provider.status().max_size.get(),
                                1,
                                "fail_backend must immediately apply replacement cooldown shrink"
                            );
                            let deadline =
                                tokio::time::Instant::now() + std::time::Duration::from_secs(1);
                            while provider.status().max_size.get() < 2 {
                                assert!(
                                    tokio::time::Instant::now() < deadline,
                                    "replacement cooldown failed to restore pool max_size"
                                );
                                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                            }
                            let next = provider.checkout_connection_guard().await.unwrap();
                            next.release();
                        }
                    }
                }

                provider.shutdown();
                server.abort();
            });
        }

        #[test]
        fn prop_concurrent_compression_discovery_stays_consistent_across_checkouts(
            concurrency in 2usize..=5usize,
            accept_compress in proptest::prelude::any::<bool>(),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server = tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            if w.write_all(b"200 Ready\r\n").await.is_err() {
                                return;
                            }
                            let mut reader = tokio::io::BufReader::new(r);
                            let mut line = String::new();
                            while tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                                .await
                                .unwrap_or(0)
                                > 0
                            {
                                let upper = line.trim().to_ascii_uppercase();
                                if upper == "COMPRESS DEFLATE" {
                                    if accept_compress {
                                        let _ = w.write_all(b"206 Compression active\r\n").await;
                                        // Hold compressed socket open until peer closes.
                                        let mut sink = [0u8; 64];
                                        while reader.read(&mut sink).await.unwrap_or(0) > 0 {}
                                        return;
                                    }
                                    if w.write_all(b"500 Not supported\r\n").await.is_err() {
                                        break;
                                    }
                                } else if w.write_all(b"200 OK\r\n").await.is_err() {
                                    break;
                                }
                                line.clear();
                            }
                        });
                    }
                });

                let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
                    .max_connections(concurrency)
                    .build()
                    .unwrap();

                let mut handles = Vec::with_capacity(concurrency);
                for _ in 0..concurrency {
                    let p = provider.clone();
                    handles.push(tokio::spawn(async move { p.get_pooled_connection().await }));
                }
                let mut conns = Vec::with_capacity(concurrency);
                for handle in handles {
                    let conn = handle.await.unwrap().expect("concurrent setup must succeed");
                    assert_eq!(conn.is_compressed(), accept_compress);
                    conns.push(conn);
                }
                drop(conns);

                // Post-discovery checkout must preserve the exact discovered compression state.
                let reused = provider.get_pooled_connection().await.unwrap();
                assert_eq!(reused.is_compressed(), accept_compress);
                drop(reused);

                provider.shutdown();
                server.abort();
            });
        }
    }

    #[test]
    fn extension_caps_transient_cooldown_suppresses_immediate_reprobe() {
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", 119)
            .max_connections(1)
            .build()
            .unwrap();
        assert!(provider.cached_extension_caps().is_none());
        assert!(provider.should_probe_extension_caps());

        provider.record_extension_caps_transient_failure();
        assert!(provider.cached_extension_caps().is_none());
        assert!(!provider.should_probe_extension_caps());

        let caps = crate::session::backend::ExtensionCaps {
            over: true,
            hdr: false,
        };
        provider.cache_extension_caps(caps);
        assert_eq!(provider.cached_extension_caps(), Some(caps));
        assert!(provider.should_probe_extension_caps());
    }

    #[tokio::test]
    async fn zero_keepalive_disables_periodic_health_checks() {
        let server =
            crate::config::Server::builder("127.0.0.1", crate::types::Port::try_new(119).unwrap())
                .name("zero-keepalive")
                .connection_keepalive(std::time::Duration::ZERO)
                .build()
                .unwrap();
        let provider = DeadpoolConnectionProvider::from_server_config(&server, 0, 0).unwrap();
        assert!(
            provider.shutdown_tx.is_none(),
            "zero keepalive must not spawn periodic health checks"
        );

        let (_tx, rx) = broadcast::channel(1);
        let metrics = Arc::new(HealthCheckMetrics::new());
        tokio::time::timeout(
            std::time::Duration::from_millis(50),
            DeadpoolConnectionProvider::run_periodic_health_checks(
                provider.pool.clone(),
                Arc::clone(&provider.resize_state.slot_tracker),
                "zero-keepalive".to_string(),
                std::time::Duration::ZERO,
                rx,
                metrics,
            ),
        )
        .await
        .expect("run_periodic_health_checks must return immediately for zero interval");
    }

    #[tokio::test]
    async fn remove_with_cooldown_outside_tokio_runtime_restores_cooldown_without_panic() {
        let (port, server_handle) = spawn_nntp_exchange_server().await;
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        let provider = provider_with_cooldown(addr, 2, Some(std::time::Duration::from_secs(30)));
        let conn = provider.get_pooled_connection().await.unwrap();

        let provider_for_thread = provider.clone();
        std::thread::spawn(move || {
            provider_for_thread.remove_with_cooldown(conn);
        })
        .join()
        .expect("remove_with_cooldown outside Tokio runtime must not panic");

        assert_eq!(provider.slot_accounting().cooling, 0);
        assert_eq!(provider.max_size(), 2);
        provider.shutdown();
        server_handle.abort();
    }

    #[tokio::test]
    async fn checkout_evicts_excess_idle_sockets_after_shrink_instead_of_deadlocking() {
        let (port, server_handle) = spawn_nntp_exchange_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .name("excess-idle-after-shrink")
            .max_connections(2)
            .build()
            .unwrap();

        let c1 = provider.get_pooled_connection().await.unwrap();
        let c2 = provider.get_pooled_connection().await.unwrap();
        drop((c1, c2));
        assert_eq!(provider.slot_accounting().live, 2);
        assert_eq!(provider.status_counts().available, 2);

        // Simulate target shrinking while two sockets end up parked idle in deadpool
        // without running PooledConnection::drop.
        provider.resize_state.slot_tracker.set_target_max_size(1);
        provider.pool.resize(1);
        provider
            .resize_state
            .current_max_size
            .store(1, Ordering::Release);

        let guard = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            provider.checkout_connection_guard(),
        )
        .await
        .expect("checkout must evict excess idle sockets instead of deadlocking")
        .unwrap();
        assert_eq!(provider.slot_accounting().live, 1);
        guard.release();
        provider.shutdown();
        server_handle.abort();
    }
}
