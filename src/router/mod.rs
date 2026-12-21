//! Backend server selection and load balancing
//!
//! [`BackendSelector`] selects backends with weighted round-robin or
//! least-loaded routing. It supports concurrent requests and tracks pending
//! work and connection capacity. Article requests can carry recorded provider
//! misses, and queue-pressure limits exclude saturated backends while
//! alternatives remain.
//!
//! # Usage
//!
//! ```no_run
//! use nntp_proxy::router::BackendSelector;
//! use nntp_proxy::types::{ClientId, ServerName};
//! # use nntp_proxy::pool::DeadpoolConnectionProvider;
//!
//! let mut selector = BackendSelector::new();
//! # let provider = DeadpoolConnectionProvider::new(
//! #     "localhost".to_string(), 119, "test".to_string(), 10, None, None
//! # );
//! selector.add_backend(
//!     ServerName::try_new("server1".to_string()).unwrap(),
//!     provider,
//!     0, // tier (lower = higher priority)
//! );
//!
//! // Route a command
//! let client_id = ClientId::new();
//! let backend_id = selector
//!     .route(nntp_proxy::router::RouteRequest::new(client_id))
//!     .unwrap();
//!
//! // After command completes
//! selector.complete_command(backend_id);
//! ```

mod backend_info;
pub(crate) mod backend_queue;
mod strategies;

use anyhow::Result;
use nutype::nutype;
use smallvec::SmallVec;
use std::cmp::Ordering as CmpOrdering;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tracing::{debug, info};

use crate::cache::{ArticleAvailability, AvailabilityMask, AvailabilitySlot};
use crate::config::{BackendSelectionStrategy, QueuePressureLimits};
use crate::pool::DeadpoolConnectionProvider;
use crate::pool::provider::DeadpoolStatusCounts;
use crate::types::{BackendId, ClientId, ServerName};
use strategies::{LeastLoaded, WeightedRoundRobin};

use backend_info::{BackendInfo, ExactLoadRatio, ServiceTimeEwma, ServiceWeightedLoadScore};
pub use backend_info::{LoadRatio, PendingCount, StatefulCount};

mod route_mode {
    pub trait Sealed {}
}

struct SelectedBackend<'a> {
    backend: &'a BackendInfo,
    pending_snapshot: Option<usize>,
}

/// Result of combined backpressure check and article routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArticleRouteDecision {
    /// A backend was selected and its pending command count was reserved.
    Selected(ArticleBackend),
    /// Every eligible backend in the active tier exceeds hard queue depth.
    BackpressureDelay(Duration),
}

/// Result of article dispatch supporting late-binding wait when a multi-backend
/// tier is completely occupied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArticleDispatchDecision {
    /// A backend was selected and its pending command count was reserved.
    Selected(ArticleBackend),
    /// Every eligible backend in a multi-backend least-loaded tier already has
    /// `pending >= max_size`; caller should wait on [`BackendSelector::slot_available_notified_for_tier`]
    /// so whichever backend finishes first serves this request.
    WaitForTierSlot,
    /// Every eligible backend in the active tier exceeds hard queue depth.
    BackpressureDelay(Duration),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TierSaturationPolicy {
    AllowOversubscription,
    DelayIfAllOverHard,
    WaitIfTierFullOrDelayIfOverHard,
}

struct TierCandidateSnapshot<'a> {
    backend: &'a BackendInfo,
    pending: usize,
    status: Option<DeadpoolStatusCounts>,
}

enum RouteOrDelayError {
    WaitForTierSlot,
    BackpressureDelay(Duration),
    NoBackend(anyhow::Error),
}

/// Builder for selecting a backend.
#[derive(Debug, Clone)]
pub struct RouteRequest<'a, Mode = RawRoute> {
    _client_id: ClientId,
    suppressed_backends: SuppressedBackends,
    mode: Mode,
    _lifetime: std::marker::PhantomData<&'a ()>,
}

/// Transient backend suppressions for a single retry loop.
///
/// This is intentionally distinct from article availability. Suppression means
/// "do not pick this backend again for this in-flight request because its pool
/// or connection failed"; it does not mean the backend lacks the article.
///
/// Keep this as a fixed bitmap. Real deployments have a small number of Usenet
/// backends, and a dynamic set here would only add overhead to a hot retry path.
/// This is deliberately the same fixed bitmap width as `ArticleAvailability`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SuppressedBackends {
    bits: usize,
}

impl SuppressedBackends {
    #[must_use]
    pub const fn empty() -> Self {
        Self { bits: 0 }
    }

    pub fn suppress(&mut self, backend_id: BackendId) {
        self.bits |= backend_id.availability_bit();
    }

    /// Temporarily defer foreground probe targets while preserving earlier failures.
    pub(crate) fn defer_pending(&mut self, pending: usize) -> usize {
        let deferred = pending & !self.bits;
        self.bits |= pending;
        deferred
    }

    /// Remove the temporary exclusions once foreground probes settle.
    pub(crate) fn resume_deferred(&mut self, deferred: usize) {
        self.bits &= !deferred;
    }

    #[must_use]
    pub fn contains(self, backend_id: BackendId) -> bool {
        self.bits & backend_id.availability_bit() != 0
    }

    #[must_use]
    pub const fn bits(self) -> usize {
        self.bits
    }
}

/// Routing without article availability state.
#[derive(Debug, Clone, Copy)]
pub struct RawRoute;

/// Routing for article commands with availability state.
#[derive(Debug, Clone, Copy)]
pub struct ArticleRoute<'a> {
    availability: &'a ArticleAvailability,
}

/// Backend selected through article availability routing.
///
/// Article execution accepts this type instead of raw `BackendId`, so a caller
/// must route with current `ArticleAvailability` before it can issue an article
/// request to a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArticleBackend {
    backend_id: BackendId,
    availability_slot: AvailabilitySlot,
}

impl ArticleBackend {
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) fn from_availability(
        backend_id: BackendId,
        availability: &ArticleAvailability,
    ) -> Option<Self> {
        let availability_slot = AvailabilitySlot::new(backend_id.as_index())?;
        Self::from_availability_slot(backend_id, availability_slot, availability)
    }

    #[inline]
    #[must_use]
    pub(crate) fn from_availability_slot(
        backend_id: BackendId,
        availability_slot: AvailabilitySlot,
        availability: &ArticleAvailability,
    ) -> Option<Self> {
        availability
            .should_try_slot(availability_slot)
            .then_some(Self {
                backend_id,
                availability_slot,
            })
    }

    #[inline]
    #[must_use]
    pub const fn backend_id(self) -> BackendId {
        self.backend_id
    }

    #[inline]
    #[must_use]
    pub(crate) const fn availability_slot(self) -> AvailabilitySlot {
        self.availability_slot
    }

    #[inline]
    #[must_use]
    pub fn as_index(self) -> usize {
        self.backend_id.as_index()
    }
}

impl RouteRequest<'_, RawRoute> {
    #[must_use]
    pub fn new(client_id: ClientId) -> Self {
        Self {
            _client_id: client_id,
            suppressed_backends: SuppressedBackends::empty(),
            mode: RawRoute,
            _lifetime: std::marker::PhantomData,
        }
    }

    #[must_use]
    pub fn with_availability(
        self,
        availability: &ArticleAvailability,
    ) -> RouteRequest<'_, ArticleRoute<'_>> {
        RouteRequest {
            _client_id: self._client_id,
            suppressed_backends: self.suppressed_backends,
            mode: ArticleRoute { availability },
            _lifetime: std::marker::PhantomData,
        }
    }

    #[must_use]
    pub fn suppressing_backends(mut self, suppressed_backends: SuppressedBackends) -> Self {
        self.suppressed_backends = suppressed_backends;
        self
    }
}

impl RouteRequest<'_, ArticleRoute<'_>> {
    #[must_use]
    pub fn suppressing_backends(mut self, suppressed_backends: SuppressedBackends) -> Self {
        self.suppressed_backends = suppressed_backends;
        self
    }
}

#[doc(hidden)]
pub trait RouteMode: route_mode::Sealed {
    type Output;

    fn availability<'r>(request: &'r RouteRequest<'_, Self>) -> Option<&'r ArticleAvailability>
    where
        Self: Sized;

    fn output(request: &RouteRequest<'_, Self>, backend: &BackendInfo) -> Result<Self::Output>
    where
        Self: Sized;
}

impl RouteMode for RawRoute {
    type Output = BackendId;

    fn availability<'r>(_request: &'r RouteRequest<'_, Self>) -> Option<&'r ArticleAvailability> {
        None
    }

    fn output(_request: &RouteRequest<'_, Self>, backend: &BackendInfo) -> Result<Self::Output> {
        Ok(backend.id)
    }
}

impl route_mode::Sealed for RawRoute {}

impl RouteMode for ArticleRoute<'_> {
    type Output = ArticleBackend;

    fn availability<'r>(request: &'r RouteRequest<'_, Self>) -> Option<&'r ArticleAvailability> {
        Some(request.mode.availability)
    }

    fn output(request: &RouteRequest<'_, Self>, backend: &BackendInfo) -> Result<Self::Output> {
        ArticleBackend::from_availability_slot(
            backend.id,
            backend.availability_slot,
            request.mode.availability,
        )
        .ok_or_else(|| {
            anyhow::anyhow!(
                "selected backend {} is no longer eligible for article routing",
                backend.id.as_index()
            )
        })
    }
}

impl route_mode::Sealed for ArticleRoute<'_> {}

/// Selection strategy enum that holds either strategy type
#[derive(Debug)]
enum SelectionStrategy {
    WeightedRoundRobin(WeightedRoundRobin),
    LeastLoaded(LeastLoaded),
}

/// Number of backend servers in the router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BackendCount(usize);

impl PartialEq<usize> for BackendCount {
    fn eq(&self, other: &usize) -> bool {
        self.0 == *other
    }
}

impl PartialOrd<usize> for BackendCount {
    fn partial_cmp(&self, other: &usize) -> Option<CmpOrdering> {
        self.0.partial_cmp(other)
    }
}

impl std::fmt::Display for BackendCount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl BackendCount {
    /// Maximum backend count that fits the article availability bitmap.
    pub const MAX: usize = BackendId::MAX_COUNT;

    /// Zero backends
    #[must_use]
    pub const fn zero() -> Self {
        Self(0)
    }

    /// Construct a bounded backend count from a raw length.
    #[must_use]
    pub const fn try_new(count: usize) -> Option<Self> {
        if count <= Self::MAX {
            Some(Self(count))
        } else {
            None
        }
    }

    /// Get the inner usize value
    #[inline]
    #[must_use]
    pub const fn get(self) -> usize {
        self.0
    }

    /// Iterate every valid backend ID in this bounded count.
    pub fn backend_ids(self) -> impl ExactSizeIterator<Item = BackendId> {
        (0..self.0).map(BackendId::from_index)
    }

    fn from_router_len(count: usize) -> Self {
        Self::try_new(count).expect("router backend count exceeds availability bitmap")
    }
}

/// Total weight across all backends (sum of `max_connections`)
#[nutype(derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Display, From, AsRef
))]
pub struct TotalWeight(usize);

impl PartialEq<usize> for TotalWeight {
    fn eq(&self, other: &usize) -> bool {
        self.into_inner() == *other
    }
}

impl PartialOrd<usize> for TotalWeight {
    fn partial_cmp(&self, other: &usize) -> Option<CmpOrdering> {
        self.into_inner().partial_cmp(other)
    }
}

impl TotalWeight {
    /// Zero weight
    #[must_use]
    pub fn zero() -> Self {
        Self::new(0)
    }

    /// Get the inner usize value
    #[inline]
    #[must_use]
    pub fn get(&self) -> usize {
        self.into_inner()
    }
}

/// Traffic share percentage for a backend
#[nutype(derive(Debug, Clone, Copy, PartialEq, Display, From, AsRef))]
pub struct TrafficShare(f64);

impl TrafficShare {
    /// Get the inner f64 value
    #[inline]
    #[must_use]
    pub fn get(&self) -> f64 {
        self.into_inner()
    }

    /// Calculate traffic share from `max_connections` and `total_weight`
    #[inline]
    #[must_use]
    pub fn from_weight(max_connections: usize, total_weight: TotalWeight) -> Self {
        if total_weight.get() > 0 {
            // Traffic share is a display percentage; routing uses the original
            // integer weights, so precision loss here cannot affect selection.
            #[allow(clippy::cast_precision_loss)] // This is a display-only capacity percentage.
            // Display-only percentage; backend weights stay in integer form.
            Self::new((max_connections as f64 / total_weight.get() as f64) * 100.0)
        } else {
            Self::new(0.0)
        }
    }
}

/// RAII guard that decrements the backend's pending command count on drop.
///
/// Prevents TUI in-flight count drift when error paths forget to call `complete_command()`.
/// On success paths, call [`CommandGuard::complete`] to explicitly finalize.
/// On error/early-return paths, `Drop` handles cleanup automatically.
pub struct CommandGuard {
    router: Arc<BackendSelector>,
    backend_id: BackendId,
    completed: bool,
}

impl CommandGuard {
    /// Create a new guard that will call `complete_command` on drop.
    const fn new(router: Arc<BackendSelector>, backend_id: BackendId) -> Self {
        Self {
            router,
            backend_id,
            completed: false,
        }
    }

    /// Explicitly complete (consumes the obligation, Drop becomes no-op).
    pub fn complete(mut self) {
        self.router.complete_command(self.backend_id);
        self.completed = true;
    }

    /// Get the backend ID this guard is protecting.
    #[must_use]
    pub const fn backend_id(&self) -> BackendId {
        self.backend_id
    }
}

impl Drop for CommandGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.router.complete_command(self.backend_id);
        }
    }
}

/// Selects backend servers using weighted round-robin with load tracking
///
/// # Thread Safety
///
/// This struct is designed for concurrent access across multiple threads.
/// The round-robin counter and pending counts use atomic operations for
/// lock-free performance.
///
/// # Load Balancing
///
/// - **Strategy**: Weighted round-robin based on `max_connections`
/// - **Tracking**: Atomic counters track pending commands per backend
/// - **Monitoring**: Load statistics available via `backend_load()`
/// - **Fairness**: Backends with larger pools receive proportionally more requests
///
/// # Examples
///
/// ```no_run
/// # use nntp_proxy::router::{BackendSelector, RouteRequest};
/// # use nntp_proxy::types::{ClientId, ServerName};
/// # use nntp_proxy::pool::DeadpoolConnectionProvider;
/// let mut selector = BackendSelector::new();
///
/// # let provider = DeadpoolConnectionProvider::new(
/// #     "localhost".to_string(), 119, "test".to_string(), 10, None, None
/// # );
/// selector.add_backend(
///     ServerName::try_new("backend-1".to_string()).unwrap(),
///     provider,
///     0, // tier (lower = higher priority)
/// );
///
/// // Route commands without article availability filtering
/// let backend = selector.route(RouteRequest::new(ClientId::new()))?;
/// # Ok::<(), anyhow::Error>(())
/// ```
#[derive(Debug)]
pub struct BackendSelector {
    /// Backend connection providers
    backends: Vec<BackendInfo>,
    /// Selection strategy (weighted round-robin or least-loaded)
    strategy: SelectionStrategy,
    /// H4: Pre-computed sorted unique tiers (avoids Vec allocation in hot path)
    sorted_tiers: smallvec::SmallVec<[u8; 4]>,
    /// Capacity-fair probe counter for the first availability-aware article attempt.
    initial_article_probe_counter: AtomicUsize,
    /// Bitmap of distinct configured article-availability identities.
    availability_mask: AvailabilityMask,
    /// Enable/disable per-connection queue-pressure filtering.
    queue_backpressure_enabled: bool,
    /// Validated soft and hard thresholds for queued requests per connection.
    queue_backpressure_limits: QueuePressureLimits,
    /// Delay to apply when all eligible backends in a tier are hard-saturated.
    queue_backpressure_all_busy_sleep_ms: u64,
    /// Signaled per tier whenever a backend in that tier completes a command
    /// and frees a pending slot.
    tier_slot_notify: smallvec::SmallVec<[(u8, Arc<tokio::sync::Notify>); 4]>,
}

impl Default for BackendSelector {
    fn default() -> Self {
        Self::new()
    }
}

impl BackendSelector {
    const DEFAULT_QUEUE_BACKPRESSURE_ENABLED: bool = true;
    const DEFAULT_QUEUE_BACKPRESSURE_ALL_BUSY_SLEEP_MS: u64 = 1;

    /// Find backend by ID
    ///
    /// Common helper to avoid repeating find logic across methods.
    #[inline]
    fn find_backend(&self, backend_id: BackendId) -> Option<&BackendInfo> {
        self.backends.iter().find(|b| b.id == backend_id)
    }

    #[inline]
    pub(crate) fn availability_slot(&self, backend_id: BackendId) -> Option<AvailabilitySlot> {
        self.find_backend(backend_id)
            .map(|backend| backend.availability_slot)
    }

    #[inline]
    pub(crate) fn get_backend_queue(
        &self,
        backend_id: BackendId,
    ) -> Option<&Arc<backend_queue::BackendQueue>> {
        self.find_backend(backend_id)
            .and_then(|backend| backend.pipeline_queue.as_ref())
    }

    /// Total backend connection capacity across all backends in `tier`.
    #[inline]
    #[must_use]
    pub(crate) fn tier_capacity(&self, tier: u8) -> usize {
        self.backends
            .iter()
            .filter(|backend| backend.tier == tier)
            .map(|backend| backend.provider.max_size())
            .sum()
    }

    /// Total backend connection capacity of the highest-priority tier that still
    /// has an eligible backend with cross-client pipelining enabled.
    #[inline]
    #[must_use]
    pub(crate) fn active_pipelined_tier_capacity(
        &self,
        availability: &ArticleAvailability,
        suppressed_backends: SuppressedBackends,
    ) -> Option<usize> {
        for &tier in &self.sorted_tiers {
            let mut has_eligible = false;
            let mut has_pipeline = false;
            for backend in self.backends.iter().filter(|backend| backend.tier == tier) {
                if !suppressed_backends.contains(backend.id)
                    && availability.should_try_slot(backend.availability_slot)
                {
                    has_eligible = true;
                    if backend.pipeline_queue.is_some() {
                        has_pipeline = true;
                    }
                }
            }
            if has_eligible {
                return has_pipeline.then(|| self.tier_capacity(tier));
            }
        }
        None
    }

    /// Signal all backend pipeline queues to shut down and release waiting clients.
    pub(crate) fn shutdown_pipeline_queues(&self) {
        for backend in &self.backends {
            if let Some(queue) = &backend.pipeline_queue {
                queue.shutdown();
                queue.drain_on_shutdown();
            }
        }
    }

    /// Create a guard for a backend already reserved by `route()`.
    #[must_use]
    pub fn guard_for_routed_backend(router: Arc<Self>, backend_id: BackendId) -> CommandGuard {
        CommandGuard::new(router, backend_id)
    }

    /// Create a guard for manually selected backend work.
    ///
    /// This increments `pending_count` before creating the guard, so the drop path
    /// always has a matching decrement.
    #[must_use]
    pub fn guard_for_manual_backend(router: Arc<Self>, backend_id: BackendId) -> CommandGuard {
        router.mark_backend_pending(backend_id);
        CommandGuard::new(router, backend_id)
    }

    /// Get the tier for a backend
    ///
    /// Returns the tier value for the specified backend, or None if the backend doesn't exist.
    /// Used by cache to implement tier-aware TTL (higher tier = longer TTL).
    #[inline]
    #[must_use]
    pub fn get_tier(&self, backend_id: BackendId) -> Option<u8> {
        self.find_backend(backend_id).map(|b| b.tier)
    }

    /// Iterate backend tiers in priority order.
    ///
    /// Lower tier numbers have higher priority.
    pub(crate) fn tiers(&self) -> impl Iterator<Item = u8> + '_ {
        self.sorted_tiers.iter().copied()
    }

    /// Return whether any backend is configured in a non-primary tier (`tier > 0`).
    #[inline]
    #[must_use]
    pub(crate) fn has_non_primary_tiers(&self) -> bool {
        self.sorted_tiers.last().is_some_and(|&tier| tier > 0)
    }

    /// Iterate backend IDs within a tier.
    pub(crate) fn backend_ids_in_tier(&self, tier: u8) -> impl Iterator<Item = BackendId> + '_ {
        self.backends
            .iter()
            .filter(move |backend| backend.tier == tier)
            .map(|backend| backend.id)
    }

    /// Create a new backend selector with weighted round-robin strategy (default)
    #[must_use]
    pub fn new() -> Self {
        Self::with_strategy(BackendSelectionStrategy::WeightedRoundRobin)
    }

    /// Create a new backend selector with specified strategy
    #[must_use]
    pub fn with_strategy(strategy: BackendSelectionStrategy) -> Self {
        let selection_strategy = match strategy {
            BackendSelectionStrategy::WeightedRoundRobin => {
                SelectionStrategy::WeightedRoundRobin(WeightedRoundRobin::new(0))
            }
            BackendSelectionStrategy::LeastLoaded => {
                SelectionStrategy::LeastLoaded(LeastLoaded::new())
            }
        };

        Self {
            // Pre-allocate for typical number of backend servers (most setups have 2-8)
            backends: Vec::with_capacity(4),
            strategy: selection_strategy,
            sorted_tiers: smallvec::SmallVec::new(),
            initial_article_probe_counter: AtomicUsize::new(0),
            availability_mask: AvailabilityMask::empty(),
            queue_backpressure_enabled: Self::DEFAULT_QUEUE_BACKPRESSURE_ENABLED,
            queue_backpressure_limits: QueuePressureLimits::default(),
            queue_backpressure_all_busy_sleep_ms:
                Self::DEFAULT_QUEUE_BACKPRESSURE_ALL_BUSY_SLEEP_MS,
            tier_slot_notify: smallvec::SmallVec::new(),
        }
    }

    /// Configure queue-pressure routing behavior.
    #[must_use]
    pub fn with_queue_backpressure(
        mut self,
        enabled: bool,
        limits: QueuePressureLimits,
        all_busy_sleep_ms: u64,
    ) -> Self {
        self.queue_backpressure_enabled = enabled;
        self.queue_backpressure_limits = limits;
        self.queue_backpressure_all_busy_sleep_ms = all_busy_sleep_ms;
        self
    }

    /// Add a backend server to the router
    ///
    /// # Arguments
    /// * `name` - Human-readable name for logging
    /// * `provider` - Connection pool provider
    /// * `tier` - Server tier (lower = higher priority, 0 is highest)
    ///
    /// Returns the assigned `BackendId`. Each proxy port owns one router;
    /// production setup adds servers in config order, so backend IDs stay contiguous.
    pub fn add_backend(
        &mut self,
        name: ServerName,
        provider: DeadpoolConnectionProvider,
        tier: u8,
    ) -> BackendId {
        let slot = AvailabilitySlot::new(self.backends.len()).expect("backend count fits bitmap");
        self.add_backend_with_slot(name, provider, tier, slot)
    }

    pub(crate) fn add_backend_with_slot(
        &mut self,
        name: ServerName,
        provider: DeadpoolConnectionProvider,
        tier: u8,
        availability_slot: AvailabilitySlot,
    ) -> BackendId {
        self.add_backend_with_slot_and_queue(name, provider, tier, availability_slot, None)
    }

    pub(crate) fn add_backend_with_slot_and_queue(
        &mut self,
        name: ServerName,
        provider: DeadpoolConnectionProvider,
        tier: u8,
        availability_slot: AvailabilitySlot,
        pipeline_queue: Option<Arc<backend_queue::BackendQueue>>,
    ) -> BackendId {
        let backend_id = BackendId::from_index(self.backends.len());
        let max_connections = provider.max_size();

        // Update strategy-specific state
        match &mut self.strategy {
            SelectionStrategy::WeightedRoundRobin(wrr) => {
                let old_weight = TotalWeight::new(wrr.total_weight());
                let new_weight = TotalWeight::new(old_weight.get() + max_connections);
                wrr.set_total_weight(new_weight.get());

                // Calculate this backend's share of traffic
                let traffic_share = TrafficShare::from_weight(max_connections, new_weight);

                info!(
                    "Added backend {:?} ({}) tier {} with {} connections - will receive {:.1}% of traffic (total weight: {} -> {}) [weighted round-robin]",
                    backend_id,
                    name,
                    tier,
                    max_connections,
                    traffic_share.get(),
                    old_weight,
                    new_weight
                );
            }
            SelectionStrategy::LeastLoaded(_) => {
                info!(
                    "Added backend {:?} ({}) tier {} with {} connections [least-loaded strategy]",
                    backend_id, name, tier, max_connections
                );
            }
        }

        self.backends.push(BackendInfo {
            id: backend_id,
            availability_slot,
            name,
            provider,
            pending_count: PendingCount::new(),
            stateful_count: StatefulCount::new(),
            tier,
            pipeline_queue,
            service_time: ServiceTimeEwma::new(),
        });
        self.availability_mask.insert(availability_slot);

        // H4: Maintain sorted unique tiers (avoids Vec allocation in select_backend hot path)
        if !self.sorted_tiers.contains(&tier) {
            self.sorted_tiers.push(tier);
            self.sorted_tiers.sort_unstable();
            self.tier_slot_notify
                .push((tier, Arc::new(tokio::sync::Notify::new())));
        }

        backend_id
    }

    /// Select the next backend using the configured strategy with tier-aware prioritization
    ///
    /// Selection is tier-aware: backends with lower tier numbers are tried first.
    /// Within each tier, the configured strategy applies:
    /// - **Weighted round-robin**: Distributes proportionally to `max_connections`
    /// - **Least-loaded**: Routes to backend with fewest pending requests
    ///
    /// # Arguments
    /// * `availability` - Optional filter to restrict selection to available backends
    fn select_backend(
        &self,
        availability: Option<&ArticleAvailability>,
        suppressed_backends: &SuppressedBackends,
        mut after_hard_depth_snapshot: impl FnMut(u8),
        saturation_policy: TierSaturationPolicy,
    ) -> Result<Option<SelectedBackend<'_>>, RouteOrDelayError> {
        if self.backends.is_empty() {
            return Ok(None);
        }

        let is_available = |backend: &&BackendInfo| {
            !suppressed_backends.contains(backend.id)
                && availability.is_none_or(|avail| avail.should_try_slot(backend.availability_slot))
        };

        for &tier in &self.sorted_tiers {
            let mut available_mask = 0usize;
            let mut eligible_indices = SmallVec::<[usize; 8]>::new();
            for (idx, backend) in self.backends.iter().enumerate() {
                if backend.tier != tier || !is_available(&backend) {
                    continue;
                }
                available_mask |= backend.id.availability_bit();
                eligible_indices.push(idx);
            }

            if tracing::enabled!(tracing::Level::DEBUG) {
                tracing::debug!(
                    tier = tier,
                    available_in_tier = available_mask.count_ones(),
                    "Checking tier for available backends"
                );
            }

            if eligible_indices.is_empty() {
                after_hard_depth_snapshot(tier);
                if self.tier_blocked_by_suppression(tier, availability, suppressed_backends) {
                    return Ok(None);
                }

                tracing::debug!(tier = tier, "No available backends in tier, trying next");
                continue;
            }

            if eligible_indices.len() == 1 {
                let backend = &self.backends[eligible_indices[0]];
                if backend.provider.max_size() == 0 {
                    after_hard_depth_snapshot(tier);
                    if self.tier_blocked_by_suppression(tier, availability, suppressed_backends) {
                        return Ok(None);
                    }
                    tracing::debug!(tier = tier, "No available backends in tier, trying next");
                    continue;
                }
                if saturation_policy != TierSaturationPolicy::AllowOversubscription
                    && self.queue_backpressure_enabled
                    && self.queue_backpressure_all_busy_sleep_ms > 0
                {
                    let (over_hard, _) = self.snapshot_backend_hard_depth(backend, false);
                    if over_hard {
                        return Err(RouteOrDelayError::BackpressureDelay(Duration::from_millis(
                            self.queue_backpressure_all_busy_sleep_ms,
                        )));
                    }
                }
                after_hard_depth_snapshot(tier);
                let selected = SelectedBackend {
                    backend,
                    pending_snapshot: None,
                };
                if tracing::enabled!(tracing::Level::TRACE) {
                    self.debug_log_selection_candidates(tier, availability, Some(backend.id));
                }
                tracing::debug!(
                    backend_id = selected.backend.id.as_index(),
                    backend_name = selected.backend.name.as_str(),
                    tier = tier,
                    "Selected backend"
                );
                return Ok(Some(selected));
            }

            let needs_least_loaded = matches!(self.strategy, SelectionStrategy::LeastLoaded(_));
            let need_hard_depth = self.queue_backpressure_enabled;
            let mut non_over_hard_mask = 0usize;
            let mut snapshots = SmallVec::<[TierCandidateSnapshot<'_>; 8]>::new();

            for &idx in &eligible_indices {
                let backend = &self.backends[idx];
                let (over_hard, status_and_pending) = if need_hard_depth {
                    self.snapshot_backend_hard_depth(backend, needs_least_loaded)
                } else if needs_least_loaded {
                    (
                        false,
                        Some((
                            backend.provider.status_counts(),
                            backend.pending_count.get(),
                        )),
                    )
                } else {
                    (false, None)
                };

                if need_hard_depth && !over_hard {
                    non_over_hard_mask |= backend.id.availability_bit();
                }

                let (status, pending) = match status_and_pending {
                    Some((status, pending)) => (Some(status), pending),
                    None => (None, 0),
                };
                snapshots.push(TierCandidateSnapshot {
                    backend,
                    pending,
                    status,
                });
            }

            if saturation_policy == TierSaturationPolicy::WaitIfTierFullOrDelayIfOverHard
                && needs_least_loaded
                && snapshots.iter().all(|candidate| {
                    candidate.status.is_some_and(|status| {
                        status.max_size > 0 && candidate.pending >= status.max_size
                    })
                })
            {
                after_hard_depth_snapshot(tier);
                return Err(RouteOrDelayError::WaitForTierSlot);
            }

            if saturation_policy != TierSaturationPolicy::AllowOversubscription
                && self.queue_backpressure_enabled
                && self.queue_backpressure_all_busy_sleep_ms > 0
                && non_over_hard_mask == 0
            {
                return Err(RouteOrDelayError::BackpressureDelay(Duration::from_millis(
                    self.queue_backpressure_all_busy_sleep_ms,
                )));
            }

            after_hard_depth_snapshot(tier);

            let eligible_mask = if non_over_hard_mask != 0 {
                non_over_hard_mask
            } else {
                available_mask
            };

            let tier_filter = |b: &&BackendInfo| (eligible_mask & b.id.availability_bit()) != 0;

            let selected = if availability
                .is_some_and(|avail| !self.availability_missing_in_tier(avail, tier))
            {
                match &self.strategy {
                    SelectionStrategy::WeightedRoundRobin(_) => self
                        .select_capacity_weighted(tier_filter)
                        .map(|backend| SelectedBackend {
                            backend,
                            pending_snapshot: None,
                        }),
                    SelectionStrategy::LeastLoaded(_) => {
                        self.select_least_loaded_from_snapshots(&snapshots, eligible_mask)
                    }
                }
            } else {
                match &self.strategy {
                    SelectionStrategy::WeightedRoundRobin(_) => self.select_weighted(tier_filter),
                    SelectionStrategy::LeastLoaded(_) => {
                        self.select_least_loaded_from_snapshots(&snapshots, eligible_mask)
                    }
                }
            };
            if tracing::enabled!(tracing::Level::TRACE) {
                self.debug_log_selection_candidates(
                    tier,
                    availability,
                    selected.as_ref().map(|selected| selected.backend.id),
                );
            }

            if let Some(selected) = selected {
                tracing::debug!(
                    backend_id = selected.backend.id.as_index(),
                    backend_name = selected.backend.name.as_str(),
                    tier = tier,
                    "Selected backend"
                );
                return Ok(Some(selected));
            }

            if self.tier_blocked_by_suppression(tier, availability, suppressed_backends) {
                return Ok(None);
            }

            tracing::debug!(tier = tier, "No available backends in tier, trying next");
        }

        // All tiers exhausted
        tracing::debug!("All tiers exhausted, no backends available");
        Ok(None)
    }

    fn tier_blocked_by_suppression(
        &self,
        tier: u8,
        availability: Option<&ArticleAvailability>,
        suppressed_backends: &SuppressedBackends,
    ) -> bool {
        let blocked = availability.is_some()
            && self.backends.iter().any(|backend| {
                backend.tier == tier
                    && availability
                        .is_none_or(|avail| avail.should_try_slot(backend.availability_slot))
            });
        if blocked {
            tracing::debug!(
                tier = tier,
                suppressed_backends = format_args!("{:08b}", suppressed_backends.bits()),
                "No selectable backend remains in current tier after transient suppressions"
            );
        }
        blocked
    }

    /// Evaluate hard queue depth while avoiding `pool.status()` whenever atomic
    /// pending and waiter counters prove the queue is within the hard limit.
    fn snapshot_backend_hard_depth(
        &self,
        backend: &BackendInfo,
        capture_status_for_load: bool,
    ) -> (bool, Option<(DeadpoolStatusCounts, usize)>) {
        let pending = backend.pending_count.get();
        let max_size = backend.provider.max_size();
        if max_size == 0 {
            if capture_status_for_load {
                return (
                    false,
                    Some((
                        DeadpoolStatusCounts {
                            available: 0,
                            size: 0,
                            max_size: 0,
                            waiting: 0,
                        },
                        pending,
                    )),
                );
            }
            return (false, None);
        }

        let hard_limit = Self::queue_depth_limit(max_size, self.queue_backpressure_limits.hard());
        let pipeline_window = backend
            .pipeline_queue
            .as_ref()
            .map_or(0, |queue| max_size.saturating_mul(queue.max_batch_size()));
        if hard_limit > 0
            && pending <= pipeline_window.saturating_add(hard_limit)
            && !backend.provider.has_checkout_waiters()
        {
            let status = capture_status_for_load.then(|| backend.provider.status_counts());
            return (false, status.map(|s| (s, pending)));
        }

        let status = backend.provider.status_counts();
        let checked_out = status.size.saturating_sub(status.available);
        let over_hard = self.exceeds_hard_queue_depth_for_backend(
            backend,
            pending,
            checked_out,
            status.waiting,
            status.max_size,
        );
        (over_hard, Some((status, pending)))
    }

    fn availability_missing_in_tier(&self, availability: &ArticleAvailability, tier: u8) -> bool {
        self.backends.iter().any(|backend| {
            backend.tier == tier && availability.is_missing_slot(backend.availability_slot)
        })
    }

    #[inline]
    pub(crate) const fn availability_mask(&self) -> AvailabilityMask {
        self.availability_mask
    }

    /// Select a backend by capacity weight, independent of current pending load.
    fn select_capacity_weighted<F>(&self, filter: F) -> Option<&BackendInfo>
    where
        F: Fn(&&BackendInfo) -> bool,
    {
        let total_weight: usize = self
            .backends
            .iter()
            .filter(&filter)
            .map(|b| b.provider.max_size())
            .sum();

        if total_weight == 0 {
            return None;
        }

        let position = self
            .initial_article_probe_counter
            .fetch_add(1, Ordering::Relaxed)
            % total_weight;

        self.backends
            .iter()
            .filter(&filter)
            .scan(0, |cumulative, backend| {
                *cumulative += backend.provider.max_size();
                Some((*cumulative, backend))
            })
            .find(|(cumulative_weight, _)| position < *cumulative_weight)
            .map(|(_, backend)| backend)
            .or_else(|| self.backends.iter().find(&filter))
    }

    fn debug_log_selection_candidates(
        &self,
        tier: u8,
        availability: Option<&ArticleAvailability>,
        selected_backend: Option<BackendId>,
    ) {
        let availability_missing_bits = availability.map_or(0, ArticleAvailability::missing_bits);

        for backend in self.backends.iter().filter(|backend| backend.tier == tier) {
            let status = backend.provider.status_counts();
            let checked_out = status.size.saturating_sub(status.available);
            let pending = backend.pending_count.get();
            let queue_depth = Self::queue_depth_for_backend(
                backend,
                pending,
                checked_out,
                status.waiting,
                status.max_size,
            );
            let active_for_score = Self::active_for_score(pending, checked_out, status.waiting);
            let load_ratio = LoadRatio::from_counts(active_for_score, status.max_size).get();

            tracing::trace!(
                backend_id = backend.id.as_index(),
                backend_name = backend.name.as_str(),
                pool = %backend.provider.name(),
                tier,
                selected = selected_backend == Some(backend.id),
                should_try = availability.is_none_or(|avail| avail.should_try_slot(backend.availability_slot)),
                availability_missing_bits,
                pending,
                checked_out,
                queue_depth,
                over_hard_backpressure = self.exceeds_hard_queue_depth_for_backend(
                    backend,
                    pending,
                    checked_out,
                    status.waiting,
                    status.max_size
                ),
                active_for_score,
                load_ratio,
                pool_available = status.available,
                pool_size = status.size,
                pool_max_size = status.max_size,
                pool_waiting = status.waiting,
                weight = status.max_size,
                "Backend selection candidate"
            );
        }
    }

    /// Returns a short delay when the highest-priority eligible tier is fully hard-saturated.
    #[must_use]
    pub fn queue_backpressure_delay_for_article(
        &self,
        availability: &ArticleAvailability,
        suppressed_backends: SuppressedBackends,
    ) -> Option<Duration> {
        if !self.queue_backpressure_enabled || self.queue_backpressure_all_busy_sleep_ms == 0 {
            return None;
        }

        for &tier in &self.sorted_tiers {
            let mut has_candidate = false;
            let mut has_non_over_hard = false;
            for backend in self.backends.iter().filter(|backend| backend.tier == tier) {
                if suppressed_backends.contains(backend.id)
                    || !availability.should_try_slot(backend.availability_slot)
                {
                    continue;
                }
                has_candidate = true;
                let (over_hard, _) = self.snapshot_backend_hard_depth(backend, false);
                if !over_hard {
                    has_non_over_hard = true;
                    break;
                }
            }

            if has_candidate {
                if has_non_over_hard {
                    return None;
                }
                return Some(Duration::from_millis(
                    self.queue_backpressure_all_busy_sleep_ms,
                ));
            }
        }

        None
    }

    #[inline]
    fn queue_depth_limit(
        max_connections: usize,
        per_connection_percent: crate::types::QueuePressurePercent,
    ) -> usize {
        let product = max_connections.saturating_mul(usize::from(per_connection_percent.get()));
        product.div_ceil(100)
    }

    #[inline]
    const fn queue_depth_for_score(pending: usize, checked_out: usize, waiting: usize) -> usize {
        Self::active_for_score(pending, checked_out, waiting).saturating_sub(checked_out)
    }

    #[inline]
    fn exceeds_hard_queue_depth_for_backend(
        &self,
        backend: &BackendInfo,
        pending: usize,
        checked_out: usize,
        waiting: usize,
        max_connections: usize,
    ) -> bool {
        if !self.queue_backpressure_enabled || max_connections == 0 {
            return false;
        }
        let queue_depth =
            Self::queue_depth_for_backend(backend, pending, checked_out, waiting, max_connections);
        let hard_limit =
            Self::queue_depth_limit(max_connections, self.queue_backpressure_limits.hard());
        queue_depth > hard_limit
    }

    #[inline]
    fn queue_depth_for_backend(
        backend: &BackendInfo,
        pending: usize,
        checked_out: usize,
        waiting: usize,
        max_connections: usize,
    ) -> usize {
        if let Some(queue) = &backend.pipeline_queue {
            let pipeline_window = max_connections.saturating_mul(queue.max_batch_size());
            Self::active_for_score(pending, checked_out, waiting).saturating_sub(pipeline_window)
        } else {
            Self::queue_depth_for_score(pending, checked_out, waiting)
        }
    }

    #[inline]
    fn queue_soft_pressure_penalty_for_backend(
        &self,
        backend: &BackendInfo,
        pending: usize,
        checked_out: usize,
        waiting: usize,
        max_connections: usize,
    ) -> usize {
        if !self.queue_backpressure_enabled || max_connections == 0 {
            return 0;
        }
        let queue_depth =
            Self::queue_depth_for_backend(backend, pending, checked_out, waiting, max_connections);
        let soft_limit =
            Self::queue_depth_limit(max_connections, self.queue_backpressure_limits.soft());
        queue_depth.saturating_sub(soft_limit)
    }

    fn exact_load_ratio_from_status_counts(
        &self,
        backend: &BackendInfo,
        status: DeadpoolStatusCounts,
        pending: usize,
    ) -> Option<ExactLoadRatio> {
        let capacity = std::num::NonZeroUsize::new(status.max_size)?;
        let checked_out = status.size.saturating_sub(status.available);
        let raw_active = Self::active_for_score(pending, checked_out, status.waiting);
        let queue_penalty = self.queue_soft_pressure_penalty_for_backend(
            backend,
            pending,
            checked_out,
            status.waiting,
            capacity.get(),
        );
        let waiting_for_score = status.waiting.saturating_add(queue_penalty);
        let active = Self::active_for_score(pending, checked_out, waiting_for_score);
        Some(ExactLoadRatio::with_saturation(
            raw_active >= capacity.get(),
            active,
            capacity,
        ))
    }

    fn select_least_loaded_from_snapshots<'a>(
        &self,
        snapshots: &[TierCandidateSnapshot<'a>],
        eligible_mask: usize,
    ) -> Option<SelectedBackend<'a>> {
        let SelectionStrategy::LeastLoaded(least_loaded) = &self.strategy else {
            unreachable!("select_least_loaded_from_snapshots called for non-LeastLoaded strategy");
        };

        let all_measured = snapshots
            .iter()
            .filter(|candidate| (eligible_mask & candidate.backend.id.availability_bit()) != 0)
            .all(|candidate| candidate.backend.service_time.get().is_some());

        let mut selected: Option<SelectedBackend<'a>> = None;
        let mut selected_unweighted: Option<ExactLoadRatio> = None;
        let mut selected_weighted: Option<ServiceWeightedLoadScore> = None;
        let mut ties = 0usize;

        for candidate in snapshots {
            if (eligible_mask & candidate.backend.id.availability_bit()) == 0 {
                continue;
            }
            let status = candidate
                .status
                .expect("LeastLoaded candidate snapshot includes pool status");

            let ordering = if all_measured {
                let Some(capacity) = std::num::NonZeroUsize::new(status.max_size) else {
                    continue;
                };
                let Some(service_us) = candidate.backend.service_time.get() else {
                    continue;
                };
                let checked_out = status.size.saturating_sub(status.available);
                let raw_active =
                    Self::active_for_score(candidate.pending, checked_out, status.waiting);
                let queue_penalty = self.queue_soft_pressure_penalty_for_backend(
                    candidate.backend,
                    candidate.pending,
                    checked_out,
                    status.waiting,
                    capacity.get(),
                );
                let waiting_for_score = status.waiting.saturating_add(queue_penalty);
                let active =
                    Self::active_for_score(candidate.pending, checked_out, waiting_for_score);
                let score = ServiceWeightedLoadScore::with_saturation(
                    raw_active >= capacity.get(),
                    active,
                    capacity,
                    service_us,
                );
                let ord = match selected_weighted {
                    Some(best) => score.cmp(&best),
                    None => std::cmp::Ordering::Less,
                };
                if ord == std::cmp::Ordering::Less {
                    selected_weighted = Some(score);
                }
                ord
            } else {
                let Some(load) = self.exact_load_ratio_from_status_counts(
                    candidate.backend,
                    status,
                    candidate.pending,
                ) else {
                    continue;
                };
                let ord = match selected_unweighted {
                    Some(best) => load.cmp(&best),
                    None => std::cmp::Ordering::Less,
                };
                if ord == std::cmp::Ordering::Less {
                    selected_unweighted = Some(load);
                }
                ord
            };

            match ordering {
                std::cmp::Ordering::Less => {
                    selected = Some(SelectedBackend {
                        backend: candidate.backend,
                        pending_snapshot: Some(candidate.pending),
                    });
                    ties = 1;
                }
                std::cmp::Ordering::Equal => {
                    ties += 1;
                    if least_loaded.should_replace_tie(ties) {
                        selected = Some(SelectedBackend {
                            backend: candidate.backend,
                            pending_snapshot: Some(candidate.pending),
                        });
                    }
                }
                std::cmp::Ordering::Greater => {}
            }
        }

        selected
    }

    #[inline]
    const fn active_for_score(pending: usize, checked_out: usize, waiting: usize) -> usize {
        let checked_out_with_waiters = checked_out.saturating_add(waiting);
        if pending > checked_out_with_waiters {
            pending
        } else {
            checked_out_with_waiters
        }
    }

    /// Select a backend using weighted round-robin from backends matching the filter
    fn select_weighted<F>(&self, filter: F) -> Option<SelectedBackend<'_>>
    where
        F: Fn(&&BackendInfo) -> bool,
    {
        match &self.strategy {
            SelectionStrategy::WeightedRoundRobin(wrr) => {
                // Sum weights for backends passing filter
                let total_weight: usize = self
                    .backends
                    .iter()
                    .filter(&filter)
                    .map(|b| b.provider.max_size())
                    .sum();

                if total_weight == 0 {
                    return None; // No backends match filter
                }

                // Select position in weighted distribution
                let position = wrr.select_with_weight(total_weight)?;

                // Find backend at that position
                self.backends
                    .iter()
                    .filter(&filter)
                    .scan(0, |cumulative, backend| {
                        *cumulative += backend.provider.max_size();
                        Some((*cumulative, backend))
                    })
                    .find(|(cumulative_weight, _)| position < *cumulative_weight)
                    .map(|(_, backend)| backend)
                    .or_else(|| {
                        // Fallback: first backend matching filter
                        self.backends.iter().find(&filter)
                    })
                    .map(|backend| SelectedBackend {
                        backend,
                        pending_snapshot: None,
                    })
            }
            SelectionStrategy::LeastLoaded(_) => {
                unreachable!("LeastLoaded selection uses snapshotted tier state")
            }
        }
    }

    /// Select a backend for a client request.
    ///
    /// # Errors
    /// Returns an error when no backend remains eligible.
    pub fn route<Mode: RouteMode>(&self, request: RouteRequest<'_, Mode>) -> Result<Mode::Output> {
        self.route_selected_backend(&request, |_| {})
    }

    /// Check hard queue backpressure and route an article request in a single tier snapshot.
    ///
    /// # Errors
    /// Returns an error when no backend remains eligible.
    pub fn route_article_or_delay(
        &self,
        request: &RouteRequest<'_, ArticleRoute<'_>>,
    ) -> Result<ArticleRouteDecision> {
        if !self.queue_backpressure_enabled || self.queue_backpressure_all_busy_sleep_ms == 0 {
            return self
                .route(request.clone())
                .map(ArticleRouteDecision::Selected);
        }

        match self.route_selected_backend_with_policy(
            request,
            |_| {},
            TierSaturationPolicy::DelayIfAllOverHard,
        ) {
            Ok(backend) => Ok(ArticleRouteDecision::Selected(backend)),
            Err(RouteOrDelayError::BackpressureDelay(delay)) => {
                Ok(ArticleRouteDecision::BackpressureDelay(delay))
            }
            Err(RouteOrDelayError::WaitForTierSlot) => {
                unreachable!("DelayIfAllOverHard never returns WaitForTierSlot")
            }
            Err(RouteOrDelayError::NoBackend(err)) => Err(err),
        }
    }

    /// Route an article request, asking callers to late-bind wait when every
    /// eligible backend in a multi-backend least-loaded tier already has
    /// `pending >= max_size`.
    ///
    /// # Errors
    /// Returns an error when no backend remains eligible.
    pub fn route_article_or_wait(
        &self,
        request: &RouteRequest<'_, ArticleRoute<'_>>,
    ) -> Result<ArticleDispatchDecision> {
        match self.route_selected_backend_with_policy(
            request,
            |_| {},
            TierSaturationPolicy::WaitIfTierFullOrDelayIfOverHard,
        ) {
            Ok(backend) => Ok(ArticleDispatchDecision::Selected(backend)),
            Err(RouteOrDelayError::WaitForTierSlot) => Ok(ArticleDispatchDecision::WaitForTierSlot),
            Err(RouteOrDelayError::BackpressureDelay(delay)) => {
                Ok(ArticleDispatchDecision::BackpressureDelay(delay))
            }
            Err(RouteOrDelayError::NoBackend(err)) => Err(err),
        }
    }

    /// Return the highest-priority tier that still has an eligible backend for
    /// `request`.
    #[inline]
    #[must_use]
    pub(crate) fn active_tier_for_request(
        &self,
        request: &RouteRequest<'_, ArticleRoute<'_>>,
    ) -> Option<u8> {
        let availability = request.mode.availability;
        self.sorted_tiers.iter().copied().find(|&tier| {
            self.backends.iter().any(|backend| {
                backend.tier == tier
                    && !request.suppressed_backends.contains(backend.id)
                    && availability.should_try_slot(backend.availability_slot)
            })
        })
    }

    /// Return a future notified whenever a backend in `tier` finishes a command
    /// and releases a pending tier slot.
    #[inline]
    pub fn slot_available_notified_for_tier(
        &self,
        tier: u8,
    ) -> Option<tokio::sync::futures::Notified<'_>> {
        self.tier_slot_notify
            .iter()
            .find(|(candidate, _)| *candidate == tier)
            .map(|(_, notify)| notify.notified())
    }

    /// Register a backpressure waiter on every eligible backend in the active
    /// tier so retained batch leases yield back to the pool.
    #[must_use]
    pub(crate) fn enter_backpressure_wait(
        &self,
        request: &RouteRequest<'_, ArticleRoute<'_>>,
    ) -> SmallVec<[crate::pool::BackpressureWaitGuard; 4]> {
        let availability = request.mode.availability;
        let mut guards = SmallVec::new();
        for &tier in &self.sorted_tiers {
            for backend in self.backends.iter().filter(|backend| backend.tier == tier) {
                if !request.suppressed_backends.contains(backend.id)
                    && availability.should_try_slot(backend.availability_slot)
                {
                    guards.push(backend.provider.enter_backpressure_wait());
                }
            }
            if !guards.is_empty() {
                break;
            }
        }
        guards
    }

    /// Record a successful article/body delivery duration for least-loaded
    /// service-time weighting.
    #[inline]
    pub fn record_backend_service_time(&self, backend_id: BackendId, duration: Duration) {
        if let Some(backend) = self.find_backend(backend_id) {
            backend.service_time.record(duration);
        }
    }

    fn route_selected_backend<Mode: RouteMode>(
        &self,
        request: &RouteRequest<'_, Mode>,
        after_hard_depth_snapshot: impl FnMut(u8),
    ) -> Result<Mode::Output> {
        match self.route_selected_backend_with_policy(
            request,
            after_hard_depth_snapshot,
            TierSaturationPolicy::AllowOversubscription,
        ) {
            Ok(output) => Ok(output),
            Err(RouteOrDelayError::BackpressureDelay(_) | RouteOrDelayError::WaitForTierSlot) => {
                unreachable!("AllowOversubscription never returns delay or wait")
            }
            Err(RouteOrDelayError::NoBackend(err)) => Err(err),
        }
    }

    fn route_selected_backend_with_policy<Mode: RouteMode>(
        &self,
        request: &RouteRequest<'_, Mode>,
        mut after_hard_depth_snapshot: impl FnMut(u8),
        saturation_policy: TierSaturationPolicy,
    ) -> std::result::Result<Mode::Output, RouteOrDelayError> {
        loop {
            let availability = Mode::availability(request);
            let selected = match self.select_backend(
                availability,
                &request.suppressed_backends,
                &mut after_hard_depth_snapshot,
                saturation_policy,
            ) {
                Ok(Some(selected)) => selected,
                Ok(None) => {
                    return Err(RouteOrDelayError::NoBackend(anyhow::anyhow!(
                        "No backends available for routing (total backends: {})",
                        self.backends.len()
                    )));
                }
                Err(err) => return Err(err),
            };
            let backend = selected.backend;
            let output = Mode::output(request, backend).map_err(RouteOrDelayError::NoBackend)?;

            let reserved = if let Some(observed) = selected.pending_snapshot {
                backend.pending_count.try_increment_from(observed)
            } else {
                backend.pending_count.increment();
                true
            };
            if !reserved {
                continue;
            }

            debug!(
                "Selected backend {:?} ({}) for command",
                backend.id, backend.name
            );

            return Ok(output);
        }
    }

    /// Mark a command as complete, decrementing the pending count
    pub fn complete_command(&self, backend_id: BackendId) {
        if let Some(backend) = self.find_backend(backend_id) {
            backend.pending_count.decrement();
            if let Some((_, notify)) = self
                .tier_slot_notify
                .iter()
                .find(|(tier, _)| *tier == backend.tier)
            {
                notify.notify_one();
            }
        }
    }

    /// Manually increment pending count for a specific backend
    /// Used when directly selecting a backend instead of using `route`.
    pub fn mark_backend_pending(&self, backend_id: BackendId) {
        if let Some(backend) = self.find_backend(backend_id) {
            backend.pending_count.increment();
        }
    }

    /// Get the connection provider for a backend
    #[must_use]
    pub fn backend_provider(&self, backend_id: BackendId) -> Option<&DeadpoolConnectionProvider> {
        self.find_backend(backend_id).map(|b| &b.provider)
    }

    /// Get the number of backends
    #[must_use]
    #[inline]
    pub fn backend_count(&self) -> BackendCount {
        BackendCount::from_router_len(self.backends.len())
    }

    /// Get total weight (sum of all `max_connections`)
    /// Only applicable for weighted round-robin strategy
    #[must_use]
    #[inline]
    pub fn total_weight(&self) -> TotalWeight {
        match &self.strategy {
            SelectionStrategy::WeightedRoundRobin(wrr) => TotalWeight::new(wrr.total_weight()),
            SelectionStrategy::LeastLoaded(_) => {
                // Least-loaded does not use weights; expose aggregate capacity.
                TotalWeight::new(self.backends.iter().map(|b| b.provider.max_size()).sum())
            }
        }
    }

    /// Get backend load (pending requests) for monitoring
    ///
    /// Returns a clone of the `PendingCount` for the backend, allowing the caller
    /// to query the current value or track it over time.
    #[must_use]
    pub fn backend_load(&self, backend_id: BackendId) -> Option<PendingCount> {
        self.find_backend(backend_id)
            .map(|b| b.pending_count.clone())
    }

    /// Try to acquire a stateful connection slot for hybrid mode
    /// Returns true if acquisition succeeded (within max_connections-1 limit)
    /// Returns false if all stateful slots are taken (need to keep 1 for PCR)
    pub fn try_acquire_stateful(&self, backend_id: BackendId) -> bool {
        self.find_backend(backend_id).is_some_and(|backend| {
            // Get max connections from the provider's pool
            let max_connections = backend.provider.max_size();

            // Reserve 1 connection for per-command routing
            let max_stateful = max_connections.saturating_sub(1);

            // Try to acquire slot using StatefulCount's atomic logic
            let acquired = backend.stateful_count.try_acquire(max_stateful);

            if acquired {
                debug!(
                    "Backend {:?} ({}) acquired stateful slot: {}/{}",
                    backend_id,
                    backend.name,
                    backend.stateful_count.get(),
                    max_stateful
                );
            } else {
                debug!(
                    "Backend {:?} ({}) stateful limit reached: {}/{}",
                    backend_id,
                    backend.name,
                    backend.stateful_count.get(),
                    max_stateful
                );
            }

            acquired
        })
    }

    /// Release a stateful connection slot
    pub fn release_stateful(&self, backend_id: BackendId) {
        if let Some(backend) = self.find_backend(backend_id) {
            // Atomically decrement using StatefulCount's release method
            match backend.stateful_count.release() {
                Ok(prev) => {
                    debug!(
                        "Backend {:?} ({}) released stateful slot: {}/{}",
                        backend_id,
                        backend.name,
                        prev - 1,
                        backend.provider.max_size().saturating_sub(1)
                    );
                }
                Err(0) => {
                    debug!(
                        "Backend {:?} ({}) release_stateful called when count already 0",
                        backend_id, backend.name
                    );
                }
                Err(other) => unreachable!(
                    "Unexpected error in release: got Err({other}), expected only Err(0)"
                ),
            }
        }
    }

    /// Get the number of stateful connections for a backend
    ///
    /// Returns a clone of the `StatefulCount` for the backend, allowing the caller
    /// to query the current value or track it over time.
    #[must_use]
    pub fn stateful_count(&self, backend_id: BackendId) -> Option<StatefulCount> {
        self.find_backend(backend_id)
            .map(|b| b.stateful_count.clone())
    }

    /// Get the load ratio for a backend (pending / `max_connections`)
    ///
    /// Lower ratios indicate less loaded backends. Range: 0.0 (empty) to `f64::MAX` (no capacity).
    #[must_use]
    pub fn backend_load_ratio(&self, backend_id: BackendId) -> Option<LoadRatio> {
        self.find_backend(backend_id)
            .map(backend_info::BackendInfo::load_ratio)
    }

    /// Aggregate `(active, max_size)` load ratio for a backend across multiple worker routers.
    #[must_use]
    pub fn aggregate_backend_load_ratio(
        routers: &[Arc<Self>],
        backend_id: BackendId,
    ) -> Option<LoadRatio> {
        let mut total_active = 0usize;
        let mut total_max_size = 0usize;
        let mut found = false;

        for router in routers {
            if let Some(backend) = router.find_backend(backend_id) {
                found = true;
                let (active, max_size) = backend.load_counts();
                total_active += active;
                total_max_size += max_size;
            }
        }

        if !found {
            return None;
        }

        Some(LoadRatio::from_counts(total_active, total_max_size))
    }

    /// Get the traffic share percentage for a backend
    ///
    /// Only applicable for weighted round-robin strategy. Returns the percentage
    /// of traffic this backend should receive based on its `max_connections`.
    #[must_use]
    pub fn backend_traffic_share(&self, backend_id: BackendId) -> Option<TrafficShare> {
        self.find_backend(backend_id).map(|b| {
            let total = self.total_weight();
            TrafficShare::from_weight(b.provider.max_size(), total)
        })
    }

    /// Aggregate traffic share percentage for a backend across multiple worker routers.
    #[must_use]
    pub fn aggregate_backend_traffic_share(
        routers: &[Arc<Self>],
        backend_id: BackendId,
    ) -> Option<TrafficShare> {
        let mut backend_weight = 0usize;
        let mut total_weight = 0usize;
        let mut found = false;

        for router in routers {
            total_weight += router.total_weight().get();
            if let Some(backend) = router.find_backend(backend_id) {
                found = true;
                backend_weight += backend.provider.max_size();
            }
        }

        found.then(|| TrafficShare::from_weight(backend_weight, TotalWeight::new(total_weight)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn suppressed(backends: &[BackendId]) -> SuppressedBackends {
        let mut suppressed = SuppressedBackends::empty();
        for backend in backends {
            suppressed.suppress(*backend);
        }
        suppressed
    }

    fn make_router_with_backend() -> (Arc<BackendSelector>, BackendId) {
        let mut selector = BackendSelector::new();
        let backend_id = BackendId::from_index(0);
        let provider = crate::pool::DeadpoolConnectionProvider::new(
            "localhost".to_string(),
            119,
            "test".to_string(),
            10,
            None,
            None,
        );
        selector.add_backend(
            ServerName::try_new("test-server".to_string()).unwrap(),
            provider,
            0,
        );
        (Arc::new(selector), backend_id)
    }

    #[test]
    fn backend_count_iterates_only_constructible_backend_ids() {
        let count = BackendCount::try_new(3).expect("count fits availability bitmap");
        let ids: Vec<_> = count.backend_ids().collect();

        assert_eq!(
            ids,
            vec![
                BackendId::from_index(0),
                BackendId::from_index(1),
                BackendId::from_index(2)
            ]
        );
        assert_eq!(BackendCount::try_new(BackendCount::MAX + 1), None);
    }

    #[test]
    fn command_guard_decrements_on_drop() {
        let (router, backend_id) = make_router_with_backend();

        // Manual guard increments on creation and decrements on drop.
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 0);
        {
            let _guard = BackendSelector::guard_for_manual_backend(router.clone(), backend_id);
            assert_eq!(router.backend_load(backend_id).unwrap().get(), 1);
        }
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 0);
    }

    #[test]
    fn command_guard_explicit_complete() {
        let (router, backend_id) = make_router_with_backend();

        let guard = BackendSelector::guard_for_manual_backend(router.clone(), backend_id);
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 1);
        guard.complete();
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 0);
    }

    #[test]
    fn command_guard_no_double_decrement() {
        let (router, backend_id) = make_router_with_backend();

        // Explicit complete + drop should only decrement once
        let guard = BackendSelector::guard_for_manual_backend(router.clone(), backend_id);
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 1);
        guard.complete();
        // After complete(), count should be 0; drop should be a no-op
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 0);
        // If double-decrement happened, we'd see wrapping (very large number)
        // Since we're at 0 already and drop is a no-op, this confirms correctness
    }

    #[test]
    fn command_guard_backend_id_accessor() {
        let (router, backend_id) = make_router_with_backend();
        let guard = BackendSelector::guard_for_routed_backend(router, backend_id);
        assert_eq!(guard.backend_id(), backend_id);
    }

    #[test]
    fn transient_suppression_can_try_same_tier_without_escalating() {
        let mut selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
        for (name, tier) in [("tier0-a", 0), ("tier0-b", 0), ("tier1", 1)] {
            selector.add_backend(
                ServerName::try_new(name.to_string()).unwrap(),
                crate::pool::DeadpoolConnectionProvider::new(
                    "localhost".to_string(),
                    119,
                    name.to_string(),
                    10,
                    None,
                    None,
                ),
                tier,
            );
        }

        let availability = ArticleAvailability::new();
        let backend = selector
            .route(
                RouteRequest::new(ClientId::new())
                    .with_availability(&availability)
                    .suppressing_backends(suppressed(&[BackendId::from_index(0)])),
            )
            .unwrap();

        assert_eq!(backend.backend_id(), BackendId::from_index(1));

        let exhausted_tier0 = selector.route(
            RouteRequest::new(ClientId::new())
                .with_availability(&availability)
                .suppressing_backends(suppressed(&[
                    BackendId::from_index(0),
                    BackendId::from_index(1),
                ])),
        );
        assert!(
            exhausted_tier0.is_err(),
            "transient backend failures must not escalate to tier 1 before tier 0 has all 430s"
        );
    }

    #[test]
    fn first_probe_selection_is_tier_local() {
        let mut selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
        for (name, tier, max_connections) in [
            ("tier0", 0, 10),
            ("tier1-small", 1, 1),
            ("tier1-large", 1, 10),
        ] {
            selector.add_backend(
                ServerName::try_new(name.to_string()).unwrap(),
                crate::pool::DeadpoolConnectionProvider::new(
                    "localhost".to_string(),
                    119,
                    name.to_string(),
                    max_connections,
                    None,
                    None,
                ),
                tier,
            );
        }
        selector.mark_backend_pending(BackendId::from_index(1));

        let mut availability = ArticleAvailability::new();
        availability.record_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap());
        let backend = selector
            .route(RouteRequest::new(ClientId::new()).with_availability(&availability))
            .unwrap();

        assert_eq!(
            backend.backend_id(),
            BackendId::from_index(2),
            "least-loaded must honor load on the first probe in a newly eligible tier"
        );
    }

    #[test]
    fn article_routing_shares_negative_slot_between_transport_backends() {
        let mut selector = BackendSelector::new();
        for name in ["plain", "tls"] {
            selector.add_backend_with_slot(
                ServerName::try_new(name.to_string()).unwrap(),
                crate::pool::DeadpoolConnectionProvider::new(
                    "news.example".to_string(),
                    119,
                    name.to_string(),
                    10,
                    None,
                    None,
                ),
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
        }

        let mut availability = ArticleAvailability::new();
        availability.record_missing_slot(AvailabilitySlot::new(0).unwrap());
        assert!(
            selector
                .route(RouteRequest::new(ClientId::new()).with_availability(&availability))
                .is_err()
        );
    }

    #[test]
    fn active_for_score_accounts_for_pool_waiters() {
        assert_eq!(BackendSelector::active_for_score(5, 40, 10), 50);
        assert_eq!(BackendSelector::active_for_score(80, 40, 10), 80);
        assert_eq!(
            BackendSelector::active_for_score(0, usize::MAX, 1),
            usize::MAX
        );
    }

    #[test]
    fn queue_depth_limit_scales_with_connection_count() {
        assert_eq!(
            BackendSelector::queue_depth_limit(
                40,
                crate::types::QueuePressurePercent::try_new(25).unwrap(),
            ),
            10
        );
        assert_eq!(
            BackendSelector::queue_depth_limit(
                50,
                crate::types::QueuePressurePercent::try_new(25).unwrap(),
            ),
            13
        );
        assert_eq!(
            BackendSelector::queue_depth_limit(
                40,
                crate::types::QueuePressurePercent::try_new(50).unwrap(),
            ),
            20
        );
        assert_eq!(
            BackendSelector::queue_depth_limit(
                50,
                crate::types::QueuePressurePercent::try_new(50).unwrap(),
            ),
            25
        );
    }

    #[test]
    fn queue_depth_for_score_uses_pending_when_it_exceeds_pool_activity() {
        assert_eq!(BackendSelector::queue_depth_for_score(20, 5, 2), 15);
        assert_eq!(BackendSelector::queue_depth_for_score(3, 5, 2), 2);
    }

    #[test]
    fn availability_routing_honors_least_loaded_when_no_missing_known() {
        let mut selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
        for (name, max_connections) in [("tier0-a", 40), ("tier0-b", 50)] {
            selector.add_backend(
                ServerName::try_new(name.to_string()).unwrap(),
                crate::pool::DeadpoolConnectionProvider::new(
                    "localhost".to_string(),
                    119,
                    name.to_string(),
                    max_connections,
                    None,
                    None,
                ),
                0,
            );
        }

        // Simulate one backend already saturated while the other has headroom.
        for _ in 0..75 {
            selector.mark_backend_pending(BackendId::from_index(1));
        }
        for _ in 0..5 {
            selector.mark_backend_pending(BackendId::from_index(0));
        }

        let availability = ArticleAvailability::new();
        let backend = selector
            .route(RouteRequest::new(ClientId::new()).with_availability(&availability))
            .unwrap();

        assert_eq!(
            backend.backend_id(),
            BackendId::from_index(0),
            "availability routing should not bypass least-loaded when no misses are known"
        );
    }

    #[test]
    fn transient_suppression_does_not_block_escalation_after_real_430s() {
        let mut selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
        for (name, tier) in [("tier0-a", 0), ("tier0-b", 0), ("tier1", 1)] {
            selector.add_backend(
                ServerName::try_new(name.to_string()).unwrap(),
                crate::pool::DeadpoolConnectionProvider::new(
                    "localhost".to_string(),
                    119,
                    name.to_string(),
                    10,
                    None,
                    None,
                ),
                tier,
            );
        }

        let mut availability = ArticleAvailability::new();
        availability.record_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap());
        availability.record_missing_slot(crate::cache::AvailabilitySlot::new(1).unwrap());

        let backend = selector
            .route(
                RouteRequest::new(ClientId::new())
                    .with_availability(&availability)
                    .suppressing_backends(suppressed(&[BackendId::from_index(0)])),
            )
            .unwrap();

        assert_eq!(
            backend.backend_id(),
            BackendId::from_index(2),
            "tier escalation is allowed after tier 0 has authoritative 430s"
        );
    }

    #[test]
    fn zero_suppression_keeps_large_backend_routing_off_the_availability_bitset() {
        let mut selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
        for index in 0..12 {
            selector.add_backend(
                ServerName::try_new(format!("backend-{index}")).unwrap(),
                crate::pool::DeadpoolConnectionProvider::new(
                    "localhost".to_string(),
                    119,
                    format!("backend-{index}"),
                    10,
                    None,
                    None,
                ),
                0,
            );
        }

        let backend = selector
            .route(crate::router::RouteRequest::new(ClientId::new()))
            .unwrap();

        assert!(
            backend.as_index() < 12,
            "routing without suppression must not touch the 8-backend availability bitset"
        );
    }

    #[test]
    fn transient_suppression_handles_backend_index_at_legacy_u8_boundary() {
        let mut selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
        for index in 0..10 {
            selector.add_backend(
                ServerName::try_new(format!("backend-{index}")).unwrap(),
                crate::pool::DeadpoolConnectionProvider::new(
                    "localhost".to_string(),
                    119,
                    format!("backend-{index}"),
                    10,
                    None,
                    None,
                ),
                0,
            );
        }

        let mut suppressed = SuppressedBackends::empty();
        suppressed.suppress(BackendId::from_index(8));
        for index in 0..8 {
            selector.mark_backend_pending(BackendId::from_index(index));
        }
        selector.mark_backend_pending(BackendId::from_index(9));

        let selected = selector
            .route(RouteRequest::new(ClientId::new()).suppressing_backends(suppressed))
            .unwrap();

        assert_ne!(selected, BackendId::from_index(8));
    }

    #[test]
    fn route_succeeds_when_backend_crosses_hard_queue_depth_mid_selection() {
        for strategy in [
            BackendSelectionStrategy::LeastLoaded,
            BackendSelectionStrategy::WeightedRoundRobin,
        ] {
            let mut selector = BackendSelector::with_strategy(strategy);
            selector.add_backend(
                ServerName::try_new("backend-0".to_string()).unwrap(),
                crate::pool::DeadpoolConnectionProvider::new(
                    "localhost".to_string(),
                    119,
                    "backend-0".to_string(),
                    16,
                    None,
                    None,
                ),
                0,
            );
            let backend_id = BackendId::from_index(0);
            // Default hard queue pressure is 50% of 16 = 8 queued requests.
            for _ in 0..8 {
                selector.mark_backend_pending(backend_id);
            }

            let availability = ArticleAvailability::new();
            let request = RouteRequest::new(ClientId::new()).with_availability(&availability);
            let mut injected = false;
            let selected = selector
                .route_selected_backend(&request, |_| {
                    if !injected {
                        injected = true;
                        selector.mark_backend_pending(backend_id);
                    }
                })
                .expect("backend should remain selectable if hard depth is exceeded mid-selection");

            assert_eq!(selected.backend_id(), backend_id);
        }
    }

    #[test]
    fn route_keeps_snapshot_eligibility_in_multi_backend_tier_when_last_non_over_hard_crosses() {
        for strategy in [
            BackendSelectionStrategy::LeastLoaded,
            BackendSelectionStrategy::WeightedRoundRobin,
        ] {
            let mut selector = BackendSelector::with_strategy(strategy);
            for index in 0..2 {
                selector.add_backend(
                    ServerName::try_new(format!("backend-{index}")).unwrap(),
                    crate::pool::DeadpoolConnectionProvider::new(
                        "localhost".to_string(),
                        119,
                        format!("backend-{index}"),
                        16,
                        None,
                        None,
                    ),
                    0,
                );
            }
            let saturated_id = BackendId::from_index(0);
            let eligible_id = BackendId::from_index(1);
            // backend-0 already exceeds hard depth (9 > 8); backend-1 is at the limit (8 <= 8).
            for _ in 0..9 {
                selector.mark_backend_pending(saturated_id);
            }
            for _ in 0..8 {
                selector.mark_backend_pending(eligible_id);
            }

            let availability = ArticleAvailability::new();
            let request = RouteRequest::new(ClientId::new()).with_availability(&availability);
            let mut injected = false;
            let selected = selector
                .route_selected_backend(&request, |_| {
                    if !injected {
                        injected = true;
                        selector.mark_backend_pending(eligible_id);
                    }
                })
                .expect("snapshot should preserve backend-1 across selector passes");

            assert_eq!(selected.backend_id(), eligible_id);
        }
    }

    #[test]
    fn route_article_or_delay_returns_selected_below_hard_limit_and_delay_above() {
        let mut selector = BackendSelector::new();
        selector.add_backend(
            ServerName::try_new("backend-0".to_string()).unwrap(),
            crate::pool::DeadpoolConnectionProvider::new(
                "localhost".to_string(),
                119,
                "backend-0".to_string(),
                4,
                None,
                None,
            ),
            0,
        );
        let backend_id = BackendId::from_index(0);
        let availability = ArticleAvailability::new();
        let request = RouteRequest::new(ClientId::new()).with_availability(&availability);

        // Default hard limit is 50% of 4 = 2. At pending=0, should select without delay.
        let decision = selector.route_article_or_delay(&request).unwrap();
        assert!(
            matches!(decision, ArticleRouteDecision::Selected(b) if b.backend_id() == backend_id)
        );
        selector.complete_command(backend_id);

        // Exceed hard limit (3 > 2).
        for _ in 0..3 {
            selector.mark_backend_pending(backend_id);
        }
        let decision = selector.route_article_or_delay(&request).unwrap();
        assert_eq!(
            decision,
            ArticleRouteDecision::BackpressureDelay(Duration::from_millis(1))
        );
    }

    #[test]
    fn has_non_primary_tiers_tracks_whether_any_tier_exceeds_zero() {
        let mut selector = BackendSelector::new();
        assert!(!selector.has_non_primary_tiers());

        selector.add_backend(
            ServerName::try_new("primary".to_string()).unwrap(),
            crate::pool::DeadpoolConnectionProvider::new(
                "localhost".to_string(),
                119,
                "primary".to_string(),
                4,
                None,
                None,
            ),
            0,
        );
        assert!(!selector.has_non_primary_tiers());

        selector.add_backend(
            ServerName::try_new("backup".to_string()).unwrap(),
            crate::pool::DeadpoolConnectionProvider::new(
                "localhost".to_string(),
                119,
                "backup".to_string(),
                4,
                None,
                None,
            ),
            1,
        );
        assert!(selector.has_non_primary_tiers());
    }

    #[test]
    fn least_loaded_uses_service_time_ewma_to_fill_faster_backend_first_then_spills() {
        let mut selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded)
            .with_queue_backpressure(false, QueuePressureLimits::default(), 0);
        let fast_id = selector.add_backend(
            ServerName::try_new("fast".to_string()).unwrap(),
            crate::pool::DeadpoolConnectionProvider::new(
                "localhost".to_string(),
                119,
                "fast".to_string(),
                4,
                None,
                None,
            ),
            0,
        );
        let slow_id = selector.add_backend(
            ServerName::try_new("slow".to_string()).unwrap(),
            crate::pool::DeadpoolConnectionProvider::new(
                "localhost".to_string(),
                119,
                "slow".to_string(),
                4,
                None,
                None,
            ),
            0,
        );

        selector.record_backend_service_time(fast_id, Duration::from_millis(100));
        selector.record_backend_service_time(slow_id, Duration::from_millis(500));

        let availability = ArticleAvailability::new();
        let request = RouteRequest::new(ClientId::new()).with_availability(&availability);

        // First 4 dispatches fill the 5x faster backend to capacity before spilling to slow.
        for _ in 0..4 {
            let decision = selector.route_article_or_wait(&request).unwrap();
            assert!(matches!(
                decision,
                ArticleDispatchDecision::Selected(b) if b.backend_id() == fast_id
            ));
        }

        // Fast is now at 4/4 (saturated); next 4 dispatches take free slots on slow.
        for _ in 0..4 {
            let decision = selector.route_article_or_wait(&request).unwrap();
            assert!(matches!(
                decision,
                ArticleDispatchDecision::Selected(b) if b.backend_id() == slow_id
            ));
        }

        // Both tier-0 backends now have pending == max_size: late-binding wait engages.
        assert_eq!(
            selector.route_article_or_wait(&request).unwrap(),
            ArticleDispatchDecision::WaitForTierSlot
        );

        // Completing one request on fast immediately makes fast selectable again.
        selector.complete_command(fast_id);
        let decision = selector.route_article_or_wait(&request).unwrap();
        assert!(matches!(
            decision,
            ArticleDispatchDecision::Selected(b) if b.backend_id() == fast_id
        ));
    }

    #[test]
    fn route_article_or_wait_never_waits_for_single_eligible_backend_in_tier() {
        let mut selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded)
            .with_queue_backpressure(false, QueuePressureLimits::default(), 0);
        let only_id = selector.add_backend(
            ServerName::try_new("only".to_string()).unwrap(),
            crate::pool::DeadpoolConnectionProvider::new(
                "localhost".to_string(),
                119,
                "only".to_string(),
                2,
                None,
                None,
            ),
            0,
        );

        for _ in 0..2 {
            selector.mark_backend_pending(only_id);
        }

        let availability = ArticleAvailability::new();
        let request = RouteRequest::new(ClientId::new()).with_availability(&availability);
        let decision = selector.route_article_or_wait(&request).unwrap();
        assert!(matches!(
            decision,
            ArticleDispatchDecision::Selected(b) if b.backend_id() == only_id
        ));
    }

    mod prop_tests {
        use super::*;
        use crate::pool::provider::DeadpoolStatusCounts;
        use proptest::prelude::*;

        #[derive(Debug, Clone)]
        struct BackendSpec {
            max_connections: usize,
            pending: usize,
            checked_out: usize,
            waiting: usize,
            service_us: Option<u64>,
            missing: bool,
            suppressed: bool,
        }

        fn backend_spec_strategy() -> impl Strategy<Value = BackendSpec> {
            (1usize..=24)
                .prop_flat_map(|max_conn| {
                    (
                        Just(max_conn),
                        0usize..=(max_conn * 2),
                        0usize..=max_conn,
                        0usize..=max_conn,
                        prop_oneof![Just(None), (1_000u64..=60_000_000u64).prop_map(Some),],
                        any::<bool>(),
                        any::<bool>(),
                    )
                })
                .prop_map(
                    |(
                        max_connections,
                        pending,
                        checked_out,
                        waiting,
                        service_us,
                        missing,
                        suppressed,
                    )| BackendSpec {
                        max_connections,
                        pending,
                        checked_out,
                        waiting,
                        service_us,
                        missing,
                        suppressed,
                    },
                )
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            #[test]
            fn prop_within_tier_free_slots_beat_saturated_under_arbitrary_load_ewma_and_misses(
                specs in prop::collection::vec(backend_spec_strategy(), 2..=6),
                soft_pct in 1u8..=50u8,
                hard_pct in 50u8..=100u8,
            ) {
                let hard_pct = hard_pct.max(soft_pct);
                let limits = QueuePressureLimits::try_new(
                    u16::from(soft_pct),
                    u16::from(hard_pct),
                )
                .unwrap();

                // Part A: Full BackendSelector::route with queue backpressure disabled
                // (so all eligible backends in tier 0 compete purely on score).
                let mut selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded)
                    .with_queue_backpressure(false, limits, 0);
                let mut availability = ArticleAvailability::new();
                let mut suppressed = SuppressedBackends::empty();

                for (idx, spec) in specs.iter().enumerate() {
                    let id = selector.add_backend(
                        ServerName::try_new(format!("b-{idx}")).unwrap(),
                        DeadpoolConnectionProvider::new(
                            "localhost".to_string(),
                            119,
                            format!("b-{idx}"),
                            spec.max_connections,
                            None,
                            None,
                        ),
                        0,
                    );
                    for _ in 0..spec.pending {
                        selector.mark_backend_pending(id);
                    }
                    if let Some(us) = spec.service_us {
                        selector.record_backend_service_time(id, Duration::from_micros(us));
                    }
                    if spec.missing {
                        availability.record_missing_slot(AvailabilitySlot::new(idx).unwrap());
                    }
                    if spec.suppressed {
                        suppressed.suppress(id);
                    }
                }

                let any_eligible_has_free_slot = specs.iter().any(|spec| {
                    !spec.missing && !spec.suppressed && spec.pending < spec.max_connections
                });

                if let Ok(selected) = selector.route(
                    RouteRequest::new(ClientId::new())
                        .with_availability(&availability)
                        .suppressing_backends(suppressed),
                ) {
                    let chosen = &specs[selected.as_index()];
                    prop_assert!(!chosen.missing && !chosen.suppressed);
                    if any_eligible_has_free_slot {
                        prop_assert!(
                            chosen.pending < chosen.max_connections,
                            "selected saturated backend {:?} despite eligible backend with free slot",
                            selected
                        );
                    }
                }

                // Part B: Direct snapshot scoring with arbitrary checked_out/waiting and soft queue penalty.
                let mut snap_selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded)
                    .with_queue_backpressure(true, limits, 1);
                for (idx, spec) in specs.iter().enumerate() {
                    let id = snap_selector.add_backend(
                        ServerName::try_new(format!("s-{idx}")).unwrap(),
                        DeadpoolConnectionProvider::new(
                            "localhost".to_string(),
                            119,
                            format!("s-{idx}"),
                            spec.max_connections,
                            None,
                            None,
                        ),
                        0,
                    );
                    if let Some(us) = spec.service_us {
                        snap_selector.record_backend_service_time(id, Duration::from_micros(us));
                    }
                }

                let mut eligible_mask = 0usize;
                let mut snapshots = Vec::new();
                for (idx, spec) in specs.iter().enumerate() {
                    let backend = &snap_selector.backends[idx];
                    if !spec.missing && !spec.suppressed {
                        eligible_mask |= backend.id.availability_bit();
                    }
                    snapshots.push(TierCandidateSnapshot {
                        backend,
                        pending: spec.pending,
                        status: Some(DeadpoolStatusCounts {
                            available: spec.max_connections.saturating_sub(spec.checked_out),
                            size: spec.max_connections,
                            max_size: spec.max_connections,
                            waiting: spec.waiting,
                        }),
                    });
                }

                if eligible_mask != 0 {
                    let any_snap_has_free_slot = specs.iter().any(|spec| {
                        !spec.missing
                            && !spec.suppressed
                            && BackendSelector::active_for_score(
                                spec.pending,
                                spec.checked_out,
                                spec.waiting,
                            ) < spec.max_connections
                    });

                    let chosen = snap_selector
                        .select_least_loaded_from_snapshots(&snapshots, eligible_mask)
                        .expect("non-empty eligible mask must select a backend");
                    let chosen_spec = &specs[chosen.backend.id.as_index()];
                    let chosen_raw_active = BackendSelector::active_for_score(
                        chosen_spec.pending,
                        chosen_spec.checked_out,
                        chosen_spec.waiting,
                    );
                    if any_snap_has_free_slot {
                        prop_assert!(
                            chosen_raw_active < chosen_spec.max_connections,
                            "snapshot scoring picked saturated backend {} (raw_active={}, cap={}) over peer with free slot",
                            chosen.backend.id.as_index(),
                            chosen_raw_active,
                            chosen_spec.max_connections,
                        );
                    }
                }
            }

            #[test]
            fn prop_single_backend_and_unmeasured_tiers_deterministic_without_starvation(
                max_conn in 1usize..=16,
                pending in 0usize..=32,
                service_us in prop_oneof![Just(None), (1_000u64..=60_000_000u64).prop_map(Some)],
                use_wrr in any::<bool>(),
                peer_caps in prop::collection::vec(1usize..=16, 2..=5),
                peer_service_us in prop::collection::vec(1_000u64..=60_000_000u64, 2..=5),
            ) {
                // Single-backend tier is always deterministic across strategies and load.
                let strategy = if use_wrr {
                    BackendSelectionStrategy::WeightedRoundRobin
                } else {
                    BackendSelectionStrategy::LeastLoaded
                };
                let mut single = BackendSelector::with_strategy(strategy)
                    .with_queue_backpressure(false, QueuePressureLimits::default(), 0);
                let only_id = single.add_backend(
                    ServerName::try_new("only".to_string()).unwrap(),
                    DeadpoolConnectionProvider::new(
                        "localhost".to_string(),
                        119,
                        "only".to_string(),
                        max_conn,
                        None,
                        None,
                    ),
                    0,
                );
                for _ in 0..pending {
                    single.mark_backend_pending(only_id);
                }
                if let Some(us) = service_us {
                    single.record_backend_service_time(only_id, Duration::from_micros(us));
                }

                let availability = ArticleAvailability::new();
                for _ in 0..4 {
                    let decision = single
                        .route_article_or_wait(
                            &RouteRequest::new(ClientId::new()).with_availability(&availability),
                        )
                        .unwrap();
                    prop_assert!(matches!(
                        decision,
                        ArticleDispatchDecision::Selected(b) if b.backend_id() == only_id
                    ));
                    single.complete_command(only_id);
                }

                // Unmeasured tier: leaving backend 0 unmeasured forces unweighted ExactLoadRatio
                // so an unmeasured backend with lower load wins regardless of measured peers' EWMA,
                // and tied unmeasured/measured peers all receive selections without starvation.
                let mut tier = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded)
                    .with_queue_backpressure(false, QueuePressureLimits::default(), 0);
                let count = peer_caps.len().min(peer_service_us.len());
                for idx in 0..count {
                    let id = tier.add_backend(
                        ServerName::try_new(format!("peer-{idx}")).unwrap(),
                        DeadpoolConnectionProvider::new(
                            "localhost".to_string(),
                            119,
                            format!("peer-{idx}"),
                            peer_caps[idx],
                            None,
                            None,
                        ),
                        0,
                    );
                    if idx > 0 {
                        tier.record_backend_service_time(
                            id,
                            Duration::from_micros(peer_service_us[idx]),
                        );
                    }
                }

                // Equal zero load: repeated selections must visit every backend without starvation.
                let mut seen = vec![false; count];
                let mut avail = ArticleAvailability::new();
                for _ in 0..(count * 16) {
                    let selected = tier
                        .route(RouteRequest::new(ClientId::new()).with_availability(&avail))
                        .unwrap();
                    seen[selected.as_index()] = true;
                    tier.complete_command(selected.backend_id());
                }
                prop_assert!(
                    seen.iter().all(|&visited| visited),
                    "equal-load unmeasured tier starved at least one backend: {seen:?}"
                );

                // If measured peers have 1 active command and unmeasured backend 0 has 0,
                // backend 0 must always be selected next.
                for idx in 1..count {
                    tier.mark_backend_pending(BackendId::from_index(idx));
                }
                let picked = tier
                    .route(RouteRequest::new(ClientId::new()).with_availability(&avail))
                    .unwrap();
                prop_assert_eq!(picked.backend_id(), BackendId::from_index(0));
                tier.complete_command(picked.backend_id());

                // Mark backend 0 missing; remaining backends must still be selectable.
                avail.record_missing_slot(AvailabilitySlot::new(0).unwrap());
                let next_picked = tier
                    .route(RouteRequest::new(ClientId::new()).with_availability(&avail))
                    .unwrap();
                prop_assert_ne!(next_picked.backend_id(), BackendId::from_index(0));
            }

            #[test]
            fn prop_tier_escalation_respects_430_masks_suppressions_and_shared_slots(
                tier_specs in prop::collection::vec(
                    prop::collection::vec((1usize..=8, any::<bool>()), 1..=3),
                    1..=4,
                ),
                cached_430_mask in any::<u16>(),
                precheck_430_mask in any::<u16>(),
                suppressed_mask in any::<u16>(),
                stateful_hold_mask in any::<u16>(),
                use_least_loaded in any::<bool>(),
            ) {
                let strategy = if use_least_loaded {
                    BackendSelectionStrategy::LeastLoaded
                } else {
                    BackendSelectionStrategy::WeightedRoundRobin
                };
                let mut selector = BackendSelector::with_strategy(strategy)
                    .with_queue_backpressure(false, QueuePressureLimits::default(), 0);

                // Assign tiers in strictly increasing order (e.g. 0, 1, 2, ...), allowing
                // optional shared availability slots within the same tier.
                let mut slot_counter = 0usize;
                let mut backend_slots = Vec::new();
                let mut backend_tiers = Vec::new();
                let mut backend_caps = Vec::new();

                for (tier_idx, backends_in_tier) in tier_specs.iter().enumerate() {
                    let tier = u8::try_from(tier_idx).unwrap();
                    let mut tier_first_slot = None;
                    for &(max_conn, share_tier_slot) in backends_in_tier {
                        if backend_slots.len() >= BackendId::MAX_COUNT {
                            break;
                        }
                        let slot = if share_tier_slot {
                            if let Some(existing) = tier_first_slot {
                                existing
                            } else {
                                let s = AvailabilitySlot::new(slot_counter).unwrap();
                                slot_counter += 1;
                                tier_first_slot = Some(s);
                                s
                            }
                        } else {
                            let s = AvailabilitySlot::new(slot_counter).unwrap();
                            slot_counter += 1;
                            if tier_first_slot.is_none() {
                                tier_first_slot = Some(s);
                            }
                            s
                        };
                        let idx = backend_slots.len();
                        selector.add_backend_with_slot(
                            ServerName::try_new(format!("t{tier}-b{idx}")).unwrap(),
                            DeadpoolConnectionProvider::new(
                                "localhost".to_string(),
                                119,
                                format!("t{tier}-b{idx}"),
                                max_conn,
                                None,
                                None,
                            ),
                            tier,
                            slot,
                        );
                        backend_slots.push(slot);
                        backend_tiers.push(tier);
                        backend_caps.push(max_conn);
                    }
                }

                // Exercise stateful slot reservation invariant: max_connections - 1 max stateful.
                for (idx, &max_conn) in backend_caps.iter().enumerate() {
                    let id = BackendId::from_index(idx);
                    if (stateful_hold_mask & (1u16 << (idx % 16))) != 0 {
                        let mut acquired = 0usize;
                        while selector.try_acquire_stateful(id) {
                            acquired += 1;
                            prop_assert!(acquired <= max_conn.saturating_sub(1));
                        }
                        prop_assert_eq!(acquired, max_conn.saturating_sub(1));
                    }
                }

                // Build combined cached + precheck 430 availability mask and transient suppressions.
                let mut availability = ArticleAvailability::new();
                let mut suppressed = SuppressedBackends::empty();
                for (idx, &slot) in backend_slots.iter().enumerate() {
                    let bit = 1u16 << (idx % 16);
                    if (cached_430_mask & bit) != 0 || (precheck_430_mask & bit) != 0 {
                        availability.record_missing_slot(slot);
                    }
                    if (suppressed_mask & bit) != 0 {
                        suppressed.suppress(BackendId::from_index(idx));
                    }
                }

                // Highest-priority (lowest tier number) tier with any backend lacking a 430.
                let active_tier = backend_tiers
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| availability.should_try_slot(backend_slots[*idx]))
                    .map(|(_, &tier)| tier)
                    .min();

                let decision = selector.route(
                    RouteRequest::new(ClientId::new())
                        .with_availability(&availability)
                        .suppressing_backends(suppressed),
                );

                match active_tier {
                    None => {
                        prop_assert!(availability.all_exhausted(selector.availability_mask()));
                        prop_assert!(decision.is_err());
                    }
                    Some(expected_tier) => {
                        prop_assert!(!availability.all_exhausted(selector.availability_mask()));
                        let any_selectable_in_tier = backend_tiers.iter().enumerate().any(|(idx, &t)| {
                            t == expected_tier
                                && availability.should_try_slot(backend_slots[idx])
                                && !suppressed.contains(BackendId::from_index(idx))
                        });
                        if any_selectable_in_tier {
                            let selected = decision.expect("selectable backend in active tier must route");
                            prop_assert_eq!(
                                selector.get_tier(selected.backend_id()),
                                Some(expected_tier),
                                "must never escalate past tier {} with unconfirmed backends",
                                expected_tier
                            );
                            prop_assert!(!availability.is_missing_slot(selected.availability_slot()));
                            prop_assert!(!suppressed.contains(selected.backend_id()));
                        } else {
                            prop_assert!(
                                decision.is_err(),
                                "tier {} blocked by suppression must not escalate to lower tier",
                                expected_tier
                            );
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn complete_command_notifies_only_matching_tier() {
        let mut selector = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
        let tier0 = selector.add_backend(
            ServerName::try_new("tier0".to_string()).unwrap(),
            DeadpoolConnectionProvider::new(
                "127.0.0.1".to_string(),
                119,
                "tier0".to_string(),
                1,
                None,
                None,
            ),
            0,
        );
        let tier1 = selector.add_backend(
            ServerName::try_new("tier1".to_string()).unwrap(),
            DeadpoolConnectionProvider::new(
                "127.0.0.1".to_string(),
                119,
                "tier1".to_string(),
                1,
                None,
                None,
            ),
            1,
        );

        selector.mark_backend_pending(tier0);
        selector.mark_backend_pending(tier1);

        let tier0_wait = selector.slot_available_notified_for_tier(0).unwrap();
        let tier1_wait = selector.slot_available_notified_for_tier(1).unwrap();
        tokio::pin!(tier0_wait);
        tokio::pin!(tier1_wait);
        tier0_wait.as_mut().enable();
        tier1_wait.as_mut().enable();

        selector.complete_command(tier1);

        assert!(
            tokio::time::timeout(Duration::from_millis(100), tier1_wait)
                .await
                .is_ok(),
            "matching tier waiter must wake on completion"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), tier0_wait)
                .await
                .is_err(),
            "unrelated tier completion must not steal another tier's wakeup"
        );
    }
}
