//! Tokio runtime configuration and common utilities for binary targets
//!
//! This module provides:
//! - Testable runtime configuration and builder logic
//! - Shared utilities used across multiple binary targets to reduce duplication
//! - Shutdown signal handling

mod sharded;

pub use sharded::{
    MIN_CONNECTIONS_PER_SHARDED_WORKER, MIN_WORKER_BUFFER_POOL_COUNT,
    MIN_WORKER_CAPTURE_POOL_COUNT, ShardedAcceptConfig, ShardedDispatcher, ShardedWorkerSet,
    ShardedWorkersConfig, WorkerHandles, WorkerThreadGroup, build_sharded_control_runtime,
    is_sharded_worker_eligible, partition_budget, partition_budget_for_worker,
    partition_config_for_worker, run_sharded_accept_loop, sharded_worker_ineligibility_reason,
    spawn_sharded_workers,
};

use crate::types::ThreadCount;
use anyhow::{Context, Result};
use std::time::Duration;

pub(super) const TOKIO_WORKER_THREAD_STACK_SIZE: usize = 8 * 1024 * 1024;

#[cfg(feature = "hotlap-tokio")]
const HOTLAP_RUNTIME_METRICS_INTERVAL: Duration = Duration::from_millis(250);

#[cfg(all(feature = "hotlap-tokio", tokio_unstable))]
static HOTLAP_TOKIO_RECORDER: std::sync::OnceLock<Option<hotlap_tokio::TaskStitchRecorder>> =
    std::sync::OnceLock::new();

#[cfg(feature = "hotlap-tokio")]
static HOTLAP_RUNTIME_METRICS_STARTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "hotlap-tokio")]
static HOTLAP_RUNTIME_METRICS: std::sync::Mutex<Option<hotlap_tokio::RuntimeMetricsGuard>> =
    std::sync::Mutex::new(None);

#[cfg(all(feature = "hotlap-tokio", tokio_unstable))]
pub(crate) fn install_hotlap_tokio(builder: &mut tokio::runtime::Builder) {
    if let Some(recorder) =
        HOTLAP_TOKIO_RECORDER.get_or_init(|| match hotlap_tokio::TaskStitchRecorder::from_env() {
            Ok(recorder) => recorder,
            Err(error) => {
                tracing::warn!(error = %error, "Failed to initialize hotlap-tokio recorder");
                None
            }
        })
    {
        recorder.install(builder);
    }
}

#[cfg(feature = "hotlap-tokio")]
pub(crate) fn start_hotlap_runtime_metrics(handle: tokio::runtime::Handle) {
    if HOTLAP_RUNTIME_METRICS_STARTED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let recorder = match hotlap_tokio::RuntimeMetricsRecorder::from_env() {
        Ok(Some(recorder)) => recorder,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!(
                error = %error,
                "Failed to initialize hotlap-tokio runtime metrics recorder"
            );
            return;
        }
    };
    let guard = recorder.spawn_sampler(handle, HOTLAP_RUNTIME_METRICS_INTERVAL);
    if let Ok(mut slot) = HOTLAP_RUNTIME_METRICS.lock() {
        *slot = Some(guard);
    }
}

/// Flush any buffered `hotlap-tokio` runtime metrics and stitch log entries before process exit.
pub fn flush_hotlap_tokio() {
    #[cfg(feature = "hotlap-tokio")]
    if let Ok(mut slot) = HOTLAP_RUNTIME_METRICS.lock()
        && let Some(guard) = slot.take()
        && let Err(error) = guard.finish()
    {
        tracing::warn!(
            error = %error,
            "Failed to flush hotlap-tokio runtime metrics log"
        );
    }
    #[cfg(all(feature = "hotlap-tokio", tokio_unstable))]
    if let Some(Some(recorder)) = HOTLAP_TOKIO_RECORDER.get()
        && let Err(error) = recorder.flush()
    {
        tracing::warn!(error = %error, "Failed to flush hotlap-tokio stitch log");
    }
}

/// Runtime configuration
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    /// Number of worker threads
    worker_threads: usize,
    /// CPU pinning behavior
    cpu_pinning: CpuPinning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CpuPinning {
    Enabled,
    Disabled,
}

impl CpuPinning {
    const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

impl RuntimeConfig {
    /// Create runtime config from optional thread count
    ///
    /// If `threads` is None, defaults to 1 thread.
    /// If `threads` is Some(ThreadCount(0)), uses number of CPU cores.
    /// Single-threaded runtime is used if threads == 1.
    #[must_use]
    pub fn from_args(threads: Option<ThreadCount>) -> Self {
        let worker_threads = threads.map_or(1, |t| t.get());

        Self {
            worker_threads,
            cpu_pinning: CpuPinning::Enabled,
        }
    }

    /// Disable CPU pinning
    #[must_use]
    pub const fn without_cpu_pinning(mut self) -> Self {
        self.cpu_pinning = CpuPinning::Disabled;
        self
    }

    /// Check if CPU pinning is enabled.
    #[must_use]
    pub const fn cpu_pinning_enabled(&self) -> bool {
        self.cpu_pinning.is_enabled()
    }

    /// Get number of worker threads
    #[must_use]
    pub const fn worker_threads(&self) -> usize {
        self.worker_threads
    }

    /// Check if single-threaded
    #[must_use]
    pub const fn is_single_threaded(&self) -> bool {
        self.worker_threads == 1
    }

    /// Build the tokio runtime
    ///
    /// Creates either a current-thread or multi-threaded runtime based on
    /// the configured worker thread count. For single-threaded runtimes, CPU
    /// pinning is scoped to [`Self::block_on`] rather than mutating the caller
    /// thread during construction. Multi-threaded worker pinning uses `on_thread_park`.
    ///
    /// # Errors
    /// Returns error if runtime creation fails.
    pub fn build_runtime(self) -> Result<tokio::runtime::Runtime> {
        #[cfg(target_os = "linux")]
        {
            self.build_runtime_with_single_thread_blocking_affinity(None)
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.build_runtime_inner()
        }
    }

    #[cfg(target_os = "linux")]
    fn build_runtime_with_single_thread_blocking_affinity(
        self,
        single_thread_blocking_affinity: Option<rustix::thread::CpuSet>,
    ) -> Result<tokio::runtime::Runtime> {
        let rt = if self.is_single_threaded() {
            tracing::info!("Starting NNTP proxy with single-threaded runtime");
            let mut builder = tokio::runtime::Builder::new_current_thread();
            builder.enable_all();
            #[cfg(all(feature = "hotlap-tokio", tokio_unstable))]
            install_hotlap_tokio(&mut builder);
            if let Some(blocking_affinity) = single_thread_blocking_affinity {
                // Blocking-pool threads spawned after pinning in `block_on` inherit the
                // single-CPU mask on Linux clone(); restore a mask that excludes the
                // pinned event-loop core whenever spare CPUs exist.
                builder.on_thread_start(move || {
                    restore_current_thread_affinity(&blocking_affinity);
                });
            }
            builder.build()?
        } else {
            let num_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
            tracing::info!(
                "Starting NNTP proxy with {} worker threads (detected {} CPUs)",
                self.worker_threads,
                num_cpus
            );

            let mut builder = tokio::runtime::Builder::new_multi_thread();
            builder
                .worker_threads(self.worker_threads)
                .thread_stack_size(TOKIO_WORKER_THREAD_STACK_SIZE)
                .enable_all();
            #[cfg(all(feature = "hotlap-tokio", tokio_unstable))]
            install_hotlap_tokio(&mut builder);

            if self.cpu_pinning.is_enabled() {
                configure_worker_cpu_pinning(&mut builder, self.worker_threads);
            }

            builder.build()?
        };

        #[cfg(feature = "hotlap-tokio")]
        start_hotlap_runtime_metrics(rt.handle().clone());

        Ok(rt)
    }

    #[cfg(not(target_os = "linux"))]
    fn build_runtime_inner(self) -> Result<tokio::runtime::Runtime> {
        let rt = if self.is_single_threaded() {
            tracing::info!("Starting NNTP proxy with single-threaded runtime");
            if self.cpu_pinning.is_enabled() {
                tracing::info!("CPU pinning not available on this platform");
            }
            let mut builder = tokio::runtime::Builder::new_current_thread();
            builder.enable_all();
            #[cfg(all(feature = "hotlap-tokio", tokio_unstable))]
            install_hotlap_tokio(&mut builder);
            builder.build()?
        } else {
            let num_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
            tracing::info!(
                "Starting NNTP proxy with {} worker threads (detected {} CPUs)",
                self.worker_threads,
                num_cpus
            );

            let mut builder = tokio::runtime::Builder::new_multi_thread();
            builder
                .worker_threads(self.worker_threads)
                .thread_stack_size(TOKIO_WORKER_THREAD_STACK_SIZE)
                .enable_all();
            #[cfg(all(feature = "hotlap-tokio", tokio_unstable))]
            install_hotlap_tokio(&mut builder);

            if self.cpu_pinning.is_enabled() {
                configure_worker_cpu_pinning(&mut builder, self.worker_threads);
            }

            builder.build()?
        };

        #[cfg(feature = "hotlap-tokio")]
        start_hotlap_runtime_metrics(rt.handle().clone());

        Ok(rt)
    }

    /// Build the runtime and run `future` to completion.
    ///
    /// For single-threaded runtimes with CPU pinning enabled on Linux, captures
    /// the driving thread's affinity once, applies a blocking-pool exclusion mask
    /// from that snapshot, pins the driving thread for `block_on`, and restores
    /// its original affinity mask before returning.
    ///
    /// # Errors
    /// Returns error if runtime creation fails.
    pub fn block_on<F: std::future::Future>(self, future: F) -> Result<F::Output> {
        #[cfg(target_os = "linux")]
        let pin_plan = if self.is_single_threaded() && self.cpu_pinning.is_enabled() {
            SingleThreadPinPlan::capture()
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        let rt = self.build_runtime_with_single_thread_blocking_affinity(
            pin_plan.as_ref().map(|plan| plan.blocking_affinity),
        )?;
        #[cfg(not(target_os = "linux"))]
        let rt = self.build_runtime()?;
        #[cfg(target_os = "linux")]
        let _pin_guard = pin_plan.map(SingleThreadPinPlan::pin);
        Ok(rt.block_on(future))
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self::from_args(None)
    }
}

#[cfg(target_os = "linux")]
fn log_pin_result(
    core: usize,
    result: Result<(), rustix::io::Errno>,
    failure_reported: &std::sync::atomic::AtomicBool,
) {
    use std::sync::atomic::Ordering;

    match result {
        Ok(()) => {
            tracing::debug!(core, "Pinned thread to CPU core");
        }
        Err(e) => {
            if !failure_reported.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    core,
                    error = %e,
                    "Failed to pin thread to CPU core, continuing without pinning (suppressing further pinning warnings)"
                );
            } else {
                tracing::debug!(
                    core,
                    error = %e,
                    "Failed to pin thread to CPU core, continuing without pinning"
                );
            }
        }
    }
}

/// Pin the current thread to one CPU core for more stable scheduler locality.
///
/// This is a best-effort operation - the first failure warns once and later
/// per-thread details are emitted at debug level.
///
/// # Arguments
/// * `core` - CPU core ID to pin the current thread to
#[cfg(target_os = "linux")]
pub(super) fn pin_current_thread_to_cpu(core: usize) {
    use rustix::thread::{gettid, sched_setaffinity};
    use std::sync::atomic::AtomicBool;

    static PIN_FAILURE_REPORTED: AtomicBool = AtomicBool::new(false);

    let cpu_set = build_single_cpu_affinity_set(core);
    log_pin_result(
        core,
        sched_setaffinity(Some(gettid()), &cpu_set),
        &PIN_FAILURE_REPORTED,
    );
}

#[cfg(target_os = "linux")]
fn build_single_cpu_affinity_set(core: usize) -> rustix::thread::CpuSet {
    let mut cpu_set = rustix::thread::CpuSet::new();
    cpu_set.set(core);
    cpu_set
}

#[cfg(target_os = "linux")]
struct SingleThreadPinPlan {
    tid: rustix::thread::Pid,
    initial_affinity: rustix::thread::CpuSet,
    core: usize,
    blocking_affinity: rustix::thread::CpuSet,
}

#[cfg(target_os = "linux")]
impl SingleThreadPinPlan {
    fn capture() -> Option<Self> {
        use rustix::thread::{gettid, sched_getaffinity};

        let tid = gettid();
        let initial_affinity = match sched_getaffinity(Some(tid)) {
            Ok(affinity) => affinity,
            Err(error) => {
                tracing::warn!(
                    "Failed to read CPU affinity mask before single-thread pinning: {error}, continuing without pinning"
                );
                return None;
            }
        };
        let core = cpu_cores_from_affinity(&initial_affinity, 1)[0];
        let blocking_affinity = blocking_thread_affinity(&initial_affinity, &[core]);
        Some(Self {
            tid,
            initial_affinity,
            core,
            blocking_affinity,
        })
    }

    fn pin(self) -> SingleThreadPinGuard {
        pin_current_thread_to_cpu(self.core);
        SingleThreadPinGuard {
            tid: self.tid,
            initial_affinity: self.initial_affinity,
        }
    }
}

#[cfg(target_os = "linux")]
struct SingleThreadPinGuard {
    tid: rustix::thread::Pid,
    initial_affinity: rustix::thread::CpuSet,
}

#[cfg(target_os = "linux")]
impl Drop for SingleThreadPinGuard {
    fn drop(&mut self) {
        if let Err(error) =
            rustix::thread::sched_setaffinity(Some(self.tid), &self.initial_affinity)
        {
            tracing::warn!("Failed to restore caller CPU affinity mask: {error}");
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn restore_current_thread_affinity(affinity: &rustix::thread::CpuSet) {
    use rustix::thread::{gettid, sched_setaffinity};

    if let Err(error) = sched_setaffinity(Some(gettid()), affinity) {
        tracing::warn!("Failed to restore inherited CPU affinity mask: {error}");
    }
}

/// Build the affinity mask for Tokio blocking-pool threads by excluding pinned
/// worker cores when at least one spare CPU remains in `inherited`.
#[cfg(target_os = "linux")]
pub(super) fn blocking_thread_affinity(
    inherited: &rustix::thread::CpuSet,
    pinned_worker_cores: &[usize],
) -> rustix::thread::CpuSet {
    let mut reduced = rustix::thread::CpuSet::new();
    let mut has_remaining = false;

    for core in 0..rustix::thread::CpuSet::MAX_CPU {
        if inherited.is_set(core) && !pinned_worker_cores.contains(&core) {
            reduced.set(core);
            has_remaining = true;
        }
    }

    if has_remaining { reduced } else { *inherited }
}

/// Select the pinned core only for async worker slots (`0..worker_threads`).
#[cfg(target_os = "linux")]
fn worker_cpu_core_for_index(
    cores: &[usize],
    worker_threads: usize,
    thread_index: usize,
) -> Option<usize> {
    if thread_index >= worker_threads || cores.is_empty() {
        return None;
    }

    Some(cores[thread_index % cores.len()])
}

#[cfg(target_os = "linux")]
fn configure_worker_cpu_pinning(builder: &mut tokio::runtime::Builder, worker_threads: usize) {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let cores = Arc::new(available_cpu_cores(worker_threads));
    let inherited_affinity = rustix::thread::sched_getaffinity(None).ok();
    let next_worker = Arc::new(AtomicUsize::new(0));

    // Blocking-pool threads spawned by a pinned worker inherit that worker's
    // single-CPU mask on Linux clone(); restore a mask that excludes pinned
    // worker cores whenever spare CPUs exist in the inherited mask.
    if let Some(inherited) = inherited_affinity {
        let blocking_affinity = blocking_thread_affinity(&inherited, &cores);
        builder.on_thread_start(move || {
            restore_current_thread_affinity(&blocking_affinity);
        });
    }

    // Tokio's `on_thread_start` runs for both async workers and blocking-pool threads,
    // whereas `on_thread_park` is invoked only by async scheduler workers.
    builder.on_thread_park({
        let cores = Arc::clone(&cores);
        move || {
            thread_local! {
                static WORKER_PINNED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
            }

            if WORKER_PINNED.replace(true) {
                return;
            }

            let worker_index = next_worker.fetch_add(1, Ordering::Relaxed);
            if let Some(core) = worker_cpu_core_for_index(&cores, worker_threads, worker_index) {
                pin_current_thread_to_cpu(core);
            }
        }
    });
}

#[cfg(target_os = "linux")]
pub(super) fn available_cpu_cores(requested_cores: usize) -> Vec<usize> {
    use rustix::thread::{CpuSet, sched_getaffinity};

    let requested_cores = requested_cores.max(1);

    match sched_getaffinity(None) {
        Ok(affinity) => cpu_cores_from_affinity(&affinity, requested_cores),
        Err(error) => {
            tracing::warn!(
                "Failed to read CPU affinity mask: {error}, falling back to CPU IDs from zero"
            );
            (0..requested_cores.min(CpuSet::MAX_CPU)).collect()
        }
    }
}

#[cfg(target_os = "linux")]
fn cpu_cores_from_affinity(
    affinity: &rustix::thread::CpuSet,
    requested_cores: usize,
) -> Vec<usize> {
    let mut cores = Vec::with_capacity(requested_cores);

    for core in 0..rustix::thread::CpuSet::MAX_CPU {
        if affinity.is_set(core) {
            cores.push(core);
            if cores.len() == requested_cores {
                break;
            }
        }
    }

    if cores.is_empty() {
        cores.push(0);
    }

    cores
}

#[cfg(not(target_os = "linux"))]
fn configure_worker_cpu_pinning(_builder: &mut tokio::runtime::Builder, _worker_threads: usize) {
    tracing::info!("CPU pinning not available on this platform");
}

/// Wait for shutdown signal (Ctrl+C or SIGTERM on Unix)
///
/// This is a common utility for all binary targets. Handler installation
/// failures are logged and treated as an immediate shutdown signal.
pub async fn shutdown_signal() {
    use tracing::warn;

    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            warn!("Failed to install Ctrl+C handler: {error}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => warn!("Failed to install SIGTERM handler: {error}"),
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

// ============================================================================
// Binary Utilities - Shared code for the unified nntp-proxy entrypoint.
// ============================================================================

/// Load configuration and log server information
///
/// Common pattern across all binary targets - load config and display backends.
///
/// # Errors
/// Returns error if configuration loading fails
pub fn load_and_log_config(
    config_path: &str,
) -> Result<(crate::config::Config, crate::config::ConfigSource)> {
    use crate::load_config_with_fallback;
    use tracing::info;

    let (config, source) = load_config_with_fallback(config_path)?;

    info!("Loaded configuration from {}", source.description());
    info!("Loaded {} backend servers:", config.servers.len());
    for server in &config.servers {
        info!("  - {} ({}:{})", server.name, server.host, server.port);
    }

    Ok((config, source))
}

/// Extract listen address from CLI args or config
///
/// Prefers CLI args over config values.
#[must_use]
pub fn resolve_listen_address(
    host_arg: Option<&str>,
    port_arg: Option<crate::types::Port>,
    config: &crate::config::Config,
) -> (String, crate::types::Port) {
    let host = host_arg.map_or_else(|| config.proxy.host.clone(), String::from);
    let port = port_arg.unwrap_or(config.proxy.port);
    (host, port)
}

/// Bind TCP listener and log startup information
///
/// # Errors
/// Returns error if binding fails
pub async fn bind_listener(
    host: &str,
    port: crate::types::Port,
    routing_mode: crate::RoutingMode,
) -> Result<tokio::net::TcpListener> {
    use tracing::info;

    let listen_addr = format!("{}:{}", host, port.get());
    let listener = tokio::net::TcpListener::bind(&listen_addr)
        .await
        .with_context(|| format!("Failed to bind NNTP proxy listener at {listen_addr}"))?;

    info!("NNTP proxy listening on {} ({})", listen_addr, routing_mode);

    Ok(listener)
}

/// Spawn background task to prewarm connection pools
///
/// Returns immediately without blocking. Logs errors but doesn't fail.
pub fn spawn_connection_prewarming(proxy: &std::sync::Arc<crate::NntpProxy>) {
    use std::sync::Arc;
    use tracing::{info, warn};

    let proxy = Arc::clone(proxy);
    tokio::spawn(async move {
        info!("Prewarming connection pools...");
        if let Err(e) = proxy.prewarm_connections().await {
            warn!("Failed to prewarm connection pools: {}", e);
            return;
        }
        info!("Connection pools ready");
    });
}

/// Spawn background task to periodically flush connection stats
///
/// Flushes every 30 seconds to ensure metrics are up-to-date.
pub fn spawn_stats_flusher(stats: &crate::metrics::ConnectionStatsAggregator) {
    let stats = stats.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            stats.flush();
        }
    });
}

/// Spawn background task to periodically log cache statistics
///
/// Only spawns if cache is enabled AND debug logging is enabled.
/// Logs every 60 seconds.
pub fn spawn_cache_stats_logger(proxy: &std::sync::Arc<crate::NntpProxy>) {
    spawn_cache_stats_logger_for_cache(proxy.cache());
}

/// Spawn background task to periodically log statistics for a shared cache.
pub fn spawn_cache_stats_logger_for_cache(cache: &std::sync::Arc<crate::cache::UnifiedCache>) {
    use std::sync::Arc;
    use tracing::debug;

    // Only spawn if debug logging is enabled
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }

    // Cache is always present now
    let cache = Arc::clone(cache);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            let entries = cache.entry_count();
            let size_bytes = cache.weighted_size();
            let hit_rate = cache.hit_rate();
            debug!(
                "Cache stats: entries={}, size={} ({:.1}% hit rate)",
                entries,
                crate::formatting::format_bytes(size_bytes),
                hit_rate
            );
        }
    });
}

/// Spawn background task to periodically log `ChunkedResponse::write_all_to` activity.
///
/// Enable this via `proxy.response_write_metrics_secs` in config.
pub fn spawn_response_write_metrics_logger(period: Option<std::time::Duration>) {
    use tracing::debug;

    let Some(period) = period else {
        return;
    };

    let mut previous = crate::pool::buffer::response_write_metrics_snapshot();
    let mut previous_alloc = crate::pool::buffer::hot_path_allocation_metrics_snapshot();

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            let current = crate::pool::buffer::response_write_metrics_snapshot();
            let responses_delta = current.responses.saturating_sub(previous.responses);
            let chunks_delta = current
                .chunks_written
                .saturating_sub(previous.chunks_written);
            let bytes_delta = current.bytes_written.saturating_sub(previous.bytes_written);
            let tiny_chunks_delta = current.tiny_chunks.saturating_sub(previous.tiny_chunks);
            let tiny_chunk_bytes_delta = current
                .tiny_chunk_bytes
                .saturating_sub(previous.tiny_chunk_bytes);
            let small_chunks_delta = current.small_chunks.saturating_sub(previous.small_chunks);
            let small_chunk_bytes_delta = current
                .small_chunk_bytes
                .saturating_sub(previous.small_chunk_bytes);
            let avg_chunks_milli = chunks_delta
                .saturating_mul(1000)
                .checked_div(responses_delta)
                .unwrap_or(0);

            debug!(
                responses_delta = responses_delta,
                single_chunk_delta = current
                    .single_chunk_responses
                    .saturating_sub(previous.single_chunk_responses),
                multi_chunk_delta = current
                    .multi_chunk_responses
                    .saturating_sub(previous.multi_chunk_responses),
                chunks_delta = chunks_delta,
                bytes_delta = bytes_delta,
                tiny_chunks_delta = tiny_chunks_delta,
                tiny_chunk_bytes_delta = tiny_chunk_bytes_delta,
                small_chunks_delta = small_chunks_delta,
                small_chunk_bytes_delta = small_chunk_bytes_delta,
                avg_chunks_milli = avg_chunks_milli,
                max_chunks_seen = current.max_chunks_per_response,
                "Response write metrics"
            );

            let current_alloc = crate::pool::buffer::hot_path_allocation_metrics_snapshot();
            debug!(
                regular_pool_fallback_allocations_delta = current_alloc
                    .regular_pool_fallback_allocations
                    .saturating_sub(previous_alloc.regular_pool_fallback_allocations),
                regular_pool_exhaustions_delta = current_alloc
                    .regular_pool_exhaustions
                    .saturating_sub(previous_alloc.regular_pool_exhaustions),
                capture_pool_fallback_allocations_delta = current_alloc
                    .capture_pool_fallback_allocations
                    .saturating_sub(previous_alloc.capture_pool_fallback_allocations),
                chunked_response_metadata_spills_delta = current_alloc
                    .chunked_response_metadata_spills
                    .saturating_sub(previous_alloc.chunked_response_metadata_spills),
                pending_backend_byte_heap_fallbacks_delta = current_alloc
                    .pending_backend_byte_heap_fallbacks
                    .saturating_sub(previous_alloc.pending_backend_byte_heap_fallbacks),
                regular_pool_buffer_holds_delta = current_alloc
                    .regular_pool_buffer_holds
                    .saturating_sub(previous_alloc.regular_pool_buffer_holds),
                regular_pool_buffer_hold_samples_delta = current_alloc
                    .regular_pool_buffer_hold_samples
                    .saturating_sub(previous_alloc.regular_pool_buffer_hold_samples),
                regular_pool_buffer_hold_sampled_micros_total_delta = current_alloc
                    .regular_pool_buffer_hold_micros_total
                    .saturating_sub(previous_alloc.regular_pool_buffer_hold_micros_total),
                regular_pool_buffer_hold_sampled_micros_max =
                    current_alloc.regular_pool_buffer_hold_micros_max,
                capture_pool_buffer_holds_delta = current_alloc
                    .capture_pool_buffer_holds
                    .saturating_sub(previous_alloc.capture_pool_buffer_holds),
                capture_pool_buffer_hold_samples_delta = current_alloc
                    .capture_pool_buffer_hold_samples
                    .saturating_sub(previous_alloc.capture_pool_buffer_hold_samples),
                capture_pool_buffer_hold_sampled_micros_total_delta = current_alloc
                    .capture_pool_buffer_hold_micros_total
                    .saturating_sub(previous_alloc.capture_pool_buffer_hold_micros_total),
                capture_pool_buffer_hold_sampled_micros_max =
                    current_alloc.capture_pool_buffer_hold_micros_max,
                "Hot path allocation metrics"
            );

            previous = current;
            previous_alloc = current_alloc;
        }
    });
}

#[cfg(tokio_unstable)]
#[derive(Clone, Copy, Debug)]
struct TokioRuntimeMetricsSnapshot {
    alive_tasks: usize,
    workers: usize,
    global_queue_depth: usize,
    blocking_queue_depth: usize,
    remote_schedule_count: u64,
    budget_forced_yield_count: u64,
    worker_local_schedule_count: u64,
    worker_overflow_count: u64,
    worker_steal_count: u64,
    worker_steal_operations: u64,
    worker_poll_count: u64,
    worker_park_count: u64,
    worker_noop_count: u64,
    worker_busy_total_ns: u128,
    worker_busy_min_ns: u128,
    worker_busy_max_ns: u128,
}

#[cfg(tokio_unstable)]
impl TokioRuntimeMetricsSnapshot {
    fn capture(metrics: &tokio::runtime::RuntimeMetrics) -> Self {
        let workers = metrics.num_workers();
        let mut worker_local_schedule_count = 0u64;
        let mut worker_overflow_count = 0u64;
        let mut worker_steal_count = 0u64;
        let mut worker_steal_operations = 0u64;
        let mut worker_poll_count = 0u64;
        let mut worker_park_count = 0u64;
        let mut worker_noop_count = 0u64;
        let mut worker_busy_total_ns = 0u128;
        let mut worker_busy_min_ns = u128::MAX;
        let mut worker_busy_max_ns = 0u128;

        for worker in 0..workers {
            worker_local_schedule_count += metrics.worker_local_schedule_count(worker);
            worker_overflow_count += metrics.worker_overflow_count(worker);
            worker_steal_count += metrics.worker_steal_count(worker);
            worker_steal_operations += metrics.worker_steal_operations(worker);
            worker_poll_count += metrics.worker_poll_count(worker);
            worker_park_count += metrics.worker_park_count(worker);
            worker_noop_count += metrics.worker_noop_count(worker);

            let busy_ns = metrics.worker_total_busy_duration(worker).as_nanos();
            worker_busy_total_ns += busy_ns;
            worker_busy_min_ns = worker_busy_min_ns.min(busy_ns);
            worker_busy_max_ns = worker_busy_max_ns.max(busy_ns);
        }

        Self {
            alive_tasks: metrics.num_alive_tasks(),
            workers,
            global_queue_depth: metrics.global_queue_depth(),
            blocking_queue_depth: metrics.blocking_queue_depth(),
            remote_schedule_count: metrics.remote_schedule_count(),
            budget_forced_yield_count: metrics.budget_forced_yield_count(),
            worker_local_schedule_count,
            worker_overflow_count,
            worker_steal_count,
            worker_steal_operations,
            worker_poll_count,
            worker_park_count,
            worker_noop_count,
            worker_busy_total_ns,
            worker_busy_min_ns: if workers == 0 { 0 } else { worker_busy_min_ns },
            worker_busy_max_ns,
        }
    }
}

#[cfg(tokio_unstable)]
fn tokio_runtime_metrics_interval() -> Option<std::time::Duration> {
    let raw = std::env::var_os("NNTP_PROXY_TOKIO_RUNTIME_METRICS_SECS")?;
    let raw = raw.to_string_lossy();
    let secs = raw.parse::<u64>().ok()?;
    (secs > 0).then(|| std::time::Duration::from_secs(secs))
}

/// Spawn background task to periodically log Tokio runtime scheduler metrics.
///
/// Enable this only for targeted profiling sessions:
/// `NNTP_PROXY_TOKIO_RUNTIME_METRICS_SECS=<seconds>`.
#[cfg(tokio_unstable)]
pub fn spawn_tokio_runtime_metrics_logger() {
    spawn_tokio_runtime_metrics_logger_named("main".to_string());
}

#[cfg(tokio_unstable)]
pub(super) fn spawn_worker_tokio_runtime_metrics_logger(worker_index: usize) {
    spawn_tokio_runtime_metrics_logger_named(format!("worker-{worker_index}"));
}

#[cfg(tokio_unstable)]
fn spawn_tokio_runtime_metrics_logger_named(runtime_name: String) {
    use tracing::info;

    let Some(period) = tokio_runtime_metrics_interval() else {
        return;
    };

    let handle = tokio::runtime::Handle::current();
    let mut previous = TokioRuntimeMetricsSnapshot::capture(&handle.metrics());

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            let current = TokioRuntimeMetricsSnapshot::capture(&handle.metrics());

            let busy_total_delta_ns = current
                .worker_busy_total_ns
                .saturating_sub(previous.worker_busy_total_ns);
            let busy_min_delta_ns = current
                .worker_busy_min_ns
                .saturating_sub(previous.worker_busy_min_ns);
            let busy_max_delta_ns = current
                .worker_busy_max_ns
                .saturating_sub(previous.worker_busy_max_ns);

            info!(
                runtime = %runtime_name,
                workers = current.workers,
                alive_tasks = current.alive_tasks,
                global_queue_depth = current.global_queue_depth,
                blocking_queue_depth = current.blocking_queue_depth,
                remote_schedule_delta = current
                    .remote_schedule_count
                    .saturating_sub(previous.remote_schedule_count),
                budget_forced_yield_delta = current
                    .budget_forced_yield_count
                    .saturating_sub(previous.budget_forced_yield_count),
                worker_local_schedule_delta = current
                    .worker_local_schedule_count
                    .saturating_sub(previous.worker_local_schedule_count),
                worker_overflow_delta = current
                    .worker_overflow_count
                    .saturating_sub(previous.worker_overflow_count),
                worker_steal_delta = current
                    .worker_steal_count
                    .saturating_sub(previous.worker_steal_count),
                worker_steal_ops_delta = current
                    .worker_steal_operations
                    .saturating_sub(previous.worker_steal_operations),
                worker_poll_delta = current
                    .worker_poll_count
                    .saturating_sub(previous.worker_poll_count),
                worker_park_delta = current
                    .worker_park_count
                    .saturating_sub(previous.worker_park_count),
                worker_noop_delta = current
                    .worker_noop_count
                    .saturating_sub(previous.worker_noop_count),
                worker_busy_total_ms_delta = busy_total_delta_ns / 1_000_000,
                worker_busy_min_ms_delta = busy_min_delta_ns / 1_000_000,
                worker_busy_max_ms_delta = busy_max_delta_ns / 1_000_000,
                "Tokio runtime metrics"
            );

            previous = current;
        }
    });
}

#[cfg(not(tokio_unstable))]
pub fn spawn_tokio_runtime_metrics_logger() {
    if std::env::var_os("NNTP_PROXY_TOKIO_RUNTIME_METRICS_SECS").is_some() {
        tracing::warn!("NNTP_PROXY_TOKIO_RUNTIME_METRICS_SECS requires a tokio_unstable build");
    }
}

/// Persist runtime state that should survive process restarts.
///
/// Saves metrics unconditionally and availability state when the proxy uses
/// the dedicated availability index.
///
/// # Errors
/// Returns an error if metrics or availability persistence fails, but still
/// attempts both writes so one failure does not suppress the other.
pub async fn persist_runtime_state(
    proxy: &std::sync::Arc<crate::NntpProxy>,
    stats_path: std::path::PathBuf,
    availability_path: Option<std::path::PathBuf>,
    server_names: Vec<String>,
) -> Result<()> {
    persist_runtime_state_parts(
        proxy.metrics(),
        proxy.cache(),
        stats_path,
        availability_path,
        server_names,
    )
    .await
}

/// Persist metrics and availability state from shared components.
///
/// # Errors
/// Returns an error if metrics or availability persistence fails, but still
/// attempts both writes so one failure does not suppress the other.
pub async fn persist_runtime_state_parts(
    metrics: &crate::metrics::MetricsCollector,
    cache: &std::sync::Arc<crate::cache::UnifiedCache>,
    stats_path: std::path::PathBuf,
    availability_path: Option<std::path::PathBuf>,
    server_names: Vec<String>,
) -> Result<()> {
    let mut first_error = None;

    let metrics = metrics.clone();
    let metrics_path = stats_path.clone();
    handle_shutdown_metrics_save_result(
        &mut first_error,
        &stats_path,
        tokio::task::spawn_blocking(move || metrics.save_to_disk(&metrics_path, &server_names))
            .await,
    );

    if let Some(path) = availability_path {
        let cache = cache.clone();
        let save_path = path.clone();
        handle_shutdown_availability_save_result(
            &mut first_error,
            &path,
            tokio::task::spawn_blocking(move || cache.save_to_disk(&save_path)).await,
        );
    }

    if let Some(error) = first_error {
        Err(error)
    } else {
        Ok(())
    }
}

fn remember_first_persistence_error(slot: &mut Option<anyhow::Error>, error: anyhow::Error) {
    if slot.is_none() {
        *slot = Some(error);
    }
}

fn handle_shutdown_metrics_save_result(
    first_error: &mut Option<anyhow::Error>,
    stats_path: &std::path::Path,
    result: Result<Result<()>, tokio::task::JoinError>,
) {
    use tracing::{info, warn};

    match result {
        Ok(Ok(())) => info!("Metrics saved to {}", stats_path.display()),
        Ok(Err(e)) => {
            warn!("Failed to save metrics on shutdown: {}", e);
            remember_first_persistence_error(first_error, e);
        }
        Err(e) => {
            warn!("Failed to join metrics save task on shutdown: {}", e);
            remember_first_persistence_error(first_error, e.into());
        }
    }
}

fn handle_shutdown_availability_save_result(
    first_error: &mut Option<anyhow::Error>,
    availability_path: &std::path::Path,
    result: Result<Result<bool>, tokio::task::JoinError>,
) {
    use tracing::{info, warn};

    match result {
        Ok(Ok(true)) => info!(
            "Availability index saved to {}",
            availability_path.display()
        ),
        Ok(Ok(false)) => {}
        Ok(Err(e)) => {
            warn!("Failed to save availability index on shutdown: {}", e);
            remember_first_persistence_error(first_error, e);
        }
        Err(e) => {
            warn!("Failed to join availability save task on shutdown: {}", e);
            remember_first_persistence_error(first_error, e.into());
        }
    }
}

fn handle_periodic_metrics_save_result(
    stats_path: &std::path::Path,
    result: Result<Result<()>, tokio::task::JoinError>,
) {
    use tracing::warn;

    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => warn!("Failed to save metrics to {}: {}", stats_path.display(), e),
        Err(e) => warn!("Failed to save metrics to {}: {}", stats_path.display(), e),
    }
}

fn handle_periodic_availability_save_result(
    availability_path: &std::path::Path,
    result: Result<Result<bool>, tokio::task::JoinError>,
) {
    use tracing::warn;

    match result {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => warn!(
            "Failed to save availability index to {}: {}",
            availability_path.display(),
            e
        ),
        Err(e) => warn!(
            "Failed to save availability index to {}: {}",
            availability_path.display(),
            e
        ),
    }
}

/// Spawn graceful shutdown handler
///
/// Waits for shutdown signal, then:
/// 1. Sends shutdown notification via channel
/// 2. Calls `graceful_shutdown()` on proxy
///
/// Returns the shutdown receiver channel.
#[must_use]
pub fn spawn_shutdown_handler(
    proxy: &std::sync::Arc<crate::NntpProxy>,
    stats_path: std::path::PathBuf,
    availability_path: Option<std::path::PathBuf>,
    server_names: Vec<String>,
) -> tokio::sync::mpsc::Receiver<()> {
    use std::sync::Arc;
    use tracing::{info, warn};

    let (shutdown_tx, shutdown_rx) = tokio::sync::mpsc::channel::<()>(1);
    let proxy = Arc::clone(proxy);

    tokio::spawn(async move {
        shutdown_signal().await;
        info!("Shutdown signal received");

        if let Err(e) =
            persist_runtime_state(&proxy, stats_path, availability_path, server_names).await
        {
            warn!("Failed to persist runtime state on shutdown: {}", e);
        }

        // Notify listeners
        match shutdown_tx.try_send(()) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
        }

        // Close idle connections
        proxy.graceful_shutdown().await;
        info!("Graceful shutdown complete");
    });

    shutdown_rx
}

pub(crate) enum AcceptShutdown {
    Mpsc(tokio::sync::mpsc::Receiver<()>),
    Watch(tokio::sync::watch::Receiver<bool>),
}

impl AcceptShutdown {
    async fn wait(&mut self) {
        match self {
            Self::Mpsc(rx) => {
                let _ = rx.recv().await;
            }
            Self::Watch(rx) => {
                let _ = wait_for_watch_true(rx).await;
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcceptPoolShutdown {
    FullProxy,
    PoolsOnly,
}

pub(crate) async fn wait_for_watch_true(rx: &mut tokio::sync::watch::Receiver<bool>) -> bool {
    loop {
        if *rx.borrow_and_update() {
            return true;
        }
        if rx.changed().await.is_err() {
            return false;
        }
    }
}

pub(crate) trait TcpAcceptSource: Send + Sync {
    fn accept(
        &self,
    ) -> impl std::future::Future<
        Output = std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>,
    > + Send;
}

impl TcpAcceptSource for tokio::net::TcpListener {
    fn accept(
        &self,
    ) -> impl std::future::Future<
        Output = std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>,
    > + Send {
        Self::accept(self)
    }
}

impl<T: TcpAcceptSource + ?Sized> TcpAcceptSource for std::sync::Arc<T> {
    fn accept(
        &self,
    ) -> impl std::future::Future<
        Output = std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>,
    > + Send {
        (**self).accept()
    }
}

pub(crate) enum ConnectionIngress {
    Listener {
        listener: tokio::net::TcpListener,
        accept_monitor: crate::network::AcceptErrorMonitor,
    },
    Dispatched(tokio::sync::mpsc::UnboundedReceiver<sharded::DispatchedConnection>),
    #[cfg(test)]
    Test(tokio::sync::mpsc::UnboundedReceiver<Result<Option<IngressConnection>>>),
    #[cfg(test)]
    ScriptedListener {
        listener: std::sync::Arc<tests::ScriptedTcpListener>,
        accept_monitor: crate::network::AcceptErrorMonitor,
    },
}

type IngressConnection = (
    crate::session::ClientSocket,
    std::net::SocketAddr,
    Option<sharded::WorkerConnectionGuard>,
);

enum IngressStep {
    Connection(IngressConnection),
    Closed,
    TransientError,
    AcceptBackoff(std::time::Duration),
}

async fn accept_listener_step<L: TcpAcceptSource>(
    listener: &L,
    accept_monitor: &mut crate::network::AcceptErrorMonitor,
) -> Result<IngressStep> {
    match listener.accept().await {
        Ok((stream, addr)) => Ok(IngressStep::Connection((stream.into(), addr, None))),
        Err(err) => match accept_monitor.on_error("client listener", &err) {
            crate::network::AcceptErrorAction::RetryImmediately => Ok(IngressStep::TransientError),
            crate::network::AcceptErrorAction::Backoff(delay) => {
                Ok(IngressStep::AcceptBackoff(delay))
            }
            crate::network::AcceptErrorAction::Fatal => {
                Err(anyhow::Error::new(err).context("Fatal client listener accept error"))
            }
        },
    }
}

impl ConnectionIngress {
    async fn next(&mut self) -> Result<IngressStep> {
        match self {
            Self::Listener {
                listener,
                accept_monitor,
            } => accept_listener_step(listener, accept_monitor).await,
            #[cfg(test)]
            Self::ScriptedListener {
                listener,
                accept_monitor,
            } => accept_listener_step(&**listener, accept_monitor).await,
            Self::Dispatched(rx) => {
                while let Some(dispatched) = rx.recv().await {
                    match tokio::net::TcpStream::from_std(dispatched.stream) {
                        Ok(stream) => {
                            return Ok(IngressStep::Connection((
                                stream.into(),
                                dispatched.addr,
                                Some(dispatched._guard),
                            )));
                        }
                        Err(err) => {
                            tracing::error!(
                                "Failed to register dispatched stream for {}: {:?}",
                                dispatched.addr,
                                err
                            );
                        }
                    }
                }
                Ok(IngressStep::Closed)
            }
            #[cfg(test)]
            Self::Test(rx) => match rx.recv().await.unwrap_or(Ok(None))? {
                Some(conn) => Ok(IngressStep::Connection(conn)),
                None => Ok(IngressStep::Closed),
            },
        }
    }
}

/// Run the main accept loop for client connections
///
/// Accepts connections and spawns a task for each based on routing mode.
/// Transient accept errors are retried immediately and resource-exhaustion
/// errors back off briefly until shutdown.
///
/// # Errors
/// Returns an error only if ingress ends with an unrecoverable failure.
pub async fn run_accept_loop(
    proxy: std::sync::Arc<crate::NntpProxy>,
    listener: tokio::net::TcpListener,
    shutdown_rx: tokio::sync::mpsc::Receiver<()>,
    routing_mode: crate::RoutingMode,
) -> Result<()> {
    run_ingress_loop_with_shutdown(
        proxy,
        ConnectionIngress::Listener {
            listener,
            accept_monitor: crate::network::AcceptErrorMonitor::default(),
        },
        AcceptShutdown::Mpsc(shutdown_rx),
        routing_mode,
        AcceptPoolShutdown::FullProxy,
    )
    .await
}

pub(crate) async fn run_ingress_loop_with_shutdown(
    proxy: std::sync::Arc<crate::NntpProxy>,
    mut ingress: ConnectionIngress,
    mut shutdown_rx: AcceptShutdown,
    routing_mode: crate::RoutingMode,
    pool_shutdown: AcceptPoolShutdown,
) -> Result<()> {
    use tracing::{error, info};

    let uses_per_command = routing_mode.supports_per_command_routing();
    let mut client_tasks = tokio::task::JoinSet::new();
    let mut accept_backoff: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    let ingress_result = loop {
        tokio::select! {
            biased;

            () = shutdown_rx.wait() => {
                info!("Shutdown initiated, stopping accept loop");
                break Ok(());
            }

            Some(join_result) = client_tasks.join_next(), if !client_tasks.is_empty() => {
                if let Err(error) = join_result
                    && !error.is_cancelled()
                {
                    error!("Client session task failed: {:?}", error);
                }
            }

            () = crate::network::wait_optional_backoff(&mut accept_backoff), if accept_backoff.is_some() => {
                accept_backoff = None;
            }

            accept_result = ingress.next(), if accept_backoff.is_none() => {
                let (stream, addr, guard) = match accept_result {
                    Ok(IngressStep::Connection(conn)) => conn,
                    Ok(IngressStep::TransientError) => continue,
                    Ok(IngressStep::AcceptBackoff(delay)) => {
                        accept_backoff = Some(Box::pin(tokio::time::sleep(delay)));
                        continue;
                    }
                    Ok(IngressStep::Closed) => {
                        info!("Connection dispatch channel closed, stopping worker loop");
                        break Ok(());
                    }
                    Err(err) => {
                        error!("Ingress error, stopping accept loop: {:?}", err);
                        break Err(err);
                    }
                };
                let proxy = proxy.clone();

                let client_task = async move {
                    let _guard = guard;
                    let result = if uses_per_command {
                        proxy.handle_client_per_command_routing(stream, addr.into()).await
                    } else {
                        proxy.handle_client(stream, addr.into()).await
                    };

                    match result {
                        // Normal completion, client disconnect, or backend error already logged by lifecycle.
                        Ok(())
                        | Err(crate::session::SessionError::ClientDisconnect(_))
                        | Err(crate::session::SessionError::Backend(_)) => {}
                    }
                };

                client_tasks.spawn(client_task);
            }
        }
    };

    client_tasks.abort_all();
    let drain_deadline =
        tokio::time::Instant::now() + crate::constants::timeout::SHUTDOWN_TASK_DRAIN;
    while !client_tasks.is_empty() {
        let now = tokio::time::Instant::now();
        if now >= drain_deadline {
            error!(
                remaining_tasks = client_tasks.len(),
                "Timed out waiting for client tasks to drain during shutdown"
            );
            break;
        }

        let remaining = drain_deadline.saturating_duration_since(now);
        match tokio::time::timeout(remaining, client_tasks.join_next()).await {
            Ok(Some(join_result)) => {
                if let Err(error) = join_result
                    && !error.is_cancelled()
                {
                    error!("Client session task failed during shutdown: {:?}", error);
                }
            }
            Ok(None) => break,
            Err(_) => {
                error!(
                    remaining_tasks = client_tasks.len(),
                    "Timed out waiting for client tasks to join during shutdown"
                );
                break;
            }
        }
    }

    match pool_shutdown {
        AcceptPoolShutdown::FullProxy => proxy.graceful_shutdown().await,
        AcceptPoolShutdown::PoolsOnly => proxy.graceful_shutdown_pools().await,
    }
    info!("Proxy shutdown complete");

    ingress_result
}

// ============================================================================
// Metrics Persistence Utilities
// ============================================================================

/// Resolve the metrics stats file path
///
/// If `stats_file` is configured, use it; otherwise default to "stats.json" alongside config file.
///
/// # Arguments
/// * `config_path` - Path to the configuration file
/// * `configured_path` - Optional configured path from config file
#[must_use]
pub fn resolve_stats_file_path(
    config_path: &str,
    configured_path: Option<&std::path::PathBuf>,
) -> std::path::PathBuf {
    use std::path::Path;

    configured_path.map_or_else(
        || {
            // Default to stats.json alongside config file
            let config_dir = Path::new(config_path)
                .parent()
                .unwrap_or_else(|| Path::new("."));
            config_dir.join("stats.json")
        },
        std::clone::Clone::clone,
    )
}

/// Resolve the persistence path for the availability index when body storage is disabled.
///
/// Returns None unless `store_article_bodies = false`. If `availability_index_path` is
/// configured, use it; otherwise default to "availability.idx" alongside config.
#[must_use]
pub fn resolve_availability_file_path(
    config_path: &str,
    cache_config: Option<&crate::config::Cache>,
) -> Option<std::path::PathBuf> {
    use std::path::Path;

    let cache_config = cache_config?;
    if cache_config.store_article_bodies {
        return None;
    }

    Some(
        cache_config
            .availability_index_path
            .clone()
            .unwrap_or_else(|| {
                let config_dir = Path::new(config_path)
                    .parent()
                    .unwrap_or_else(|| Path::new("."));
                config_dir.join("availability.idx")
            }),
    )
}

/// Load metrics from disk if the stats file exists
///
/// Returns None if file doesn't exist, is empty, or can't be parsed.
/// Errors are logged but not fatal.
///
/// # Arguments
/// * `stats_path` - Path to the stats JSON file
/// * `server_names` - Current backend server names (for matching restored data)
pub fn load_metrics_from_disk(
    stats_path: &std::path::Path,
    server_names: &[String],
) -> Option<crate::metrics::MetricsStore> {
    use tracing::{info, warn};

    match crate::metrics::MetricsStore::load(stats_path, server_names) {
        Ok(Some(store)) => {
            info!("Restored metrics from {}", stats_path.display());
            Some(store)
        }
        Ok(None) => {
            info!(
                "Stats file {} is empty or doesn't exist, starting fresh",
                stats_path.display()
            );
            None
        }
        Err(e) => {
            warn!(
                "Failed to load stats from {}: {}, starting fresh",
                stats_path.display(),
                e
            );
            None
        }
    }
}

/// Load availability state from disk if the file exists.
///
/// Returns true when an availability-only cache was restored successfully.
pub fn load_availability_from_disk(
    cache: &std::sync::Arc<crate::cache::UnifiedCache>,
    availability_path: &std::path::Path,
) -> bool {
    use tracing::{info, warn};

    match cache.load_from_disk(availability_path) {
        Ok(true) => {
            info!(
                "Restored availability index from {}",
                availability_path.display()
            );
            true
        }
        Ok(false) => {
            info!(
                "Availability file {} is missing or not needed, starting fresh",
                availability_path.display()
            );
            false
        }
        Err(e) => {
            warn!(
                "Failed to load availability index from {}: {}, starting fresh",
                availability_path.display(),
                e
            );
            false
        }
    }
}

/// Spawn background task to periodically save metrics to disk
///
/// Saves every 30 seconds. Logs errors but doesn't fail.
pub fn spawn_metrics_saver(
    proxy: &std::sync::Arc<crate::NntpProxy>,
    stats_path: std::path::PathBuf,
    server_names: Vec<String>,
) {
    spawn_metrics_saver_parts(proxy.metrics(), stats_path, server_names);
}

/// Spawn background task to periodically save metrics from a shared collector.
pub fn spawn_metrics_saver_parts(
    metrics: &crate::metrics::MetricsCollector,
    stats_path: std::path::PathBuf,
    server_names: Vec<String>,
) {
    let metrics = metrics.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let path = stats_path.clone();
            let names = server_names.clone();
            let metrics = metrics.clone();
            let save_path = path.clone();
            handle_periodic_metrics_save_result(
                &stats_path,
                tokio::task::spawn_blocking(move || metrics.save_to_disk(&save_path, &names)).await,
            );
        }
    });
}

/// Spawn background task to periodically save availability state to disk.
///
/// Saves every 30 seconds when the proxy uses the dedicated availability index.
pub fn spawn_availability_saver(
    proxy: &std::sync::Arc<crate::NntpProxy>,
    availability_path: Option<std::path::PathBuf>,
) {
    spawn_availability_saver_for_cache(proxy.cache(), availability_path);
}

/// Spawn background task to periodically save availability state for a shared cache.
pub fn spawn_availability_saver_for_cache(
    cache: &std::sync::Arc<crate::cache::UnifiedCache>,
    availability_path: Option<std::path::PathBuf>,
) {
    use std::sync::Arc;

    let Some(availability_path) = availability_path else {
        return;
    };

    let cache = Arc::clone(cache);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(30));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let cache = Arc::clone(&cache);
            let path = availability_path.clone();
            let save_path = path.clone();
            handle_periodic_availability_save_result(
                &path,
                tokio::task::spawn_blocking(move || cache.save_to_disk(&save_path)).await,
            );
        }
    });
}

/// Spawn background task that periodically checks for and clears idle backend connections.
///
/// Runs every 60 seconds and delegates to [`crate::NntpProxy`] stale-pool cleanup,
/// which checks each backend independently against its configured `backend_idle_timeout`.
///
/// This prevents zombie connections from accumulating during extended idle periods,
/// which was causing connection limit cascades in the observed 6-day failure.
pub fn spawn_idle_connection_clearer(proxy: &std::sync::Arc<crate::NntpProxy>) {
    use std::sync::Arc;
    use std::time::Duration;

    /// How often to check for idle backends
    const CHECK_INTERVAL: Duration = Duration::from_secs(60);

    let proxy = Arc::clone(proxy);

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            proxy.evict_idle_backend_connections();
            proxy.check_and_clear_stale_pools();
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::types::Port;

    #[test]
    fn test_runtime_config_from_args_default() {
        let config = RuntimeConfig::from_args(None);

        // Should default to single-threaded (1 thread)
        assert_eq!(config.worker_threads(), 1);
        assert!(config.is_single_threaded());
        assert_eq!(config.cpu_pinning, CpuPinning::Enabled);
    }

    #[test]
    fn test_runtime_config_from_args_explicit() {
        let thread_count = ThreadCount::new(4).unwrap();
        let config = RuntimeConfig::from_args(Some(thread_count));

        assert_eq!(config.worker_threads(), 4);
        assert!(!config.is_single_threaded());
    }

    #[test]
    fn test_runtime_config_single_threaded() {
        let thread_count = ThreadCount::new(1).unwrap();
        let config = RuntimeConfig::from_args(Some(thread_count));

        assert_eq!(config.worker_threads(), 1);
        assert!(config.is_single_threaded());
    }

    #[test]
    fn test_runtime_config_multi_threaded() {
        let thread_count = ThreadCount::new(8).unwrap();
        let config = RuntimeConfig::from_args(Some(thread_count));

        assert_eq!(config.worker_threads(), 8);
        assert_eq!(config.cpu_pinning, CpuPinning::Enabled);
    }

    #[test]
    fn test_runtime_config_without_cpu_pinning() {
        let thread_count = ThreadCount::new(4).unwrap();
        let config = RuntimeConfig::from_args(Some(thread_count)).without_cpu_pinning();

        assert_eq!(config.worker_threads(), 4);
        assert_eq!(config.cpu_pinning, CpuPinning::Disabled);
    }

    #[test]
    fn test_runtime_config_default() {
        let config = RuntimeConfig::default();

        // Should match from_args(None)
        let expected = RuntimeConfig::from_args(None);
        assert_eq!(config.worker_threads(), expected.worker_threads());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_build_single_cpu_affinity_set_sets_requested_core() {
        let cpu_set = build_single_cpu_affinity_set(4);

        assert!(cpu_set.is_set(4));
        assert!(!cpu_set.is_set(3));
        assert!(!cpu_set.is_set(5));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_cpu_cores_from_affinity_uses_allowed_cpu_ids() {
        let mut affinity = rustix::thread::CpuSet::new();
        affinity.set(2);
        affinity.set(4);
        affinity.set(6);

        assert_eq!(cpu_cores_from_affinity(&affinity, 2), vec![2, 4]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_cpu_cores_from_affinity_falls_back_when_mask_is_empty() {
        let affinity = rustix::thread::CpuSet::new();

        assert_eq!(cpu_cores_from_affinity(&affinity, 4), vec![0]);
    }

    #[cfg(target_os = "linux")]
    fn allowed_cpu_ids(affinity: &rustix::thread::CpuSet) -> Vec<usize> {
        (0..rustix::thread::CpuSet::MAX_CPU)
            .filter(|&core| affinity.is_set(core))
            .collect()
    }

    #[cfg(target_os = "linux")]
    struct RestoreAffinityGuard {
        tid: rustix::thread::Pid,
        initial: rustix::thread::CpuSet,
    }

    #[cfg(target_os = "linux")]
    impl Drop for RestoreAffinityGuard {
        fn drop(&mut self) {
            let _ = rustix::thread::sched_setaffinity(Some(self.tid), &self.initial);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_worker_cpu_core_for_index_pins_only_worker_slots() {
        let cores = [8, 9];
        assert_eq!(worker_cpu_core_for_index(&cores, 4, 0), Some(8));
        assert_eq!(worker_cpu_core_for_index(&cores, 4, 1), Some(9));
        assert_eq!(worker_cpu_core_for_index(&cores, 4, 2), Some(8));
        assert_eq!(worker_cpu_core_for_index(&cores, 4, 3), Some(9));
        assert_eq!(worker_cpu_core_for_index(&cores, 4, 4), None);
        assert_eq!(worker_cpu_core_for_index(&cores, 4, 5), None);

        let spare_cores = [2, 4, 6];
        assert_eq!(worker_cpu_core_for_index(&spare_cores, 2, 0), Some(2));
        assert_eq!(worker_cpu_core_for_index(&spare_cores, 2, 1), Some(4));
        assert_eq!(worker_cpu_core_for_index(&spare_cores, 2, 2), None);

        assert_eq!(worker_cpu_core_for_index(&[], 2, 0), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_blocking_thread_affinity_excludes_pinned_cores_when_spare_cpus_exist() {
        let mut inherited = rustix::thread::CpuSet::new();
        for core in 0..=3 {
            inherited.set(core);
        }

        let blocking = blocking_thread_affinity(&inherited, &[0, 1]);
        assert!(!blocking.is_set(0));
        assert!(!blocking.is_set(1));
        assert!(blocking.is_set(2));
        assert!(blocking.is_set(3));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_blocking_thread_affinity_falls_back_when_no_spare_cpus() {
        let mut inherited = rustix::thread::CpuSet::new();
        inherited.set(0);
        inherited.set(1);

        assert_eq!(blocking_thread_affinity(&inherited, &[0, 1]), inherited);

        let empty = rustix::thread::CpuSet::new();
        assert_eq!(blocking_thread_affinity(&empty, &[0]), empty);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_build_runtime_single_threaded_does_not_mutate_caller_affinity() {
        use rustix::thread::{gettid, sched_getaffinity};

        let tid = gettid();
        let initial_affinity = sched_getaffinity(Some(tid)).unwrap();
        let _restore_guard = RestoreAffinityGuard {
            tid,
            initial: initial_affinity,
        };

        let rt = RuntimeConfig::from_args(Some(ThreadCount::new(1).unwrap()))
            .build_runtime()
            .unwrap();

        assert_eq!(sched_getaffinity(Some(tid)).unwrap(), initial_affinity);
        let (in_rt_affinity, blocking_affinity) = rt.block_on(async {
            let in_rt_affinity = sched_getaffinity(Some(gettid())).unwrap();
            let blocking_affinity =
                tokio::task::spawn_blocking(|| sched_getaffinity(Some(gettid())).unwrap())
                    .await
                    .unwrap();
            (in_rt_affinity, blocking_affinity)
        });
        assert_eq!(in_rt_affinity, initial_affinity);
        assert_eq!(blocking_affinity, initial_affinity);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_block_on_single_threaded_pins_to_first_core_excludes_blocking_and_restores_affinity() {
        use rustix::thread::{gettid, sched_getaffinity};

        let tid = gettid();
        let initial_affinity = sched_getaffinity(Some(tid)).unwrap();
        let _restore_guard = RestoreAffinityGuard {
            tid,
            initial: initial_affinity,
        };
        let expected_core = available_cpu_cores(1)[0];
        let expected_blocking_affinity =
            blocking_thread_affinity(&initial_affinity, &[expected_core]);

        let (runtime_affinity, blocking_affinity) =
            RuntimeConfig::from_args(Some(ThreadCount::new(1).unwrap()))
                .block_on(async {
                    let runtime_affinity = sched_getaffinity(Some(gettid())).unwrap();
                    let blocking_affinity =
                        tokio::task::spawn_blocking(|| sched_getaffinity(Some(gettid())).unwrap())
                            .await
                            .unwrap();
                    (runtime_affinity, blocking_affinity)
                })
                .unwrap();

        assert_eq!(
            runtime_affinity,
            build_single_cpu_affinity_set(expected_core)
        );
        assert_eq!(blocking_affinity, expected_blocking_affinity);

        if allowed_cpu_ids(&initial_affinity).len() > 1 {
            assert!(!blocking_affinity.is_set(expected_core));
        }

        assert_eq!(sched_getaffinity(Some(tid)).unwrap(), initial_affinity);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_build_runtime_multi_threaded_blocking_thread_affinity() {
        use rustix::thread::{gettid, sched_getaffinity};

        let initial_affinity = sched_getaffinity(None).unwrap();
        let pinned_cores = cpu_cores_from_affinity(&initial_affinity, 2);
        let expected_blocking_affinity = blocking_thread_affinity(&initial_affinity, &pinned_cores);

        let rt = RuntimeConfig::from_args(Some(ThreadCount::new(2).unwrap()))
            .build_runtime()
            .unwrap();

        let (worker_affinity, blocking_from_caller, blocking_from_worker) = rt.block_on(async {
            let worker_affinity = tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                sched_getaffinity(Some(gettid())).unwrap()
            })
            .await
            .unwrap();
            let blocking_from_caller =
                tokio::task::spawn_blocking(|| sched_getaffinity(Some(gettid())).unwrap())
                    .await
                    .unwrap();
            let blocking_from_worker = tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                tokio::task::spawn_blocking(|| sched_getaffinity(Some(gettid())).unwrap())
                    .await
                    .unwrap()
            })
            .await
            .unwrap();

            (worker_affinity, blocking_from_caller, blocking_from_worker)
        });

        let worker_cores = allowed_cpu_ids(&worker_affinity);
        assert_eq!(worker_cores.len(), 1);
        assert!(pinned_cores.contains(&worker_cores[0]));
        assert_eq!(blocking_from_caller, expected_blocking_affinity);
        assert_eq!(blocking_from_worker, expected_blocking_affinity);

        if allowed_cpu_ids(&initial_affinity).len() > pinned_cores.len() {
            for &core in &pinned_cores {
                assert!(!blocking_from_caller.is_set(core));
                assert!(!blocking_from_worker.is_set(core));
            }
        }
    }

    // Edge case tests

    #[test]
    fn test_runtime_config_zero_threads_auto() {
        // ThreadCount(0) means auto-detect CPUs
        // We can't test ThreadCount::new(0) directly as it returns None,
        // but we can test the from_args behavior
        let config = RuntimeConfig::from_args(None);
        assert_eq!(config.worker_threads(), 1); // Defaults to 1
    }

    #[test]
    fn test_runtime_config_large_thread_count() {
        let thread_count = ThreadCount::new(128).unwrap();
        let config = RuntimeConfig::from_args(Some(thread_count));

        assert_eq!(config.worker_threads(), 128);
        assert!(!config.is_single_threaded());
    }

    #[test]
    fn test_block_on_single_threaded_without_cpu_pinning() {
        #[cfg(target_os = "linux")]
        let initial_affinity = rustix::thread::sched_getaffinity(None).unwrap();

        let value = RuntimeConfig::from_args(Some(ThreadCount::new(1).unwrap()))
            .without_cpu_pinning()
            .block_on(async {
                #[cfg(target_os = "linux")]
                {
                    use rustix::thread::{gettid, sched_getaffinity};
                    assert_eq!(sched_getaffinity(Some(gettid())).unwrap(), initial_affinity);
                    let blocking_affinity =
                        tokio::task::spawn_blocking(|| sched_getaffinity(Some(gettid())).unwrap())
                            .await
                            .unwrap();
                    assert_eq!(blocking_affinity, initial_affinity);
                }
                7usize
            })
            .unwrap();
        assert_eq!(value, 7);

        #[cfg(target_os = "linux")]
        assert_eq!(
            rustix::thread::sched_getaffinity(None).unwrap(),
            initial_affinity
        );
    }

    #[test]
    fn test_build_runtime_multi_threaded_without_cpu_pinning() {
        let rt = RuntimeConfig::from_args(Some(ThreadCount::new(2).unwrap()))
            .without_cpu_pinning()
            .build_runtime()
            .unwrap();

        let value = rt.block_on(async { tokio::task::spawn(async { 11usize }).await.unwrap() });
        assert_eq!(value, 11);
    }

    #[test]
    fn test_build_runtime_multi_threaded_with_cpu_pinning() {
        let rt = RuntimeConfig::from_args(Some(ThreadCount::new(2).unwrap()))
            .build_runtime()
            .unwrap();

        let value = rt.block_on(async { tokio::task::spawn(async { 13usize }).await.unwrap() });
        assert_eq!(value, 13);
    }

    #[test]
    fn test_runtime_config_clone() {
        let config = RuntimeConfig::from_args(Some(ThreadCount::new(4).unwrap()));
        let cloned = config.clone();

        assert_eq!(cloned.worker_threads(), config.worker_threads());
        assert_eq!(cloned.cpu_pinning, config.cpu_pinning);
    }

    #[test]
    fn test_runtime_config_debug() {
        let config = RuntimeConfig::from_args(Some(ThreadCount::new(2).unwrap()));
        let debug_str = format!("{config:?}");

        assert!(debug_str.contains("RuntimeConfig"));
        assert!(debug_str.contains("worker_threads"));
        assert!(debug_str.contains("cpu_pinning"));
    }

    #[tokio::test]
    async fn test_bind_listener_context_mentions_proxy_listener() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let err = bind_listener(
            "127.0.0.1",
            Port::try_new(addr.port()).unwrap(),
            crate::RoutingMode::PerCommand,
        )
        .await
        .unwrap_err();

        let err = format!("{err:#}");
        assert!(err.contains("Failed to bind NNTP proxy listener"));
    }

    #[tokio::test]
    async fn test_accept_loop_aborts_active_clients_on_shutdown() {
        use std::sync::Arc;
        use tokio::io::AsyncReadExt;

        let proxy = Arc::new(
            crate::NntpProxy::new_sync(
                crate::create_default_config(),
                crate::RoutingMode::PerCommand,
            )
            .unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::mpsc::channel(1);

        let accept_loop = tokio::spawn(run_accept_loop(
            proxy,
            listener,
            shutdown_rx,
            crate::RoutingMode::PerCommand,
        ));

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut greeting = Vec::new();
        let mut byte = [0; 1];
        while !greeting.ends_with(b"\n") {
            client.read_exact(&mut byte).await.unwrap();
            greeting.push(byte[0]);
        }
        assert!(greeting.starts_with(b"200") || greeting.starts_with(b"201"));

        shutdown_tx.send(()).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), accept_loop)
            .await
            .expect("accept loop should stop promptly after shutdown")
            .unwrap()
            .unwrap();

        let read_result =
            tokio::time::timeout(std::time::Duration::from_secs(3), client.read(&mut byte))
                .await
                .expect("client socket should close when active session is aborted");
        assert!(matches!(read_result, Ok(0) | Err(_)));
    }

    #[tokio::test]
    async fn test_accept_loop_aborts_all_active_clients_and_closes_listener() {
        use std::sync::Arc;
        use tokio::io::AsyncReadExt;

        let proxy = Arc::new(
            crate::NntpProxy::new_sync(
                crate::create_default_config(),
                crate::RoutingMode::PerCommand,
            )
            .unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = tokio::sync::mpsc::channel(1);

        let accept_loop = tokio::spawn(run_accept_loop(
            proxy,
            listener,
            shutdown_rx,
            crate::RoutingMode::PerCommand,
        ));

        let mut clients = Vec::new();
        for _ in 0..3 {
            let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut greeting = Vec::new();
            let mut byte = [0; 1];
            while !greeting.ends_with(b"\n") {
                client.read_exact(&mut byte).await.unwrap();
                greeting.push(byte[0]);
            }
            assert!(greeting.starts_with(b"200") || greeting.starts_with(b"201"));
            clients.push(client);
        }

        shutdown_tx.send(()).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), accept_loop)
            .await
            .expect("accept loop should stop promptly after shutdown")
            .unwrap()
            .unwrap();

        assert!(
            tokio::net::TcpStream::connect(addr).await.is_err(),
            "listener should be closed after accept-loop shutdown"
        );

        for mut client in clients {
            let mut byte = [0; 1];
            let read_result =
                tokio::time::timeout(std::time::Duration::from_secs(3), client.read(&mut byte))
                    .await
                    .expect("client socket should close when session is aborted");
            assert!(matches!(read_result, Ok(0) | Err(_)));
        }
    }

    async fn assert_ingress_error_drains_and_shuts_down(pool_shutdown: AcceptPoolShutdown) {
        use std::sync::Arc;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

        let proxy = Arc::new(
            crate::NntpProxy::new_sync(
                crate::create_default_config(),
                crate::RoutingMode::PerCommand,
            )
            .unwrap(),
        );
        assert!(
            proxy
                .connection_providers()
                .iter()
                .all(|provider| provider.max_size() > 0),
            "connection pools should start active before shutdown"
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_shutdown_tx, shutdown_rx) = tokio::sync::mpsc::channel(1);
        let (ingress_tx, ingress_rx) = tokio::sync::mpsc::unbounded_channel();

        let ingress_loop = tokio::spawn(run_ingress_loop_with_shutdown(
            Arc::clone(&proxy),
            ConnectionIngress::Test(ingress_rx),
            AcceptShutdown::Mpsc(shutdown_rx),
            crate::RoutingMode::PerCommand,
            pool_shutdown,
        ));

        let client_connect = tokio::net::TcpStream::connect(addr);
        let server_accept = listener.accept();
        let (client_res, accept_res) = tokio::join!(client_connect, server_accept);
        let mut client = client_res.unwrap();
        let (server_stream, peer_addr) = accept_res.unwrap();
        drop(listener);

        ingress_tx
            .send(Ok(Some((server_stream.into(), peer_addr, None))))
            .unwrap();

        let mut greeting = String::new();
        BufReader::new(&mut client)
            .read_line(&mut greeting)
            .await
            .unwrap();
        let status = crate::protocol::StatusCode::parse(greeting.as_bytes())
            .expect("greeting should start with an NNTP status code")
            .into_inner();
        assert!(
            status == crate::protocol::codes::POSTING_ALLOWED
                || status == crate::protocol::codes::NO_POSTING
        );

        ingress_tx
            .send(Err(anyhow::anyhow!("simulated ingress failure")))
            .unwrap();

        let err = tokio::time::timeout(std::time::Duration::from_secs(3), ingress_loop)
            .await
            .expect("ingress loop should stop promptly on fatal ingress error")
            .unwrap()
            .expect_err("fatal ingress error should be propagated after shutdown");
        assert!(format!("{err:#}").contains("simulated ingress failure"));

        let mut byte = [0; 1];
        let read_result =
            tokio::time::timeout(std::time::Duration::from_secs(3), client.read(&mut byte))
                .await
                .expect("client socket should close when active session is drained");
        assert!(matches!(read_result, Ok(0) | Err(_)));

        assert!(
            proxy
                .connection_providers()
                .iter()
                .all(|provider| provider.max_size() == 0),
            "connection pools should be shut down even when ingress exits with an error"
        );
    }

    #[tokio::test]
    async fn test_ingress_error_drains_clients_and_runs_full_shutdown() {
        assert_ingress_error_drains_and_shuts_down(AcceptPoolShutdown::FullProxy).await;
    }

    #[tokio::test]
    async fn test_ingress_error_drains_clients_and_runs_pool_shutdown() {
        assert_ingress_error_drains_and_shuts_down(AcceptPoolShutdown::PoolsOnly).await;
    }

    // Builder pattern tests

    #[test]
    fn test_runtime_config_builder_chaining() {
        let config =
            RuntimeConfig::from_args(Some(ThreadCount::new(4).unwrap())).without_cpu_pinning();

        assert_eq!(config.worker_threads(), 4);
        assert_eq!(config.cpu_pinning, CpuPinning::Disabled);
    }

    #[test]
    fn test_runtime_config_builder_multiple_calls() {
        let config = RuntimeConfig::from_args(Some(ThreadCount::new(8).unwrap()))
            .without_cpu_pinning()
            .without_cpu_pinning(); // Idempotent

        assert_eq!(config.cpu_pinning, CpuPinning::Disabled);
    }

    // Getter tests

    #[test]
    fn test_worker_threads_getter() {
        let config = RuntimeConfig::from_args(Some(ThreadCount::new(6).unwrap()));
        assert_eq!(config.worker_threads(), 6);
    }

    #[test]
    fn test_is_single_threaded_true() {
        let config = RuntimeConfig::from_args(Some(ThreadCount::new(1).unwrap()));
        assert!(config.is_single_threaded());
    }

    #[test]
    fn test_is_single_threaded_false() {
        let config = RuntimeConfig::from_args(Some(ThreadCount::new(2).unwrap()));
        assert!(!config.is_single_threaded());
    }

    #[test]
    fn test_is_single_threaded_false_for_large() {
        let config = RuntimeConfig::from_args(Some(ThreadCount::new(100).unwrap()));
        assert!(!config.is_single_threaded());
    }

    // Default implementation tests

    #[test]
    fn test_default_matches_from_args_none() {
        let default_config = RuntimeConfig::default();
        let explicit_config = RuntimeConfig::from_args(None);

        assert_eq!(
            default_config.worker_threads(),
            explicit_config.worker_threads()
        );
        assert_eq!(default_config.cpu_pinning, explicit_config.cpu_pinning);
    }

    #[test]
    fn test_default_is_single_threaded() {
        let config = RuntimeConfig::default();
        assert!(config.is_single_threaded());
    }

    #[test]
    fn test_default_has_cpu_pinning_enabled() {
        let config = RuntimeConfig::default();
        assert_eq!(config.cpu_pinning, CpuPinning::Enabled);
    }

    // Configuration combination tests

    #[test]
    fn test_config_single_threaded_with_pinning() {
        let config = RuntimeConfig::from_args(Some(ThreadCount::new(1).unwrap()));
        assert!(config.is_single_threaded());
        assert_eq!(config.cpu_pinning, CpuPinning::Enabled);
    }

    #[test]
    fn test_config_single_threaded_without_pinning() {
        let config =
            RuntimeConfig::from_args(Some(ThreadCount::new(1).unwrap())).without_cpu_pinning();
        assert!(config.is_single_threaded());
        assert_eq!(config.cpu_pinning, CpuPinning::Disabled);
    }

    #[test]
    fn test_config_multi_threaded_with_pinning() {
        let config = RuntimeConfig::from_args(Some(ThreadCount::new(4).unwrap()));
        assert!(!config.is_single_threaded());
        assert_eq!(config.cpu_pinning, CpuPinning::Enabled);
    }

    #[test]
    fn test_config_multi_threaded_without_pinning() {
        let config =
            RuntimeConfig::from_args(Some(ThreadCount::new(4).unwrap())).without_cpu_pinning();
        assert!(!config.is_single_threaded());
        assert_eq!(config.cpu_pinning, CpuPinning::Disabled);
    }

    // ========================================================================
    // Metrics Persistence Tests
    // ========================================================================

    #[test]
    fn test_resolve_stats_file_path_with_configured() {
        use std::path::PathBuf;

        let configured = PathBuf::from("/custom/path/stats.json");
        let result = resolve_stats_file_path("config.toml", Some(&configured));

        assert_eq!(result, configured);
    }

    #[test]
    fn test_resolve_stats_file_path_default() {
        let result = resolve_stats_file_path("/etc/nntp-proxy/config.toml", None);

        // Should be /etc/nntp-proxy/stats.json
        assert_eq!(result.file_name().unwrap(), "stats.json");
        assert!(result.to_string_lossy().contains("nntp-proxy"));
    }

    #[test]
    fn test_resolve_stats_file_path_bare_filename() {
        let result = resolve_stats_file_path("config.toml", None);

        // Bare filename should resolve to ./stats.json
        assert_eq!(result.file_name().unwrap(), "stats.json");
    }

    #[test]
    fn test_load_metrics_from_disk_missing_file() {
        use std::path::Path;

        let nonexistent_path = Path::new("/tmp/this-does-not-exist-12345.json");
        let result = load_metrics_from_disk(nonexistent_path, &[]);

        assert!(result.is_none(), "Missing file should return None");
    }

    #[test]
    fn test_resolve_availability_file_path_none_for_full_cache() {
        let cache = crate::config::Cache {
            store_article_bodies: true,
            ..Default::default()
        };
        assert!(resolve_availability_file_path("config.toml", Some(&cache)).is_none());
    }

    #[test]
    fn test_resolve_availability_file_path_none_without_cache_config() {
        assert!(resolve_availability_file_path("config.toml", None).is_none());
    }

    #[test]
    fn test_resolve_availability_file_path_default_for_availability_only() {
        let cache = crate::config::Cache {
            store_article_bodies: false,
            ..Default::default()
        };

        let result = resolve_availability_file_path("/etc/nntp-proxy/config.toml", Some(&cache))
            .expect("availability-only mode should resolve a path");

        assert_eq!(result.file_name().unwrap(), "availability.idx");
        assert!(result.to_string_lossy().contains("nntp-proxy"));
    }

    #[test]
    fn test_resolve_availability_file_path_with_configured() {
        let cache = crate::config::Cache {
            store_article_bodies: false,
            availability_index_path: Some(std::path::PathBuf::from(
                "/custom/path/availability.idx",
            )),
            ..Default::default()
        };

        let result = resolve_availability_file_path("config.toml", Some(&cache))
            .expect("configured path should be used");

        assert_eq!(result, cache.availability_index_path.unwrap());
    }

    #[derive(Clone, Debug)]
    pub(crate) enum ScriptedAcceptOutcome {
        Stream,
        Transient(std::io::ErrorKind),
        ResourceEmfile,
        ResourceEnfile,
        FatalInvalidInput,
        TriggerShutdownThenTransient { burst_after: usize },
    }

    impl ScriptedAcceptOutcome {
        fn is_resource_error(&self) -> bool {
            matches!(self, Self::ResourceEmfile | Self::ResourceEnfile)
        }

        fn into_io_error(self) -> std::io::Error {
            match self {
                Self::Transient(kind) => std::io::Error::new(kind, "scripted transient error"),
                Self::ResourceEmfile => {
                    #[cfg(unix)]
                    {
                        std::io::Error::from_raw_os_error(rustix::io::Errno::MFILE.raw_os_error())
                    }
                    #[cfg(not(unix))]
                    {
                        std::io::Error::new(
                            std::io::ErrorKind::OutOfMemory,
                            "scripted EMFILE resource exhaustion",
                        )
                    }
                }
                Self::ResourceEnfile => {
                    #[cfg(unix)]
                    {
                        std::io::Error::from_raw_os_error(rustix::io::Errno::NFILE.raw_os_error())
                    }
                    #[cfg(not(unix))]
                    {
                        std::io::Error::new(
                            std::io::ErrorKind::OutOfMemory,
                            "scripted ENFILE resource exhaustion",
                        )
                    }
                }
                Self::FatalInvalidInput => {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "scripted fatal error")
                }
                Self::TriggerShutdownThenTransient { .. } => {
                    std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "shutdown burst")
                }
                Self::Stream => unreachable!("stream outcome has no io error"),
            }
        }
    }

    pub(crate) struct ScriptedTcpListener {
        events: std::sync::Mutex<std::collections::VecDeque<ScriptedAcceptOutcome>>,
        preconnected: std::sync::Mutex<
            std::collections::VecDeque<(tokio::net::TcpStream, std::net::SocketAddr)>,
        >,
        shutdown: Option<Box<dyn Fn() + Send + Sync>>,
        polls: std::sync::Mutex<Vec<tokio::time::Instant>>,
        _accepted_clients: Vec<tokio::net::TcpStream>,
        shutdown_at_poll: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedTcpListener {
        pub(crate) async fn new(
            events: impl IntoIterator<Item = ScriptedAcceptOutcome>,
            shutdown: Option<Box<dyn Fn() + Send + Sync>>,
        ) -> Self {
            let events: std::collections::VecDeque<_> = events.into_iter().collect();
            let stream_count = events
                .iter()
                .filter(|event| matches!(event, ScriptedAcceptOutcome::Stream))
                .count();
            let helper = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let helper_addr = helper.local_addr().unwrap();
            let mut preconnected = std::collections::VecDeque::with_capacity(stream_count);
            let mut accepted_clients = Vec::with_capacity(stream_count);
            for _ in 0..stream_count {
                let (client, accepted) =
                    tokio::join!(tokio::net::TcpStream::connect(helper_addr), helper.accept(),);
                accepted_clients.push(client.unwrap());
                preconnected.push_back(accepted.unwrap());
            }
            Self {
                events: std::sync::Mutex::new(events),
                preconnected: std::sync::Mutex::new(preconnected),
                shutdown,
                polls: std::sync::Mutex::new(Vec::new()),
                _accepted_clients: accepted_clients,
                shutdown_at_poll: std::sync::atomic::AtomicUsize::new(usize::MAX),
            }
        }

        pub(crate) fn poll_timestamps(&self) -> Vec<tokio::time::Instant> {
            self.polls.lock().unwrap().clone()
        }

        pub(crate) fn shutdown_trigger_index(&self) -> usize {
            self.shutdown_at_poll
                .load(std::sync::atomic::Ordering::Acquire)
        }
    }

    impl TcpAcceptSource for ScriptedTcpListener {
        async fn accept(&self) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
            let next = {
                let mut guard = self.events.lock().unwrap();
                guard.pop_front()
            };
            let Some(event) = next else {
                return std::future::pending().await;
            };
            let poll_idx = {
                let mut polls = self.polls.lock().unwrap();
                polls.push(tokio::time::Instant::now());
                polls.len() - 1
            };
            match event {
                ScriptedAcceptOutcome::Stream => Ok(self
                    .preconnected
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("preconnected stream for every ScriptedAcceptOutcome::Stream")),
                ScriptedAcceptOutcome::TriggerShutdownThenTransient { burst_after } => {
                    let _ = self.shutdown_at_poll.compare_exchange(
                        usize::MAX,
                        poll_idx,
                        std::sync::atomic::Ordering::AcqRel,
                        std::sync::atomic::Ordering::Acquire,
                    );
                    if let Some(cb) = &self.shutdown {
                        cb();
                    }
                    let mut guard = self.events.lock().unwrap();
                    for _ in 0..burst_after {
                        guard.push_front(ScriptedAcceptOutcome::Transient(
                            std::io::ErrorKind::ConnectionAborted,
                        ));
                    }
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        "scripted transient with shutdown",
                    ))
                }
                err_event => Err(err_event.into_io_error()),
            }
        }
    }

    pub(crate) fn accept_event_strategy() -> impl proptest::strategy::Strategy<Value = Vec<u8>> {
        proptest::collection::vec(0u8..9, 1..16)
    }

    pub(crate) fn decode_accept_events(tags: &[u8]) -> Vec<ScriptedAcceptOutcome> {
        tags.iter()
            .map(|tag| match tag % 9 {
                0 => ScriptedAcceptOutcome::Stream,
                1 => ScriptedAcceptOutcome::Transient(std::io::ErrorKind::ConnectionAborted),
                2 => ScriptedAcceptOutcome::Transient(std::io::ErrorKind::ConnectionReset),
                3 => ScriptedAcceptOutcome::Transient(std::io::ErrorKind::ConnectionRefused),
                4 => ScriptedAcceptOutcome::Transient(std::io::ErrorKind::Interrupted),
                5 => ScriptedAcceptOutcome::Transient(std::io::ErrorKind::WouldBlock),
                6 => ScriptedAcceptOutcome::Transient(std::io::ErrorKind::TimedOut),
                7 => ScriptedAcceptOutcome::ResourceEmfile,
                _ => ScriptedAcceptOutcome::ResourceEnfile,
            })
            .collect()
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(16))]
        #[test]
        fn ingress_accept_loop_handles_transient_backoff_and_shutdown(
            tags in accept_event_strategy(),
            shutdown_during_backoff in proptest::bool::ANY,
            burst_on_shutdown in proptest::bool::ANY,
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .start_paused(true)
                .build()
                .unwrap();
            rt.block_on(async move {
                use std::sync::Arc;

                let proxy = Arc::new(
                    crate::NntpProxy::new_sync(
                        crate::create_default_config(),
                        crate::RoutingMode::PerCommand,
                    )
                    .unwrap(),
                );
                let mut events = decode_accept_events(&tags);
                let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

                if shutdown_during_backoff {
                    events.push(ScriptedAcceptOutcome::ResourceEmfile);
                    events.push(ScriptedAcceptOutcome::Stream);
                } else if burst_on_shutdown {
                    let trigger = events.len().min(3);
                    events.insert(
                        trigger,
                        ScriptedAcceptOutcome::TriggerShutdownThenTransient { burst_after: 5 },
                    );
                }

                let tx_for_cb = shutdown_tx.clone();
                let listener = Arc::new(
                    ScriptedTcpListener::new(
                        events.clone(),
                        Some(Box::new(move || {
                            let _ = tx_for_cb.send(true);
                        })),
                    )
                    .await,
                );
                let listener_obs = Arc::clone(&listener);
                let started = tokio::time::Instant::now();

                let loop_task = tokio::spawn(run_ingress_loop_with_shutdown(
                    proxy,
                    ConnectionIngress::ScriptedListener {
                        listener,
                        accept_monitor: crate::network::AcceptErrorMonitor::default(),
                    },
                    AcceptShutdown::Watch(shutdown_rx),
                    crate::RoutingMode::PerCommand,
                    AcceptPoolShutdown::PoolsOnly,
                ));

                if shutdown_during_backoff {
                    // Drive until trailing ResourceEmfile enters its 100ms backoff,
                    // then signal shutdown at +40ms mid-backoff.
                    let backoff = crate::network::ACCEPT_RETRY_BACKOFF;
                    let expected_before = tags
                        .iter()
                        .filter(|&&t| matches!(t % 9, 7 | 8))
                        .count();
                    let min_ready =
                        backoff.saturating_mul(expected_before as u32) + std::time::Duration::from_millis(40);
                    tokio::time::sleep(min_ready).await;
                    let before_shutdown_elapsed = started.elapsed();
                    let _ = shutdown_tx.send(true);
                    loop_task.await.unwrap().unwrap();
                    let finish_elapsed = started.elapsed();
                    assert!(
                        finish_elapsed < before_shutdown_elapsed + backoff,
                        "shutdown mid-backoff must exit promptly (finish={finish_elapsed:?}, before={before_shutdown_elapsed:?})"
                    );
                    assert_eq!(listener_obs.poll_timestamps().len(), tags.len() + 1);
                } else if burst_on_shutdown {
                    tokio::time::timeout(std::time::Duration::from_secs(1), loop_task)
                        .await
                        .expect("transient burst after shutdown must not stall")
                        .unwrap()
                        .unwrap();
                    let trigger_idx = listener_obs.shutdown_trigger_index();
                    assert_ne!(trigger_idx, usize::MAX);
                    assert_eq!(
                        listener_obs.poll_timestamps().len(),
                        trigger_idx + 1,
                        "biased shutdown must preempt consecutive transient accept errors immediately"
                    );
                } else {
                    let expected_backoffs = events
                        .iter()
                        .filter(|e| e.is_resource_error())
                        .count();
                    tokio::time::sleep(
                        crate::network::ACCEPT_RETRY_BACKOFF
                            .saturating_mul(expected_backoffs as u32)
                            + std::time::Duration::from_millis(20),
                    )
                    .await;
                    let polls = listener_obs.poll_timestamps();
                    assert_eq!(polls.len(), events.len());
                    for (i, event) in events.iter().enumerate().take(events.len().saturating_sub(1)) {
                        let gap = polls[i + 1].saturating_duration_since(polls[i]);
                        if event.is_resource_error() {
                            assert_eq!(gap, crate::network::ACCEPT_RETRY_BACKOFF);
                        } else if matches!(event, ScriptedAcceptOutcome::Transient(_)) {
                            assert_eq!(gap, std::time::Duration::ZERO);
                        }
                    }
                    let _ = shutdown_tx.send(true);
                    loop_task.await.unwrap().unwrap();
                }
            });
        }
    }
    #[tokio::test]
    async fn ingress_accept_loop_exits_on_fatal_accept_error() {
        use std::sync::Arc;

        let proxy = Arc::new(
            crate::NntpProxy::new_sync(
                crate::create_default_config(),
                crate::RoutingMode::PerCommand,
            )
            .unwrap(),
        );
        let (_shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let listener = Arc::new(
            ScriptedTcpListener::new([ScriptedAcceptOutcome::FatalInvalidInput], None).await,
        );
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            run_ingress_loop_with_shutdown(
                proxy,
                ConnectionIngress::ScriptedListener {
                    listener: Arc::clone(&listener),
                    accept_monitor: crate::network::AcceptErrorMonitor::default(),
                },
                AcceptShutdown::Watch(shutdown_rx),
                crate::RoutingMode::PerCommand,
                AcceptPoolShutdown::PoolsOnly,
            ),
        )
        .await
        .expect("fatal accept error must terminate accept loop promptly");
        assert!(result.is_err());
        assert_eq!(listener.poll_timestamps().len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_log_pin_result_warns_once_and_demotes_subsequent_events_to_debug() {
        use std::sync::atomic::AtomicBool;

        let failure_reported = AtomicBool::new(false);
        let warn_buffer = crate::tui::LogBuffer::new();
        let warn_subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(crate::tui::LogMakeWriter::new(warn_buffer.clone()))
            .finish();

        tracing::subscriber::with_default(warn_subscriber, || {
            log_pin_result(0, Ok(()), &failure_reported);
            log_pin_result(1, Err(rustix::io::Errno::PERM), &failure_reported);
            log_pin_result(2, Err(rustix::io::Errno::PERM), &failure_reported);
        });

        let info_entries = warn_buffer.all_lines();
        assert_eq!(
            info_entries.len(),
            1,
            "expected only the first pinning failure at info/warn level: {info_entries:?}"
        );
        assert!(info_entries[0].contains("core=1"), "{}", info_entries[0]);

        let debug_buffer = crate::tui::LogBuffer::new();
        let debug_subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(crate::tui::LogMakeWriter::new(debug_buffer.clone()))
            .finish();

        tracing::subscriber::with_default(debug_subscriber, || {
            log_pin_result(3, Ok(()), &failure_reported);
            log_pin_result(4, Err(rustix::io::Errno::PERM), &failure_reported);
        });

        let debug_entries = debug_buffer.all_lines();
        assert_eq!(debug_entries.len(), 2);
        assert!(debug_entries[0].contains("core=3"), "{}", debug_entries[0]);
        assert!(debug_entries[1].contains("core=4"), "{}", debug_entries[1]);
    }

    #[test]
    fn flush_hotlap_tokio_is_callable_without_recorder() {
        flush_hotlap_tokio();
    }
}
