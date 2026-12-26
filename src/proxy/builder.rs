//! Builder pattern for constructing `NntpProxy` instances
//!
//! Contains `NntpProxyBuilder` for configuring and building the proxy,
//! and `BuildContext` as an intermediate state for shared initialization.

use anyhow::{Context, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use crate::auth::AuthHandler;
use crate::cache::{HybridCacheConfig, UnifiedCache};
use crate::config::{Config, Memory, RoutingMode, Server};
use crate::metrics::{ConnectionStatsAggregator, MetricsCollector, MetricsStore};
use crate::pool::{BufferPool, DeadpoolConnectionProvider};
use crate::router;
use crate::types::BufferSize;

use super::NntpProxy;

/// Shared state coordinated across sharded worker proxies.
#[derive(Debug, Clone)]
pub struct SharedProxyState {
    cache: Arc<UnifiedCache>,
    availability_layout: crate::cache::AvailabilityLayout,
    metrics: MetricsCollector,
    connection_stats: ConnectionStatsAggregator,
    auth_handler: Arc<AuthHandler>,
    last_activity_nanos: Arc<AtomicU64>,
    active_clients: Arc<AtomicUsize>,
    start_instant: Instant,
}

impl SharedProxyState {
    /// Initialize shared cache, availability layout, metrics, connection stats, and auth state.
    ///
    /// # Errors
    /// Returns an error if config validation, availability layout construction,
    /// auth initialization, or disk cache initialization fails.
    pub async fn build(config: &Config, metrics_store: Option<MetricsStore>) -> Result<Self> {
        if config.servers.is_empty() {
            anyhow::bail!("No servers configured in configuration");
        }
        config.validate()?;

        let availability_layout =
            build_availability_layout(&config.servers, config.cache.as_ref())?;
        let yenc_validation =
            crate::session::routing::yenc_validation_policy(config.proxy.validate_yenc);
        let cache = build_cache(
            config.cache.as_ref(),
            availability_layout.clone(),
            yenc_validation,
        )
        .await?;
        let metrics = match metrics_store {
            Some(store) => MetricsCollector::with_store(store),
            None => MetricsCollector::new(config.servers.len()),
        };
        let auth_handler = build_auth_handler(config)?;

        Ok(Self {
            cache,
            availability_layout,
            metrics,
            connection_stats: ConnectionStatsAggregator::new(),
            auth_handler,
            last_activity_nanos: Arc::new(AtomicU64::new(0)),
            active_clients: Arc::new(AtomicUsize::new(0)),
            start_instant: Instant::now(),
        })
    }

    /// Access the shared article/availability cache.
    #[must_use]
    pub const fn cache(&self) -> &Arc<UnifiedCache> {
        &self.cache
    }

    /// Access the shared metrics collector.
    #[must_use]
    pub const fn metrics(&self) -> &MetricsCollector {
        &self.metrics
    }

    /// Access the shared connection statistics aggregator.
    #[must_use]
    pub const fn connection_stats(&self) -> &ConnectionStatsAggregator {
        &self.connection_stats
    }
}

fn build_availability_layout(
    servers: &[Server],
    cache_config: Option<&crate::config::Cache>,
) -> Result<crate::cache::AvailabilityLayout> {
    if let Some(cache) = cache_config
        && cache.store_article_bodies
        && let Some(disk) = &cache.disk
    {
        crate::cache::AvailabilityLayout::from_hybrid_registry(servers, &disk.path)
            .context("Failed to construct hybrid availability registry")
    } else {
        crate::cache::AvailabilityLayout::from_servers(servers)
            .context("Failed to construct backend availability layout")
    }
}

fn build_auth_handler(config: &Config) -> Result<Arc<AuthHandler>> {
    let all_users: Vec<(String, String)> = config
        .client_auth
        .all_users()
        .into_iter()
        .map(|(u, p)| (u.to_string(), p.to_string()))
        .collect();

    if all_users.is_empty() {
        Ok(Arc::new(AuthHandler::default()))
    } else {
        Ok(Arc::new(AuthHandler::with_users(all_users).with_context(
            || {
                "Invalid authentication configuration. \
                 If you set username/password in config, they cannot be empty. \
                 Remove them entirely to disable authentication."
            },
        )?))
    }
}

async fn build_cache(
    cache_config: Option<&crate::config::Cache>,
    availability_layout: crate::cache::AvailabilityLayout,
    yenc_validation: crate::protocol::YencValidation,
) -> Result<Arc<UnifiedCache>> {
    if let Some(cache_config) = cache_config {
        let capacity = cache_config.article_cache_capacity.as_u64();
        let store_article_bodies = cache_config.store_article_bodies;

        let cache = if !store_article_bodies {
            Arc::new(UnifiedCache::availability_with_layout(
                cache_config.article_cache_ttl_secs,
                availability_layout,
            ))
        } else if let Some(disk_config) = &cache_config.disk {
            let hybrid_config = HybridCacheConfig {
                memory_capacity: capacity,
                disk_path: disk_config.path.clone(),
                disk_capacity: disk_config.capacity.as_u64(),
                shards: disk_config.shards,
                compression: disk_config.compression,
                ttl: cache_config.article_cache_ttl_secs,
            };

            info!(
                "Initializing hybrid cache: memory={}MB, disk={}GB at {:?}",
                capacity / (1024 * 1024),
                disk_config.capacity.as_u64() / (1024 * 1024 * 1024),
                disk_config.path
            );

            Arc::new(
                UnifiedCache::hybrid_with_layout(hybrid_config, availability_layout)
                    .await
                    .context("Failed to initialize hybrid disk cache")?
                    .with_yenc_validation(yenc_validation),
            )
        } else {
            Arc::new(
                UnifiedCache::memory_with_layout(
                    capacity,
                    cache_config.article_cache_ttl_secs,
                    availability_layout,
                )
                .with_yenc_validation(yenc_validation),
            )
        };

        NntpProxyBuilder::warn_if_disk_cache_inactive(cache_config, &cache);
        NntpProxyBuilder::log_cache_config(cache_config, &cache);
        Ok(cache)
    } else {
        debug!("Cache not configured, using in-memory availability tracking only");
        Ok(Arc::new(UnifiedCache::availability_with_layout(
            Duration::MAX,
            availability_layout,
        )))
    }
}

/// Builder for constructing an `NntpProxy` with optional configuration overrides
///
/// # Examples
///
/// Basic usage with defaults:
/// ```no_run
/// # #[tokio::main]
/// # async fn main() -> anyhow::Result<()> {
/// use nntp_proxy::{NntpProxyBuilder, Config, RoutingMode};
/// use nntp_proxy::config::load_config;
///
/// let config = load_config("config.toml")?;
/// let proxy = NntpProxyBuilder::new(config)
///     .with_routing_mode(RoutingMode::Hybrid)
///     .build()
///     .await?;
/// # Ok(())
/// # }
/// ```
///
/// With custom buffer pool size:
/// ```no_run
/// # #[tokio::main]
/// # async fn main() -> anyhow::Result<()> {
/// use nntp_proxy::{NntpProxyBuilder, Config, RoutingMode};
/// use nntp_proxy::config::load_config;
///
/// let config = load_config("config.toml")?;
/// let proxy = NntpProxyBuilder::new(config)
///     .with_routing_mode(RoutingMode::PerCommand)
///     .with_buffer_pool_size(512 * 1024)  // 512KB buffers
///     .with_buffer_pool_count(64)         // 64 buffers
///     .build()
///     .await?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct NntpProxyBuilder {
    config: Config,
    routing_mode: RoutingMode,
    buffer_size: Option<usize>,
    buffer_count: Option<usize>,
    #[cfg(target_os = "linux")]
    max_idle_splice_pipes: Option<usize>,
    metrics_store: Option<crate::metrics::MetricsStore>,
    shared_state: Option<SharedProxyState>,
}

impl NntpProxyBuilder {
    /// Create a new builder with the given configuration
    ///
    /// The routing mode starts from `config.routing.routing_mode` (`Hybrid` by default).
    #[must_use]
    pub const fn new(config: Config) -> Self {
        let routing_mode = config.routing.routing_mode;
        Self {
            config,
            routing_mode,
            buffer_size: None,
            buffer_count: None,
            #[cfg(target_os = "linux")]
            max_idle_splice_pipes: None,
            metrics_store: None,
            shared_state: None,
        }
    }

    /// Set the routing mode
    ///
    /// Available modes:
    /// - `Stateful`: 1:1 client-to-backend mapping
    /// - `PerCommand`: Each command routes to a different backend
    /// - `Hybrid`: Starts in per-command mode, switches to stateful when needed
    #[must_use]
    pub const fn with_routing_mode(mut self, mode: RoutingMode) -> Self {
        self.routing_mode = mode;
        self
    }

    /// Override the configured main buffer pool size (1 MiB by default)
    ///
    /// This affects the size of each buffer in the pool. Larger buffers
    /// can improve throughput for large article transfers but use more memory.
    #[must_use]
    pub const fn with_buffer_pool_size(mut self, size: usize) -> Self {
        self.buffer_size = Some(size);
        self
    }

    /// Override the configured main buffer pool count (50 by default)
    ///
    /// This affects how many buffers are pre-allocated. Should roughly match
    /// the expected number of concurrent connections.
    #[must_use]
    pub const fn with_buffer_pool_count(mut self, count: usize) -> Self {
        self.buffer_count = Some(count);
        self
    }

    /// Override the maximum number of idle Linux splice pipe pairs cached by the buffer pool.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub(crate) const fn with_max_idle_splice_pipes(mut self, max_idle: usize) -> Self {
        self.max_idle_splice_pipes = Some(max_idle);
        self
    }

    /// Restore metrics from a previously-saved store
    ///
    /// If provided, the builder will initialize the `MetricsCollector` with this store,
    /// allowing metrics to persist across proxy restarts.
    #[must_use]
    pub fn with_metrics_store(mut self, store: crate::metrics::MetricsStore) -> Self {
        self.metrics_store = Some(store);
        self
    }

    /// Share pre-initialized cache, metrics, connection stats, auth, and idle
    /// tracking across multiple sharded worker proxies.
    #[must_use]
    pub fn with_shared_state(mut self, shared_state: SharedProxyState) -> Self {
        self.shared_state = Some(shared_state);
        self
    }

    /// Shared initialization logic for both `build()` and `build_sync()`.
    ///
    /// Creates connection providers, buffer pool, metrics, router, and auth handler.
    /// Returns the intermediate `BuildContext` and the cache config (for cache init).
    fn build_infrastructure(mut self) -> Result<(BuildContext, Option<crate::config::Cache>)> {
        if self.config.servers.is_empty() {
            anyhow::bail!("No servers configured in configuration");
        }
        self.config.validate()?;

        let shared_state = self.shared_state.take();
        let memory = self.config.memory.clone();
        let buffer_count = self.buffer_count.unwrap_or(memory.buffer_pool_count);
        let backend_connection_capacity = self
            .config
            .servers
            .iter()
            .map(|server| server.max_connections.get())
            .fold(0usize, usize::saturating_add);
        if buffer_count < backend_connection_capacity {
            warn!(
                buffer_pool_count = buffer_count,
                backend_connection_capacity,
                "Buffer pool count is below backend connection capacity; exhausted pools will use visible fallback allocations"
            );
        }

        // Create deadpool connection providers for each server
        let connection_providers: Result<Vec<DeadpoolConnectionProvider>> = self
            .config
            .servers
            .iter()
            .map(|server| {
                info!(
                    "Configuring deadpool connection provider for '{}'",
                    server.name
                );
                DeadpoolConnectionProvider::from_server_config(
                    server,
                    memory.socket_recv_buffer_size,
                    memory.socket_send_buffer_size,
                )
            })
            .collect();

        let connection_providers = connection_providers?;

        let buffer_size = self.buffer_size.unwrap_or(memory.buffer_pool_size);
        let buffer_size = BufferSize::try_new(buffer_size)
            .map_err(|_| anyhow::anyhow!("Buffer size must be non-zero"))?;
        if buffer_size.get() < BufferPool::MIN_BUFFER_SIZE {
            anyhow::bail!(
                "Buffer pool size ({} bytes) must be at least {} bytes to fit a full RFC 3977 status line",
                buffer_size.get(),
                BufferPool::MIN_BUFFER_SIZE
            );
        }
        let buffer_pool = BufferPool::new(buffer_size, buffer_count)
            .with_capture_pool(memory.capture_pool_size, memory.capture_pool_count);
        #[cfg(target_os = "linux")]
        let buffer_pool = if let Some(max_idle) = self.max_idle_splice_pipes {
            buffer_pool.with_max_idle_splice_pipes(max_idle)
        } else {
            buffer_pool
        };

        let adaptive_precheck = self.config.routing.adaptive_precheck;
        let yenc_validation =
            crate::session::routing::yenc_validation_policy(self.config.proxy.validate_yenc);
        let article_lookup_timeout = self.config.routing.article_lookup_timeout;
        let pipeline_write_idle_timeout = self.config.routing.pipeline_write_idle_timeout;
        let queue_backpressure = self.config.routing.queue.backpressure.clone();

        let backend_strategy = self.config.routing.backend_selection;
        let cache_config = self.config.cache.clone();
        let backend_count = router::BackendCount::try_new(self.config.servers.len())
            .expect("config validation bounds backend count");
        let servers: Arc<[Server]> = self.config.servers.into();

        let (
            metrics,
            connection_stats,
            auth_handler,
            availability_layout,
            shared_cache,
            last_activity_nanos,
            active_clients,
            start_instant,
        ) = if let Some(shared) = shared_state {
            (
                shared.metrics,
                shared.connection_stats,
                shared.auth_handler,
                shared.availability_layout,
                Some(shared.cache),
                shared.last_activity_nanos,
                shared.active_clients,
                shared.start_instant,
            )
        } else {
            let metrics = match self.metrics_store {
                Some(store) => MetricsCollector::with_store(store),
                None => MetricsCollector::new(servers.len()),
            };
            let availability_layout = build_availability_layout(&servers, cache_config.as_ref())?;
            let auth_handler = build_auth_handler(&Config {
                client_auth: self.config.client_auth,
                ..Config::default()
            })?;
            (
                metrics,
                ConnectionStatsAggregator::new(),
                auth_handler,
                availability_layout,
                None,
                Arc::new(AtomicU64::new(0)),
                Arc::new(AtomicUsize::new(0)),
                Instant::now(),
            )
        };

        let router = Arc::new({
            let mut r = router::BackendSelector::with_strategy(backend_strategy)
                .with_queue_backpressure(
                    queue_backpressure.enabled,
                    queue_backpressure
                        .limits()
                        .expect("config validation establishes queue-pressure limits"),
                    queue_backpressure.all_busy_sleep_ms,
                );
            for (idx, provider) in connection_providers.iter().enumerate() {
                let server = &servers[idx];
                let pipeline_queue = if server.backend_pipelining
                    && server.pipeline_batch_size > 1
                    && self.routing_mode != RoutingMode::Stateful
                {
                    let max_workers = provider.max_size();
                    let max_depth = server
                        .pipeline_queue_depth
                        .saturating_mul(max_workers)
                        .max(1);
                    Some(Arc::new(router::backend_queue::BackendQueue::new(
                        max_workers,
                        server.pipeline_batch_size,
                        max_depth,
                    )))
                } else {
                    None
                };
                let backend_id = r.add_backend_with_slot_and_queue(
                    server.name.clone(),
                    provider.clone(),
                    server.tier,
                    availability_layout.slot_for_backend(crate::types::BackendId::from_index(idx)),
                    pipeline_queue,
                );
                debug_assert_eq!(backend_id.as_index(), idx);
            }
            debug_assert_eq!(r.backend_count(), backend_count);
            r
        });

        let ctx = BuildContext {
            connection_providers,
            buffer_pool,
            metrics,
            connection_stats,
            servers,
            router,
            auth_handler,
            adaptive_precheck,
            yenc_validation,
            article_lookup_timeout,
            pipeline_write_idle_timeout,
            routing_mode: self.routing_mode,
            memory,
            availability_layout,
            shared_cache,
            last_activity_nanos,
            active_clients,
            start_instant,
        };

        Ok((ctx, cache_config))
    }

    /// Log cache configuration details
    fn log_cache_config(cache_config: &crate::config::Cache, cache: &UnifiedCache) {
        if cache.stores_payload_responses() {
            info!(
                "Article cache enabled: max_capacity={}, ttl={}s (full caching)",
                cache_config.article_cache_capacity,
                cache_config.article_cache_ttl_secs.as_secs()
            );
        } else {
            info!(
                "Backend availability tracking enabled: max_capacity={}, ttl={}s (fixed-size availability index, bodies not cached)",
                cache_config.article_cache_capacity,
                cache_config.article_cache_ttl_secs.as_secs()
            );
        }
    }

    fn warn_if_disk_cache_inactive(cache_config: &crate::config::Cache, cache: &UnifiedCache) {
        if cache_config.disk.is_some() && !cache.stores_payload_responses() {
            warn!(
                "Disk cache configured but store_article_bodies=false - disk cache is inactive in availability-only mode."
            );
        }
    }

    /// Build the `NntpProxy` instance
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - No servers are configured
    /// - Connection providers cannot be created
    /// - Buffer size is zero or smaller than `BufferPool::MIN_BUFFER_SIZE` (512 bytes)
    /// - Hybrid cache initialization fails (if disk cache configured)
    pub async fn build(self) -> Result<NntpProxy> {
        let (mut ctx, cache_config) = self.build_infrastructure()?;
        let cache = match ctx.shared_cache.take() {
            Some(shared_cache) => shared_cache,
            None => {
                build_cache(
                    cache_config.as_ref(),
                    ctx.availability_layout.clone(),
                    ctx.yenc_validation,
                )
                .await?
            }
        };

        Ok(ctx.into_proxy(cache))
    }

    /// Build the `NntpProxy` instance (synchronous version)
    ///
    /// This version only supports memory-only cache. If disk cache is configured
    /// in the config, it will be ignored and a warning will be logged.
    /// Use `build()` for full disk cache support.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - No servers are configured
    /// - Connection providers cannot be created
    /// - Buffer size is zero or smaller than `BufferPool::MIN_BUFFER_SIZE` (512 bytes)
    pub fn build_sync(self) -> Result<NntpProxy> {
        let (mut ctx, cache_config) = self.build_infrastructure()?;
        if let Some(shared_cache) = ctx.shared_cache.take() {
            return Ok(ctx.into_proxy(shared_cache));
        }
        let availability_layout = ctx.availability_layout.clone();

        // Create article cache (memory-only in sync version)
        let cache = if let Some(cache_config) = &cache_config {
            let store_article_bodies = cache_config.store_article_bodies;

            if cache_config.disk.is_some() && store_article_bodies {
                warn!(
                    "Disk cache configured but build_sync() called - using memory-only cache. Use build() for disk cache support."
                );
            }

            let cache = if store_article_bodies {
                let capacity = cache_config.article_cache_capacity.as_u64();
                Arc::new(
                    UnifiedCache::memory_with_layout(
                        capacity,
                        cache_config.article_cache_ttl_secs,
                        availability_layout,
                    )
                    .with_yenc_validation(ctx.yenc_validation),
                )
            } else {
                Arc::new(UnifiedCache::availability_with_layout(
                    cache_config.article_cache_ttl_secs,
                    availability_layout,
                ))
            };

            Self::warn_if_disk_cache_inactive(cache_config, &cache);
            Self::log_cache_config(cache_config, &cache);
            cache
        } else {
            debug!("Cache not configured, using in-memory availability tracking only");
            Arc::new(UnifiedCache::availability_with_layout(
                Duration::MAX,
                availability_layout,
            ))
        };

        Ok(ctx.into_proxy(cache))
    }
}

/// Intermediate state from shared builder initialization
///
/// Contains everything needed to construct an `NntpProxy` except the cache,
/// which differs between `build()` (supports disk) and `build_sync()` (memory-only).
pub(super) struct BuildContext {
    connection_providers: Vec<DeadpoolConnectionProvider>,
    buffer_pool: BufferPool,
    metrics: MetricsCollector,
    connection_stats: ConnectionStatsAggregator,
    servers: Arc<[Server]>,
    router: Arc<router::BackendSelector>,
    auth_handler: Arc<AuthHandler>,
    adaptive_precheck: bool,
    yenc_validation: crate::protocol::YencValidation,
    article_lookup_timeout: Duration,
    pipeline_write_idle_timeout: Duration,
    routing_mode: RoutingMode,
    memory: Memory,
    availability_layout: crate::cache::AvailabilityLayout,
    shared_cache: Option<Arc<UnifiedCache>>,
    last_activity_nanos: Arc<AtomicU64>,
    active_clients: Arc<AtomicUsize>,
    start_instant: Instant,
}

impl BuildContext {
    /// Construct the final `NntpProxy` from this context and a cache
    pub(super) fn into_proxy(self, cache: Arc<UnifiedCache>) -> NntpProxy {
        NntpProxy {
            servers: self.servers,
            router: self.router,
            connection_providers: self.connection_providers,
            buffer_pool: self.buffer_pool,
            routing_mode: self.routing_mode,
            auth_handler: self.auth_handler,
            metrics: self.metrics,
            connection_stats: self.connection_stats,
            cache,
            memory: self.memory,
            adaptive_precheck: self.adaptive_precheck,
            article_lookup_timeout: self.article_lookup_timeout,
            pipeline_write_idle_timeout: self.pipeline_write_idle_timeout,
            last_activity_nanos: self.last_activity_nanos,
            active_clients: self.active_clients,
            local_active_clients: Arc::new(AtomicUsize::new(0)),
            start_instant: self.start_instant,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::AvailabilityIndex;
    use crate::config::Cache;
    use crate::types::CacheCapacity;

    fn create_test_config() -> Config {
        super::super::tests::create_test_config()
    }

    fn availability_only_config(capacity: u64) -> Config {
        let mut config = create_test_config();
        config.cache = Some(Cache {
            article_cache_capacity: CacheCapacity::try_new(capacity).unwrap(),
            article_cache_ttl_secs: Duration::from_secs(60),
            store_article_bodies: false,
            adaptive_precheck: false,
            disk: None,
            availability_index_path: None,
        });
        config
    }

    #[test]
    fn test_builder_basic_usage() {
        let config = create_test_config();
        let proxy = NntpProxyBuilder::new(config)
            .build_sync()
            .expect("Failed to build proxy");

        assert_eq!(proxy.servers().len(), 3);
        assert_eq!(proxy.router.backend_count(), 3);
    }

    #[test]
    fn test_builder_with_routing_mode() {
        let config = create_test_config();
        let proxy = NntpProxyBuilder::new(config)
            .with_routing_mode(RoutingMode::PerCommand)
            .build_sync()
            .expect("Failed to build proxy");

        assert_eq!(proxy.servers().len(), 3);
    }

    #[test]
    fn test_builder_with_custom_buffer_pool() {
        let config = create_test_config();
        let proxy = NntpProxyBuilder::new(config)
            .with_buffer_pool_size(512 * 1024)
            .with_buffer_pool_count(64)
            .build_sync()
            .expect("Failed to build proxy");

        assert_eq!(proxy.servers().len(), 3);
        // Pool size and count are used internally but not exposed for verification
    }

    #[test]
    fn test_builder_keeps_configured_buffer_pool_count_as_hard_cap() {
        let mut config = create_test_config();
        config.memory.buffer_pool_count = 4;
        config.servers[0].max_connections = crate::types::MaxConnections::try_new(40).unwrap();
        config.servers[1].max_connections = crate::types::MaxConnections::try_new(50).unwrap();
        config.servers[2].max_connections = crate::types::MaxConnections::try_new(50).unwrap();

        let proxy = NntpProxyBuilder::new(config)
            .build_sync()
            .expect("Failed to build proxy");

        assert_eq!(proxy.buffer_pool().stats().2, 4);
    }

    #[test]
    fn test_builder_with_all_options() {
        let config = create_test_config();
        let proxy = NntpProxyBuilder::new(config)
            .with_routing_mode(RoutingMode::Hybrid)
            .with_buffer_pool_size(1024 * 1024)
            .with_buffer_pool_count(16)
            .build_sync()
            .expect("Failed to build proxy");

        assert_eq!(proxy.servers().len(), 3);
        assert_eq!(proxy.router.backend_count(), 3);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_builder_with_max_idle_splice_pipes() {
        let config = create_test_config();
        let proxy = NntpProxyBuilder::new(config)
            .with_max_idle_splice_pipes(3)
            .build_sync()
            .expect("Failed to build proxy");

        assert_eq!(proxy.buffer_pool().max_idle_splice_pipes(), 3);
    }

    #[test]
    fn test_build_sync_keeps_availability_index_enabled_when_budget_is_too_small() {
        let proxy = NntpProxyBuilder::new(availability_only_config(1))
            .build_sync()
            .expect("Failed to build proxy");

        assert!(!proxy.cache.stores_payload_responses());
        assert_eq!(
            proxy.cache.capacity(),
            AvailabilityIndex::fixed_capacity_bytes()
        );
        assert_eq!(
            proxy.cache.weighted_size(),
            AvailabilityIndex::fixed_capacity_bytes()
        );
    }

    #[tokio::test]
    async fn test_build_keeps_availability_index_enabled_when_budget_is_too_small() {
        let proxy = NntpProxyBuilder::new(availability_only_config(1))
            .build()
            .await
            .expect("Failed to build proxy");

        assert!(!proxy.cache.stores_payload_responses());
        assert_eq!(
            proxy.cache.capacity(),
            AvailabilityIndex::fixed_capacity_bytes()
        );
        assert_eq!(
            proxy.cache.weighted_size(),
            AvailabilityIndex::fixed_capacity_bytes()
        );
    }

    #[tokio::test]
    async fn test_build_enables_fixed_availability_index_when_budget_can_hold_it() {
        let proxy = NntpProxyBuilder::new(availability_only_config(
            AvailabilityIndex::fixed_capacity_bytes(),
        ))
        .build()
        .await
        .expect("Failed to build proxy");

        assert!(!proxy.cache.stores_payload_responses());
        assert_eq!(
            proxy.cache.capacity(),
            AvailabilityIndex::fixed_capacity_bytes()
        );
        assert_eq!(
            proxy.cache.weighted_size(),
            AvailabilityIndex::fixed_capacity_bytes()
        );
    }

    #[test]
    fn test_builder_empty_servers_error() {
        let config = Config {
            servers: vec![],
            ..Default::default()
        };
        let result = NntpProxyBuilder::new(config).build_sync();

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("No servers configured")
        );
    }

    #[test]
    fn test_builder_rejects_servers_beyond_availability_bitmap() {
        let base = create_test_config();
        let mut config = Config {
            servers: (0..=crate::cache::MAX_BACKENDS)
                .map(|index| {
                    let mut server = base.servers[0].clone();
                    server.name =
                        crate::types::ServerName::try_new(format!("server-{index}")).unwrap();
                    server
                })
                .collect(),
            ..base
        };
        config.memory.buffer_pool_count = config
            .servers
            .iter()
            .map(|server| server.max_connections.get())
            .sum();

        let result = NntpProxyBuilder::new(config).build_sync();

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("article availability uses a usize bitmap")
        );
    }

    #[test]
    fn test_builder_rejects_buffer_pool_size_below_rfc3977_status_line_limit() {
        let mut config = create_test_config();
        config.memory.buffer_pool_size = crate::constants::buffer::COMMAND - 1;
        let err = NntpProxyBuilder::new(config)
            .build_sync()
            .expect_err("config buffer_pool_size below 512 bytes must be rejected");
        assert!(
            err.to_string().contains("512"),
            "unexpected error for small config buffer_pool_size: {err}"
        );

        let err = NntpProxyBuilder::new(create_test_config())
            .with_buffer_pool_size(256)
            .build_sync()
            .expect_err("override buffer_pool_size below 512 bytes must be rejected");
        assert!(
            err.to_string().contains("512"),
            "unexpected error for small override buffer_pool_size: {err}"
        );

        let proxy = NntpProxyBuilder::new(create_test_config())
            .with_buffer_pool_size(crate::constants::buffer::COMMAND)
            .build_sync()
            .expect("512-byte buffer_pool_size must be accepted");
        assert_eq!(
            proxy.buffer_pool().buffer_size_bytes(),
            crate::constants::buffer::COMMAND
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

        #[test]
        fn prop_builder_assigns_unique_availability_slots_and_builds_across_modes(
            server_specs in proptest::collection::vec((0u8..=3u8, 1usize..=8usize), 1..=8),
            mode_idx in 0u8..3u8,
        ) {
            let mode = match mode_idx {
                0 => RoutingMode::PerCommand,
                1 => RoutingMode::Stateful,
                _ => RoutingMode::Hybrid,
            };
            let base = create_test_config();
            let servers: Vec<crate::config::Server> = server_specs
                .iter()
                .enumerate()
                .map(|(idx, &(tier, max_conns))| {
                    crate::config::Server::builder(
                        format!("news{idx}.example.com"),
                        crate::types::Port::try_new(119 + idx as u16).unwrap(),
                    )
                    .name(format!("srv-{idx}"))
                    .tier(tier)
                    .max_connections(crate::types::MaxConnections::try_new(max_conns).unwrap())
                    .build()
                    .unwrap()
                })
                .collect();

            let layout = build_availability_layout(&servers, None)
                .expect("valid server list under MAX_BACKENDS must build availability layout");
            let mut seen_slots = std::collections::HashSet::new();
            for idx in 0..servers.len() {
                let slot = layout.slot_for_backend(crate::types::BackendId::from_index(idx));
                proptest::prop_assert!(slot.index() < crate::cache::MAX_BACKENDS);
                proptest::prop_assert!(
                    seen_slots.insert(slot.index()),
                    "duplicate slot {} for server {idx}",
                    slot.index()
                );
            }

            let total_conns: usize = servers.iter().map(|s| s.max_connections.get()).sum();
            let mut config = Config {
                servers,
                ..base
            };
            config.memory.buffer_pool_count = total_conns.max(4);
            let proxy = NntpProxyBuilder::new(config)
                .with_routing_mode(mode)
                .build_sync()
                .expect("valid config must build proxy");
            proptest::prop_assert_eq!(proxy.routing_mode, mode);
            proptest::prop_assert_eq!(proxy.router().backend_count().get(), server_specs.len());
        }
    }

    #[tokio::test]
    async fn builder_threads_validate_yenc_into_cache_policy() {
        for (enabled, expected) in [
            (true, crate::protocol::YencValidation::Enabled),
            (false, crate::protocol::YencValidation::Disabled),
        ] {
            let mut config = create_test_config();
            config.proxy.validate_yenc = enabled;
            config.cache = Some(Cache {
                article_cache_capacity: CacheCapacity::try_new(1024 * 1024).unwrap(),
                article_cache_ttl_secs: Duration::from_secs(60),
                store_article_bodies: true,
                adaptive_precheck: false,
                disk: None,
                availability_index_path: None,
            });

            let sync_proxy = NntpProxyBuilder::new(config.clone()).build_sync().unwrap();
            assert_eq!(sync_proxy.cache().yenc_validation(), expected);

            let async_proxy = NntpProxyBuilder::new(config.clone()).build().await.unwrap();
            assert_eq!(async_proxy.cache().yenc_validation(), expected);

            let shared = SharedProxyState::build(&config, None).await.unwrap();
            assert_eq!(shared.cache().yenc_validation(), expected);
        }
    }
}
