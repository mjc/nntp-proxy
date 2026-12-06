//! Metrics persistence layer
//!
//! This module provides the `MetricsStore` which holds all persistable cumulative counters.
//! The store can be saved to and loaded from disk as JSON.

use anyhow::{Context, Result};
use crossbeam::utils::CachePadded;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::fs;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

use crate::io_util::atomic_replace_file;
use crate::metrics::UserActiveConnections;
use crate::metrics::types::{CommandCount, ErrorCount};
use crate::types::{BytesReceived, BytesSent, TotalConnections};

static SAVE_LOCK: Mutex<()> = Mutex::new(());

/// Per-process monotonic counter — ensures concurrent saves use distinct temp file names.
/// Two simultaneous saves will produce e.g. `stats.json.0.tmp` and `stats.json.1.tmp`,
/// so they cannot clobber each other before the final atomic rename.
static SAVE_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_RETAINED_USER_METRICS: usize = 1024;
const METRICS_COUNTER_STRIPES: usize = 32;
static NEXT_METRICS_STRIPE: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static THREAD_METRICS_STRIPE: usize =
        NEXT_METRICS_STRIPE.fetch_add(1, Ordering::Relaxed) % METRICS_COUNTER_STRIPES;
}

#[inline]
fn current_stripe() -> usize {
    THREAD_METRICS_STRIPE.with(|&stripe| stripe)
}

fn alloc_stripes<T: Default, const N: usize>() -> Box<[T; N]> {
    let mut vec = Vec::with_capacity(N);
    vec.resize_with(N, T::default);
    vec.into_boxed_slice()
        .try_into()
        .unwrap_or_else(|_| unreachable!("stripe vector length matches constant N"))
}

// ============================================================================
// Serializable Format Types
// ============================================================================

/// Version 1 of the stats file format
const STATS_FILE_VERSION: u32 = 1;

/// Top-level stats file structure (versioned for future migration)
#[derive(Debug, Serialize, Deserialize)]
struct StatsFile {
    version: u32,
    saved_at: String, // ISO 8601 timestamp
    global: PersistedGlobal,
    backends: SmallVec<[PersistedBackend; 8]>, // Stack-allocated for typical backend counts
    users: SmallVec<[PersistedUser; 4]>,       // Stack-allocated for ≤4 users
    pipeline: PersistedPipeline,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PersistedGlobal {
    total_connections: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PersistedBackend {
    name: String,
    total_commands: u64,
    bytes_sent: u64,
    bytes_received: u64,
    errors: u64,
    errors_4xx: u64,
    errors_5xx: u64,
    article_bytes_total: u64,
    article_count: u64,
    ttfb_micros_total: u64,
    ttfb_count: u64,
    send_micros_total: u64,
    recv_micros_total: u64,
    connection_failures: u64,
    // Future v2 (retention tracking PR):
    //   oldest_served_article_age_secs, newest_missing_article_age_secs,
    //   retention_sample_count (for confidence interval calculation)
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PersistedUser {
    username: String,
    total_connections: u64,
    bytes_sent: u64,
    bytes_received: u64,
    total_commands: u64,
    errors: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct PersistedPipeline {
    batches: u64,
    commands: u64,
    requests_queued: u64,
    requests_completed: u64,
}

// ============================================================================
// BackendStore - Persistable per-backend atomics
// ============================================================================

#[derive(Debug, Default)]
struct BackendCounterStripe {
    total_commands: AtomicU64,
    bytes_sent: AtomicU64,
    bytes_received: AtomicU64,
    errors: AtomicU64,
    errors_4xx: AtomicU64,
    errors_5xx: AtomicU64,
    article_bytes_total: AtomicU64,
    article_count: AtomicU64,
    ttfb_micros_total: AtomicU64,
    ttfb_count: AtomicU64,
    send_micros_total: AtomicU64,
    recv_micros_total: AtomicU64,
    connection_failures: AtomicU64,
}

impl BackendCounterStripe {
    fn clear(&self) {
        self.total_commands.store(0, Ordering::Relaxed);
        self.bytes_sent.store(0, Ordering::Relaxed);
        self.bytes_received.store(0, Ordering::Relaxed);
        self.errors.store(0, Ordering::Relaxed);
        self.errors_4xx.store(0, Ordering::Relaxed);
        self.errors_5xx.store(0, Ordering::Relaxed);
        self.article_bytes_total.store(0, Ordering::Relaxed);
        self.article_count.store(0, Ordering::Relaxed);
        self.ttfb_micros_total.store(0, Ordering::Relaxed);
        self.ttfb_count.store(0, Ordering::Relaxed);
        self.send_micros_total.store(0, Ordering::Relaxed);
        self.recv_micros_total.store(0, Ordering::Relaxed);
        self.connection_failures.store(0, Ordering::Relaxed);
    }
}

/// Persistable backend metrics storage (striped atomic counters)
///
/// This struct contains only cumulative counters that should survive restarts.
/// Live gauges (`active_connections`, `health_status`) are kept separately on `BackendMetrics`.
#[derive(Debug)]
pub struct BackendStore {
    stripes: Box<[CachePadded<BackendCounterStripe>; METRICS_COUNTER_STRIPES]>,
}

impl Default for BackendStore {
    fn default() -> Self {
        Self {
            stripes: alloc_stripes(),
        }
    }
}

impl BackendStore {
    #[inline]
    fn current(&self) -> &BackendCounterStripe {
        &self.stripes[current_stripe()]
    }

    #[inline]
    fn sum_field(&self, field: impl Fn(&BackendCounterStripe) -> &AtomicU64) -> u64 {
        self.stripes
            .iter()
            .map(|stripe| field(stripe).load(Ordering::Relaxed))
            .fold(0u64, u64::wrapping_add)
    }

    #[inline]
    pub fn record_command(&self) {
        self.record_commands(1);
    }

    #[inline]
    pub fn record_commands(&self, count: u64) {
        if count > 0 {
            self.current()
                .total_commands
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_bytes_sent(&self, bytes: u64) {
        if bytes > 0 {
            self.current()
                .bytes_sent
                .fetch_add(bytes, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_bytes_received(&self, bytes: u64) {
        if bytes > 0 {
            self.current()
                .bytes_received
                .fetch_add(bytes, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_transfer_bytes(&self, sent: u64, received: u64) {
        if sent == 0 && received == 0 {
            return;
        }
        let stripe = self.current();
        if sent > 0 {
            stripe.bytes_sent.fetch_add(sent, Ordering::Relaxed);
        }
        if received > 0 {
            stripe.bytes_received.fetch_add(received, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_command_execution(&self, sent: u64, received: u64) {
        let stripe = self.current();
        stripe.total_commands.fetch_add(1, Ordering::Relaxed);
        if sent > 0 {
            stripe.bytes_sent.fetch_add(sent, Ordering::Relaxed);
        }
        if received > 0 {
            stripe.bytes_received.fetch_add(received, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_article(&self, bytes: u64) {
        self.record_articles(1, bytes);
    }

    #[inline]
    pub fn record_articles(&self, count: u64, total_bytes: u64) {
        if count == 0 && total_bytes == 0 {
            return;
        }
        let stripe = self.current();
        if total_bytes > 0 {
            stripe
                .article_bytes_total
                .fetch_add(total_bytes, Ordering::Relaxed);
        }
        if count > 0 {
            stripe.article_count.fetch_add(count, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_ttfb_micros(&self, micros: u64) {
        let stripe = self.current();
        stripe
            .ttfb_micros_total
            .fetch_add(micros, Ordering::Relaxed);
        stripe.ttfb_count.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_send_recv_micros(&self, send_micros: u64, recv_micros: u64) {
        let stripe = self.current();
        stripe
            .send_micros_total
            .fetch_add(send_micros, Ordering::Relaxed);
        stripe
            .recv_micros_total
            .fetch_add(recv_micros, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_timing(&self, ttfb_micros: u64, send_micros: u64, recv_micros: u64) {
        let stripe = self.current();
        stripe
            .ttfb_micros_total
            .fetch_add(ttfb_micros, Ordering::Relaxed);
        stripe.ttfb_count.fetch_add(1, Ordering::Relaxed);
        stripe
            .send_micros_total
            .fetch_add(send_micros, Ordering::Relaxed);
        stripe
            .recv_micros_total
            .fetch_add(recv_micros, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_error(&self) {
        self.current().errors.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_error_4xx(&self) {
        self.record_errors_4xx(1);
    }

    #[inline]
    pub fn record_errors_4xx(&self, count: u64) {
        if count == 0 {
            return;
        }
        let stripe = self.current();
        stripe.errors_4xx.fetch_add(count, Ordering::Relaxed);
        stripe.errors.fetch_add(count, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_error_5xx(&self) {
        self.record_errors_5xx(1);
    }

    #[inline]
    pub fn record_errors_5xx(&self, count: u64) {
        if count == 0 {
            return;
        }
        let stripe = self.current();
        stripe.errors_5xx.fetch_add(count, Ordering::Relaxed);
        stripe.errors.fetch_add(count, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_connection_failure(&self) {
        self.current()
            .connection_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    #[must_use]
    pub fn total_commands(&self) -> u64 {
        self.sum_field(|s| &s.total_commands)
    }

    #[must_use]
    pub fn bytes_sent(&self) -> u64 {
        self.sum_field(|s| &s.bytes_sent)
    }

    #[must_use]
    pub fn bytes_received(&self) -> u64 {
        self.sum_field(|s| &s.bytes_received)
    }

    #[must_use]
    pub fn errors(&self) -> u64 {
        self.sum_field(|s| &s.errors)
    }

    #[must_use]
    pub fn errors_4xx(&self) -> u64 {
        self.sum_field(|s| &s.errors_4xx)
    }

    #[must_use]
    pub fn errors_5xx(&self) -> u64 {
        self.sum_field(|s| &s.errors_5xx)
    }

    #[must_use]
    pub fn article_bytes_total(&self) -> u64 {
        self.sum_field(|s| &s.article_bytes_total)
    }

    #[must_use]
    pub fn article_count(&self) -> u64 {
        self.sum_field(|s| &s.article_count)
    }

    #[must_use]
    pub fn ttfb_micros_total(&self) -> u64 {
        self.sum_field(|s| &s.ttfb_micros_total)
    }

    #[must_use]
    pub fn ttfb_count(&self) -> u64 {
        self.sum_field(|s| &s.ttfb_count)
    }

    #[must_use]
    pub fn send_micros_total(&self) -> u64 {
        self.sum_field(|s| &s.send_micros_total)
    }

    #[must_use]
    pub fn recv_micros_total(&self) -> u64 {
        self.sum_field(|s| &s.recv_micros_total)
    }

    #[must_use]
    pub fn connection_failures(&self) -> u64 {
        self.sum_field(|s| &s.connection_failures)
    }

    /// Convert to serializable format (reads atomics with Relaxed ordering)
    pub(crate) fn to_persisted(&self, name: &str) -> PersistedBackend {
        PersistedBackend {
            name: name.to_string(),
            total_commands: self.total_commands(),
            bytes_sent: self.bytes_sent(),
            bytes_received: self.bytes_received(),
            errors: self.errors(),
            errors_4xx: self.errors_4xx(),
            errors_5xx: self.errors_5xx(),
            article_bytes_total: self.article_bytes_total(),
            article_count: self.article_count(),
            ttfb_micros_total: self.ttfb_micros_total(),
            ttfb_count: self.ttfb_count(),
            send_micros_total: self.send_micros_total(),
            recv_micros_total: self.recv_micros_total(),
            connection_failures: self.connection_failures(),
        }
    }

    /// Restore from serializable format (writes atomics with Relaxed ordering)
    pub(crate) fn restore_from(&self, persisted: &PersistedBackend) {
        let primary = &self.stripes[0];
        primary
            .total_commands
            .store(persisted.total_commands, Ordering::Relaxed);
        primary
            .bytes_sent
            .store(persisted.bytes_sent, Ordering::Relaxed);
        primary
            .bytes_received
            .store(persisted.bytes_received, Ordering::Relaxed);
        primary.errors.store(persisted.errors, Ordering::Relaxed);
        primary
            .errors_4xx
            .store(persisted.errors_4xx, Ordering::Relaxed);
        primary
            .errors_5xx
            .store(persisted.errors_5xx, Ordering::Relaxed);
        primary
            .article_bytes_total
            .store(persisted.article_bytes_total, Ordering::Relaxed);
        primary
            .article_count
            .store(persisted.article_count, Ordering::Relaxed);
        primary
            .ttfb_micros_total
            .store(persisted.ttfb_micros_total, Ordering::Relaxed);
        primary
            .ttfb_count
            .store(persisted.ttfb_count, Ordering::Relaxed);
        primary
            .send_micros_total
            .store(persisted.send_micros_total, Ordering::Relaxed);
        primary
            .recv_micros_total
            .store(persisted.recv_micros_total, Ordering::Relaxed);
        primary
            .connection_failures
            .store(persisted.connection_failures, Ordering::Relaxed);

        for stripe in &self.stripes[1..] {
            stripe.clear();
        }
    }
}

// ============================================================================
// MetricsStore - Persistable metrics storage
// ============================================================================

#[derive(Debug, Default)]
struct PipelineCounterStripe {
    batches: AtomicU64,
    commands: AtomicU64,
    requests_queued: AtomicU64,
    requests_completed: AtomicU64,
}

impl PipelineCounterStripe {
    fn clear(&self) {
        self.batches.store(0, Ordering::Relaxed);
        self.commands.store(0, Ordering::Relaxed);
        self.requests_queued.store(0, Ordering::Relaxed);
        self.requests_completed.store(0, Ordering::Relaxed);
    }
}

/// Persistable metrics storage
///
/// This struct holds all cumulative counters that should survive restarts.
/// It can be serialized to JSON and restored on startup.
#[derive(Debug)]
pub struct MetricsStore {
    pub total_connections: AtomicU64,
    pub backend_stores: Vec<BackendStore>,
    /// User metrics (keyed by username) - uses `DashMap` for concurrent access
    pub user_metrics: dashmap::DashMap<String, Arc<UserMetrics>>,
    pipeline_stripes: Box<[CachePadded<PipelineCounterStripe>; METRICS_COUNTER_STRIPES]>,
}

#[derive(Debug, Default)]
struct UserCounterStripe {
    bytes_sent: AtomicU64,
    bytes_received: AtomicU64,
    total_commands: AtomicU64,
    errors: AtomicU64,
}

impl UserCounterStripe {
    fn clear(&self) {
        self.bytes_sent.store(0, Ordering::Relaxed);
        self.bytes_received.store(0, Ordering::Relaxed);
        self.total_commands.store(0, Ordering::Relaxed);
        self.errors.store(0, Ordering::Relaxed);
    }
}

/// User metrics (internal storage)
///
/// Counters are striped and atomic so steady-state updates only need a shared
/// `DashMap::get` read lock and touch a thread-local cache line.
#[derive(Debug)]
pub struct UserMetrics {
    pub username: String,
    pub active_connections: AtomicUsize, // Not persisted (live gauge)
    pub total_connections: AtomicU64,
    stripes: Box<[CachePadded<UserCounterStripe>; METRICS_COUNTER_STRIPES]>,
}

impl Default for UserMetrics {
    fn default() -> Self {
        Self::new(String::new())
    }
}

impl UserMetrics {
    #[must_use]
    pub fn new(username: String) -> Self {
        Self {
            username,
            active_connections: AtomicUsize::new(0),
            total_connections: AtomicU64::new(0),
            stripes: alloc_stripes(),
        }
    }

    #[inline]
    fn current(&self) -> &UserCounterStripe {
        &self.stripes[current_stripe()]
    }

    #[inline]
    fn sum_field(&self, field: impl Fn(&UserCounterStripe) -> &AtomicU64) -> u64 {
        self.stripes
            .iter()
            .map(|stripe| field(stripe).load(Ordering::Relaxed))
            .fold(0u64, u64::wrapping_add)
    }

    #[inline]
    pub fn record_connection_opened(&self) {
        self.active_connections.fetch_add(1, Ordering::Relaxed);
        self.total_connections.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_connection_closed(&self) {
        let _ =
            self.active_connections
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                    current.checked_sub(1)
                });
    }

    #[inline]
    pub fn record_bytes_sent(&self, bytes: u64) {
        if bytes > 0 {
            self.current()
                .bytes_sent
                .fetch_add(bytes, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_bytes_received(&self, bytes: u64) {
        if bytes > 0 {
            self.current()
                .bytes_received
                .fetch_add(bytes, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_bytes_transferred(&self, sent: u64, received: u64) {
        if sent == 0 && received == 0 {
            return;
        }
        let stripe = self.current();
        if sent > 0 {
            stripe.bytes_sent.fetch_add(sent, Ordering::Relaxed);
        }
        if received > 0 {
            stripe.bytes_received.fetch_add(received, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_command(&self) {
        self.record_commands(1);
    }

    #[inline]
    pub fn record_commands(&self, count: u64) {
        if count > 0 {
            self.current()
                .total_commands
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_error(&self) {
        self.current().errors.fetch_add(1, Ordering::Relaxed);
    }

    #[must_use]
    pub fn bytes_sent(&self) -> u64 {
        self.sum_field(|s| &s.bytes_sent)
    }

    #[must_use]
    pub fn bytes_received(&self) -> u64 {
        self.sum_field(|s| &s.bytes_received)
    }

    #[must_use]
    pub fn total_commands(&self) -> u64 {
        self.sum_field(|s| &s.total_commands)
    }

    #[must_use]
    pub fn errors(&self) -> u64 {
        self.sum_field(|s| &s.errors)
    }

    /// Convert to `UserStats` for snapshot (used by collector)
    pub(crate) fn to_user_stats(&self) -> crate::metrics::UserStats {
        use crate::types::BytesPerSecondRate;
        crate::metrics::UserStats {
            username: self.username.clone(),
            active_connections: UserActiveConnections::new(
                self.active_connections.load(Ordering::Relaxed),
            ),
            total_connections: TotalConnections::new(
                self.total_connections.load(Ordering::Relaxed),
            ),
            bytes_sent: BytesSent::new(self.bytes_sent()),
            bytes_received: BytesReceived::new(self.bytes_received()),
            total_commands: CommandCount::new(self.total_commands()),
            errors: ErrorCount::new(self.errors()),
            bytes_sent_per_sec: BytesPerSecondRate::ZERO,
            bytes_received_per_sec: BytesPerSecondRate::ZERO,
        }
    }

    fn to_persisted(&self) -> PersistedUser {
        PersistedUser {
            username: self.username.clone(),
            total_connections: self.total_connections.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent(),
            bytes_received: self.bytes_received(),
            total_commands: self.total_commands(),
            errors: self.errors(),
        }
    }

    fn restore_from(&self, persisted: &PersistedUser) {
        self.total_connections
            .store(persisted.total_connections, Ordering::Relaxed);
        let primary = &self.stripes[0];
        primary
            .bytes_sent
            .store(persisted.bytes_sent, Ordering::Relaxed);
        primary
            .bytes_received
            .store(persisted.bytes_received, Ordering::Relaxed);
        primary
            .total_commands
            .store(persisted.total_commands, Ordering::Relaxed);
        primary.errors.store(persisted.errors, Ordering::Relaxed);
        for stripe in &self.stripes[1..] {
            stripe.clear();
        }
        // active_connections intentionally not restored (live gauge)
    }

    #[inline]
    fn total_bytes(&self) -> u64 {
        self.bytes_sent().saturating_add(self.bytes_received())
    }
}

impl MetricsStore {
    /// Create fresh store with N backends
    #[must_use]
    pub fn new(num_backends: usize) -> Self {
        Self {
            total_connections: AtomicU64::new(0),
            backend_stores: (0..num_backends).map(|_| BackendStore::default()).collect(),
            user_metrics: dashmap::DashMap::new(),
            pipeline_stripes: alloc_stripes(),
        }
    }

    #[inline]
    fn current_pipeline(&self) -> &PipelineCounterStripe {
        &self.pipeline_stripes[current_stripe()]
    }

    #[inline]
    fn sum_pipeline_field(&self, field: impl Fn(&PipelineCounterStripe) -> &AtomicU64) -> u64 {
        self.pipeline_stripes
            .iter()
            .map(|stripe| field(stripe).load(Ordering::Relaxed))
            .fold(0u64, u64::wrapping_add)
    }

    #[inline]
    pub fn record_pipeline_batch(&self, batch_size: u64) {
        let stripe = self.current_pipeline();
        stripe.batches.fetch_add(1, Ordering::Relaxed);
        stripe.commands.fetch_add(batch_size, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_pipeline_enqueue(&self) {
        self.current_pipeline()
            .requests_queued
            .fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_pipeline_complete(&self) {
        self.current_pipeline()
            .requests_completed
            .fetch_add(1, Ordering::Relaxed);
    }

    #[must_use]
    pub fn pipeline_batches(&self) -> u64 {
        self.sum_pipeline_field(|s| &s.batches)
    }

    #[must_use]
    pub fn pipeline_commands(&self) -> u64 {
        self.sum_pipeline_field(|s| &s.commands)
    }

    #[must_use]
    pub fn pipeline_requests_queued(&self) -> u64 {
        self.sum_pipeline_field(|s| &s.requests_queued)
    }

    #[must_use]
    pub fn pipeline_requests_completed(&self) -> u64 {
        self.sum_pipeline_field(|s| &s.requests_completed)
    }

    fn restore_pipeline_from(&self, persisted: &PersistedPipeline) {
        let primary = &self.pipeline_stripes[0];
        primary.batches.store(persisted.batches, Ordering::Relaxed);
        primary
            .commands
            .store(persisted.commands, Ordering::Relaxed);
        primary
            .requests_queued
            .store(persisted.requests_queued, Ordering::Relaxed);
        primary
            .requests_completed
            .store(persisted.requests_completed, Ordering::Relaxed);
        for stripe in &self.pipeline_stripes[1..] {
            stripe.clear();
        }
    }

    /// Load from persisted file, mapping backends by server name
    ///
    /// Returns Ok(None) if file doesn't exist or is corrupt (logs warning, starts fresh).
    /// Returns Ok(Some(store)) on successful load.
    ///
    /// # Errors
    /// Returns any filesystem error while reading `path` other than a missing file.
    pub fn load(path: &Path, server_names: &[String]) -> Result<Option<Self>> {
        // File doesn't exist - start fresh
        if !path.exists() {
            tracing::info!("No stats file found at {:?}, starting fresh", path);
            return Ok(None);
        }

        // Read file
        let content = fs::read_to_string(path).context("Failed to read stats file")?;

        // Parse JSON
        let stats_file: StatsFile = match serde_json::from_str(&content) {
            Ok(file) => file,
            Err(e) => {
                tracing::warn!("Corrupt stats file at {:?} ({}), starting fresh", path, e);
                return Ok(None);
            }
        };

        // Check version
        if stats_file.version != STATS_FILE_VERSION {
            tracing::warn!(
                "Unknown stats format version {} (expected {}), starting fresh",
                stats_file.version,
                STATS_FILE_VERSION
            );
            return Ok(None);
        }

        // Create store with current backend count
        let store = Self::new(server_names.len());

        // Restore global counters
        store
            .total_connections
            .store(stats_file.global.total_connections, Ordering::Relaxed);

        // Restore pipeline stats
        store.restore_pipeline_from(&stats_file.pipeline);

        // Restore backend stats by matching names
        for persisted_backend in &stats_file.backends {
            if let Some(index) = server_names
                .iter()
                .position(|name| name == &persisted_backend.name)
            {
                store.backend_stores[index].restore_from(persisted_backend);
                tracing::debug!(
                    "Restored backend stats for '{}' at index {}",
                    persisted_backend.name,
                    index
                );
            } else {
                tracing::debug!(
                    "Skipping backend '{}' (not in current config)",
                    persisted_backend.name
                );
            }
        }

        // Restore user stats
        for persisted_user in &stats_file.users {
            let user = Arc::new(UserMetrics::new(persisted_user.username.clone()));
            user.restore_from(persisted_user);
            store
                .user_metrics
                .insert(persisted_user.username.clone(), user);
        }

        let pruned_users = store.prune_user_metrics();
        if pruned_users > 0 {
            tracing::warn!(
                pruned_users,
                retained_users = store.user_metrics.len(),
                limit = MAX_RETAINED_USER_METRICS,
                "Pruned persisted user metrics to cap memory usage"
            );
        }

        tracing::info!(
            "Loaded stats from {:?} (saved at {})",
            path,
            stats_file.saved_at
        );
        Ok(Some(store))
    }

    /// Save to file atomically (tmp + rename)
    ///
    /// # Errors
    /// Returns any serialization, filesystem, or atomic-rename error while
    /// persisting the metrics store to disk.
    pub fn save(&self, path: &Path, server_names: &[String]) -> Result<()> {
        let _save_guard = SAVE_LOCK
            .lock()
            .map_err(|_| anyhow::anyhow!("metrics save lock poisoned"))?;

        // Build backends list with bounds-safe indexing
        let backends = server_names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                self.backend_stores
                    .get(i)
                    .with_context(|| {
                        format!(
                            "Backend store index {} out of bounds (stores: {}, names: {})",
                            i,
                            self.backend_stores.len(),
                            server_names.len()
                        )
                    })
                    .map(|store| store.to_persisted(name))
            })
            .collect::<Result<Vec<_>>>()?
            .into();

        // Create StatsFile
        let saved_at = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .context("Failed to format stats timestamp")?;
        let stats_file = StatsFile {
            version: STATS_FILE_VERSION,
            saved_at,
            global: PersistedGlobal {
                total_connections: self.total_connections.load(Ordering::Relaxed),
            },
            backends,
            users: self
                .user_metrics
                .iter()
                .map(|entry| entry.value().to_persisted())
                .collect(),
            pipeline: PersistedPipeline {
                batches: self.pipeline_batches(),
                commands: self.pipeline_commands(),
                requests_queued: self.pipeline_requests_queued(),
                requests_completed: self.pipeline_requests_completed(),
            },
        };

        // Serialize to JSON
        let json =
            serde_json::to_string_pretty(&stats_file).context("Failed to serialize stats")?;

        // Write to a unique temp file to avoid racing with concurrent saves or shutdown saves.
        // Each call gets a distinct name (stats.json.N.tmp) so concurrent calls don't clobber
        // each other's in-progress write before atomically renaming to the final path.
        let seq = SAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_filename = format!(
            "{}.{}.tmp",
            path.file_name().unwrap_or_default().to_string_lossy(),
            seq
        );
        let tmp_path = path.with_file_name(tmp_filename);
        fs::write(&tmp_path, json)
            .with_context(|| format!("Failed to write stats to {}", tmp_path.display()))?;

        if let Err(e) = atomic_replace_file(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(e);
        }

        tracing::debug!("Saved stats to {}", path.display());
        Ok(())
    }

    #[must_use]
    pub fn prune_user_metrics(&self) -> usize {
        self.prune_user_metrics_to(MAX_RETAINED_USER_METRICS)
    }

    fn prune_user_metrics_to(&self, limit: usize) -> usize {
        if limit == 0 {
            let keys = self
                .user_metrics
                .iter()
                .map(|entry| entry.key().clone())
                .collect::<Vec<_>>();
            let mut removed = 0;
            for username in keys {
                if self
                    .user_metrics
                    .remove_if(&username, |_, user| {
                        user.active_connections.load(Ordering::Relaxed) == 0
                    })
                    .is_some()
                {
                    removed += 1;
                }
            }
            return removed;
        }

        let len = self.user_metrics.len();
        if len <= limit {
            return 0;
        }

        let mut ranked = self
            .user_metrics
            .iter()
            .map(|entry| {
                let user = entry.value();
                (
                    entry.key().clone(),
                    user.active_connections.load(Ordering::Relaxed) > 0,
                    user.total_bytes(),
                    user.total_connections.load(Ordering::Relaxed),
                    user.total_commands(),
                    user.errors(),
                )
            })
            .collect::<Vec<_>>();

        ranked.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| b.3.cmp(&a.3))
                .then_with(|| b.4.cmp(&a.4))
                .then_with(|| b.5.cmp(&a.5))
                .then_with(|| a.0.cmp(&b.0))
        });

        let active_count = ranked.iter().take_while(|entry| entry.1).count();
        let keep_count = limit.max(active_count);
        let to_remove = ranked
            .into_iter()
            .skip(keep_count)
            .map(|(username, _, _, _, _, _)| username)
            .collect::<Vec<_>>();
        let mut removed = 0;

        for username in to_remove {
            if self
                .user_metrics
                .remove_if(&username, |_, user| {
                    user.active_connections.load(Ordering::Relaxed) == 0
                })
                .is_some()
            {
                removed += 1;
            }
        }

        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use tempfile::TempDir;

    #[test]
    fn test_backend_store_roundtrip() {
        let store = BackendStore::default();

        // Set some values
        store.record_commands(100);
        store.record_bytes_sent(50000);
        for _ in 0..5 {
            store.record_error();
        }

        // Convert to persisted
        let persisted = store.to_persisted("test-backend");
        assert_eq!(persisted.name, "test-backend");
        assert_eq!(persisted.total_commands, 100);
        assert_eq!(persisted.bytes_sent, 50000);
        assert_eq!(persisted.errors, 5);

        // Restore to new store
        let new_store = BackendStore::default();
        new_store.restore_from(&persisted);
        assert_eq!(new_store.total_commands(), 100);
        assert_eq!(new_store.bytes_sent(), 50000);
        assert_eq!(new_store.errors(), 5);
    }

    #[test]
    fn test_user_metrics_roundtrip() {
        let user = UserMetrics::new("alice".to_string());
        user.total_connections.store(10, Ordering::Relaxed);
        user.record_bytes_sent(1000);
        user.active_connections.store(5, Ordering::Relaxed); // Live gauge, should not be persisted

        let persisted = user.to_persisted();
        assert_eq!(persisted.username, "alice");
        assert_eq!(persisted.total_connections, 10);
        assert_eq!(persisted.bytes_sent, 1000);

        // Restore
        let new_user = UserMetrics::new("alice".to_string());
        new_user.restore_from(&persisted);
        assert_eq!(new_user.total_connections.load(Ordering::Relaxed), 10);
        assert_eq!(new_user.bytes_sent(), 1000);
        assert_eq!(new_user.active_connections.load(Ordering::Relaxed), 0); // Not restored
    }

    #[test]
    fn test_user_metrics_record_helpers_use_typed_fields() {
        let user = UserMetrics::new("typed".to_string());

        user.record_connection_opened();
        user.record_bytes_sent(150);
        user.record_bytes_received(250);
        user.record_command();
        user.record_error();
        user.record_connection_closed();

        assert_eq!(user.active_connections.load(Ordering::Relaxed), 0);
        assert_eq!(user.total_connections.load(Ordering::Relaxed), 1);
        assert_eq!(user.bytes_sent(), 150);
        assert_eq!(user.bytes_received(), 250);
        assert_eq!(user.total_commands(), 1);
        assert_eq!(user.errors(), 1);
    }

    #[test]
    fn test_metrics_store_save_load_roundtrip() {
        let temp_dir = TempDir::new().unwrap();
        let stats_path = temp_dir.path().join("stats.json");
        let server_names = vec!["backend1".to_string(), "backend2".to_string()];

        // Create and populate store
        let store = MetricsStore::new(2);
        store.total_connections.store(42, Ordering::Relaxed);
        store.backend_stores[0].record_commands(100);
        store.backend_stores[1].record_commands(200);
        for _ in 0..10 {
            store.record_pipeline_batch(2);
        }

        let user = UserMetrics::new("bob".to_string());
        user.total_connections.store(5, Ordering::Relaxed);
        store.user_metrics.insert("bob".to_string(), Arc::new(user));

        // Save
        store.save(&stats_path, &server_names).unwrap();

        // Load
        let loaded = MetricsStore::load(&stats_path, &server_names)
            .unwrap()
            .expect("Should load");

        // Verify
        assert_eq!(loaded.total_connections.load(Ordering::Relaxed), 42);
        assert_eq!(loaded.backend_stores[0].total_commands(), 100);
        assert_eq!(loaded.backend_stores[1].total_commands(), 200);
        assert_eq!(loaded.pipeline_batches(), 10);
        assert_eq!(loaded.pipeline_commands(), 20);

        let bob = loaded.user_metrics.get("bob").unwrap();
        assert_eq!(bob.total_connections.load(Ordering::Relaxed), 5);
        drop(bob);
    }

    #[test]
    fn test_prune_user_metrics_to_keeps_most_active_and_heaviest_users() {
        let store = MetricsStore::new(1);

        let active = UserMetrics::new("active".to_string());
        active.active_connections.store(1, Ordering::Relaxed);
        active.record_bytes_sent(1);
        store
            .user_metrics
            .insert("active".to_string(), Arc::new(active));

        let heavy = UserMetrics::new("heavy".to_string());
        heavy.record_bytes_sent(10_000);
        store
            .user_metrics
            .insert("heavy".to_string(), Arc::new(heavy));

        let medium = UserMetrics::new("medium".to_string());
        medium.record_bytes_sent(5_000);
        store
            .user_metrics
            .insert("medium".to_string(), Arc::new(medium));

        let light = UserMetrics::new("light".to_string());
        light.record_bytes_sent(100);
        store
            .user_metrics
            .insert("light".to_string(), Arc::new(light));

        let removed = store.prune_user_metrics_to(2);

        assert_eq!(removed, 2);
        assert!(store.user_metrics.contains_key("active"));
        assert!(store.user_metrics.contains_key("heavy"));
        assert!(!store.user_metrics.contains_key("medium"));
        assert!(!store.user_metrics.contains_key("light"));

        // limit == 0 still preserves users with live active_connections.
        let removed_zero = store.prune_user_metrics_to(0);
        assert_eq!(removed_zero, 1);
        assert!(store.user_metrics.contains_key("active"));
        assert!(!store.user_metrics.contains_key("heavy"));
    }

    #[test]
    fn test_metrics_store_load_prunes_excess_users() {
        let temp_dir = TempDir::new().unwrap();
        let stats_path = temp_dir.path().join("stats.json");
        let server_names = vec!["backend1".to_string()];
        let store = MetricsStore::new(1);

        for i in 0..(MAX_RETAINED_USER_METRICS + 16) {
            let user = UserMetrics::new(format!("user-{i:04}"));
            user.record_bytes_sent(i as u64);
            store
                .user_metrics
                .insert(user.username.clone(), Arc::new(user));
        }

        store.save(&stats_path, &server_names).unwrap();

        let loaded = MetricsStore::load(&stats_path, &server_names)
            .unwrap()
            .expect("Should load");

        assert_eq!(loaded.user_metrics.len(), MAX_RETAINED_USER_METRICS);
        assert!(
            loaded
                .user_metrics
                .contains_key(&format!("user-{:04}", MAX_RETAINED_USER_METRICS + 15))
        );
        assert!(!loaded.user_metrics.contains_key("user-0000"));
    }

    #[test]
    fn test_metrics_store_concurrent_saves_leave_valid_file() {
        let temp_dir = TempDir::new().unwrap();
        let stats_path = temp_dir.path().join("stats.json");
        let server_names = vec!["backend1".to_string()];

        let handles = (0..8)
            .map(|value| {
                let path = stats_path.clone();
                let names = server_names.clone();

                std::thread::spawn(move || {
                    let store = MetricsStore::new(1);
                    store.total_connections.store(value, Ordering::Relaxed);
                    store.save(&path, &names).unwrap();
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            handle.join().unwrap();
        }

        let loaded = MetricsStore::load(&stats_path, &server_names)
            .unwrap()
            .unwrap();
        assert!(loaded.total_connections.load(Ordering::Relaxed) < 8);

        let tmp_files = std::fs::read_dir(temp_dir.path())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count();
        assert_eq!(tmp_files, 0);
    }

    #[test]
    fn test_metrics_store_backend_name_mapping() {
        let temp_dir = TempDir::new().unwrap();
        let stats_path = temp_dir.path().join("stats.json");

        // Original config: backend1, backend2, backend3
        let orig_names = vec![
            "backend1".to_string(),
            "backend2".to_string(),
            "backend3".to_string(),
        ];
        let store = MetricsStore::new(3);
        store.backend_stores[0].record_commands(100);
        store.backend_stores[1].record_commands(200);
        store.backend_stores[2].record_commands(300);
        store.save(&stats_path, &orig_names).unwrap();

        // New config: backend3, backend1 (backend2 removed, reordered)
        let new_names = vec!["backend3".to_string(), "backend1".to_string()];
        let loaded = MetricsStore::load(&stats_path, &new_names)
            .unwrap()
            .expect("Should load");

        // backend3 is now at index 0 (was index 2)
        assert_eq!(loaded.backend_stores[0].total_commands(), 300);
        // backend1 is now at index 1 (was index 0)
        assert_eq!(loaded.backend_stores[1].total_commands(), 100);
    }

    #[test]
    fn test_metrics_store_missing_file_returns_none() {
        let temp_dir = TempDir::new().unwrap();
        let stats_path = temp_dir.path().join("nonexistent.json");
        let server_names = vec!["backend1".to_string()];

        let result = MetricsStore::load(&stats_path, &server_names).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_metrics_store_corrupt_file_returns_none() {
        let temp_dir = TempDir::new().unwrap();
        let stats_path = temp_dir.path().join("corrupt.json");

        // Write invalid JSON
        fs::write(&stats_path, "{ not valid json }").unwrap();

        let server_names = vec!["backend1".to_string()];
        let result = MetricsStore::load(&stats_path, &server_names).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_metrics_store_backend_mismatch() {
        let temp_dir = TempDir::new().unwrap();
        let stats_path = temp_dir.path().join("stats.json");

        // Save with backend1, backend2
        let orig_names = vec!["backend1".to_string(), "backend2".to_string()];
        let store = MetricsStore::new(2);
        store.backend_stores[0].record_commands(100);
        store.backend_stores[1].record_commands(200);
        store.save(&stats_path, &orig_names).unwrap();

        // Load with completely different backends
        let new_names = vec!["backend3".to_string(), "backend4".to_string()];
        let loaded = MetricsStore::load(&stats_path, &new_names)
            .unwrap()
            .expect("Should load");

        // New backends should have zero stats (no name match)
        assert_eq!(loaded.backend_stores[0].total_commands(), 0);
        assert_eq!(loaded.backend_stores[1].total_commands(), 0);
    }

    #[test]
    fn test_metrics_store_save_with_too_many_names() {
        let temp_dir = TempDir::new().unwrap();
        let stats_path = temp_dir.path().join("stats.json");

        // Store with 1 backend, but 2 names supplied
        let store = MetricsStore::new(1);
        let server_names = vec!["backend1".to_string(), "backend2".to_string()];

        // save() returns Err when server_names.len() > backend_stores.len()
        let result = store.save(&stats_path, &server_names);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("out of bounds"), "error was: {err}");
    }

    #[test]
    fn test_backend_store_striped_concurrent_updates_and_restore() {
        let store = Arc::new(BackendStore::default());
        let threads = 16usize;
        let iters = 100u64;

        let handles = (0..threads)
            .map(|_| {
                let store = Arc::clone(&store);
                std::thread::spawn(move || {
                    for _ in 0..iters {
                        store.record_commands(3);
                        store.record_transfer_bytes(10, 20);
                        store.record_articles(2, 500);
                        store.record_timing(100, 20, 30);
                        store.record_error_4xx();
                        store.record_error_5xx();
                        store.record_connection_failure();
                    }
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            handle.join().unwrap();
        }

        let active_stripes = store
            .stripes
            .iter()
            .filter(|stripe| stripe.total_commands.load(Ordering::Relaxed) > 0)
            .count();
        assert!(
            active_stripes > 1,
            "expected multiple OS threads to hit distinct stripes, got {active_stripes}"
        );

        let t = threads as u64;
        assert_eq!(store.total_commands(), t * iters * 3);
        assert_eq!(store.bytes_sent(), t * iters * 10);
        assert_eq!(store.bytes_received(), t * iters * 20);
        assert_eq!(store.article_count(), t * iters * 2);
        assert_eq!(store.article_bytes_total(), t * iters * 500);
        assert_eq!(store.ttfb_micros_total(), t * iters * 100);
        assert_eq!(store.ttfb_count(), t * iters);
        assert_eq!(store.send_micros_total(), t * iters * 20);
        assert_eq!(store.recv_micros_total(), t * iters * 30);
        assert_eq!(store.errors_4xx(), t * iters);
        assert_eq!(store.errors_5xx(), t * iters);
        assert_eq!(store.errors(), t * iters * 2);
        assert_eq!(store.connection_failures(), t * iters);

        let persisted = store.to_persisted("striped-backend");
        assert_eq!(persisted.total_commands, t * iters * 3);
        assert_eq!(persisted.article_bytes_total, t * iters * 500);

        // Restoring into the already-populated store must zero stripes[1..].
        let replacement = PersistedBackend {
            name: "striped-backend".to_string(),
            total_commands: 7,
            bytes_sent: 11,
            bytes_received: 13,
            errors: 2,
            errors_4xx: 1,
            errors_5xx: 1,
            article_bytes_total: 99,
            article_count: 3,
            ttfb_micros_total: 40,
            ttfb_count: 4,
            send_micros_total: 5,
            recv_micros_total: 6,
            connection_failures: 1,
        };
        store.restore_from(&replacement);
        assert_eq!(store.total_commands(), 7);
        assert_eq!(store.bytes_sent(), 11);
        assert_eq!(store.bytes_received(), 13);
        assert_eq!(store.errors(), 2);
        assert_eq!(store.errors_4xx(), 1);
        assert_eq!(store.errors_5xx(), 1);
        assert_eq!(store.article_bytes_total(), 99);
        assert_eq!(store.article_count(), 3);
        assert_eq!(store.ttfb_micros_total(), 40);
        assert_eq!(store.ttfb_count(), 4);
        assert_eq!(store.send_micros_total(), 5);
        assert_eq!(store.recv_micros_total(), 6);
        assert_eq!(store.connection_failures(), 1);
        assert!(
            store.stripes[1..]
                .iter()
                .all(|s| s.total_commands.load(Ordering::Relaxed) == 0)
        );
    }

    #[test]
    fn test_user_metrics_striped_concurrent_updates_and_restore() {
        let user = Arc::new(UserMetrics::new("striped-user".to_string()));
        let threads = 16usize;
        let iters = 100u64;

        let handles = (0..threads)
            .map(|_| {
                let user = Arc::clone(&user);
                std::thread::spawn(move || {
                    for _ in 0..iters {
                        user.record_commands(4);
                        user.record_bytes_transferred(15, 25);
                        user.record_error();
                    }
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            handle.join().unwrap();
        }

        let active_stripes = user
            .stripes
            .iter()
            .filter(|stripe| stripe.total_commands.load(Ordering::Relaxed) > 0)
            .count();
        assert!(
            active_stripes > 1,
            "expected multiple OS threads to hit distinct user stripes, got {active_stripes}"
        );

        let t = threads as u64;
        assert_eq!(user.total_commands(), t * iters * 4);
        assert_eq!(user.bytes_sent(), t * iters * 15);
        assert_eq!(user.bytes_received(), t * iters * 25);
        assert_eq!(user.errors(), t * iters);
        assert_eq!(user.total_bytes(), t * iters * 40);

        let stats = user.to_user_stats();
        assert_eq!(stats.total_commands.get(), t * iters * 4);
        assert_eq!(stats.bytes_sent.as_u64(), t * iters * 15);
        assert_eq!(stats.bytes_received.as_u64(), t * iters * 25);
        assert_eq!(stats.errors.get(), t * iters);

        let persisted = PersistedUser {
            username: "striped-user".to_string(),
            total_connections: 2,
            bytes_sent: 10,
            bytes_received: 20,
            total_commands: 3,
            errors: 1,
        };
        user.restore_from(&persisted);
        assert_eq!(user.bytes_sent(), 10);
        assert_eq!(user.bytes_received(), 20);
        assert_eq!(user.total_commands(), 3);
        assert_eq!(user.errors(), 1);
        assert!(
            user.stripes[1..]
                .iter()
                .all(|s| s.total_commands.load(Ordering::Relaxed) == 0)
        );
    }

    #[test]
    fn test_metrics_store_pipeline_striped_concurrent_updates_and_restore() {
        let store = Arc::new(MetricsStore::new(1));
        let threads = 16usize;
        let iters = 50u64;

        let handles = (0..threads)
            .map(|_| {
                let store = Arc::clone(&store);
                std::thread::spawn(move || {
                    for _ in 0..iters {
                        store.record_pipeline_batch(5);
                        store.record_pipeline_enqueue();
                        store.record_pipeline_complete();
                    }
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            handle.join().unwrap();
        }

        let active_stripes = store
            .pipeline_stripes
            .iter()
            .filter(|stripe| stripe.batches.load(Ordering::Relaxed) > 0)
            .count();
        assert!(
            active_stripes > 1,
            "expected multiple OS threads to hit distinct pipeline stripes, got {active_stripes}"
        );

        let t = threads as u64;
        assert_eq!(store.pipeline_batches(), t * iters);
        assert_eq!(store.pipeline_commands(), t * iters * 5);
        assert_eq!(store.pipeline_requests_queued(), t * iters);
        assert_eq!(store.pipeline_requests_completed(), t * iters);

        store.restore_pipeline_from(&PersistedPipeline {
            batches: 2,
            commands: 9,
            requests_queued: 4,
            requests_completed: 3,
        });
        assert_eq!(store.pipeline_batches(), 2);
        assert_eq!(store.pipeline_commands(), 9);
        assert_eq!(store.pipeline_requests_queued(), 4);
        assert_eq!(store.pipeline_requests_completed(), 3);
        assert!(
            store.pipeline_stripes[1..]
                .iter()
                .all(|s| s.batches.load(Ordering::Relaxed) == 0)
        );
    }

    #[test]
    fn test_striped_counters_wrap_on_sum_after_u64_max_restore() {
        let backend = BackendStore::default();
        backend.restore_from(&PersistedBackend {
            name: "wrap-backend".to_string(),
            total_commands: u64::MAX,
            bytes_sent: u64::MAX,
            bytes_received: 0,
            errors: 0,
            errors_4xx: 0,
            errors_5xx: 0,
            article_bytes_total: 0,
            article_count: 0,
            ttfb_micros_total: 0,
            ttfb_count: 0,
            send_micros_total: 0,
            recv_micros_total: 0,
            connection_failures: 0,
        });
        backend.stripes[1]
            .total_commands
            .fetch_add(3, Ordering::Relaxed);
        backend.stripes[1]
            .bytes_sent
            .fetch_add(1, Ordering::Relaxed);
        assert_eq!(backend.total_commands(), 2);
        assert_eq!(backend.bytes_sent(), 0);
        let persisted_backend = backend.to_persisted("wrap-backend");
        assert_eq!(persisted_backend.total_commands, 2);
        assert_eq!(persisted_backend.bytes_sent, 0);

        let user = UserMetrics::new("wrap-user".to_string());
        user.restore_from(&PersistedUser {
            username: "wrap-user".to_string(),
            total_connections: 1,
            bytes_sent: u64::MAX,
            bytes_received: 0,
            total_commands: u64::MAX,
            errors: 0,
        });
        user.stripes[1]
            .total_commands
            .fetch_add(4, Ordering::Relaxed);
        user.stripes[1].bytes_sent.fetch_add(1, Ordering::Relaxed);
        assert_eq!(user.total_commands(), 3);
        assert_eq!(user.bytes_sent(), 0);
        let user_stats = user.to_user_stats();
        assert_eq!(user_stats.total_commands.get(), 3);
        assert_eq!(user_stats.bytes_sent.as_u64(), 0);

        let store = MetricsStore::new(1);
        store.restore_pipeline_from(&PersistedPipeline {
            batches: u64::MAX,
            commands: u64::MAX,
            requests_queued: 0,
            requests_completed: 0,
        });
        store.pipeline_stripes[1]
            .batches
            .fetch_add(2, Ordering::Relaxed);
        store.pipeline_stripes[1]
            .commands
            .fetch_add(1, Ordering::Relaxed);
        assert_eq!(store.pipeline_batches(), 1);
        assert_eq!(store.pipeline_commands(), 0);
    }

    proptest::proptest! {
        #[test]
        fn prop_backend_and_user_store_counter_conservation(
            ops in proptest::collection::vec(
                proptest::prop_oneof![
                    proptest::strategy::Just((0u8, 1u64, 0u64)),
                    (0u64..=10).prop_map(|c| (1u8, c, 0u64)),
                    (0u64..=65535, 0u64..=65535).prop_map(|(s, r)| (2u8, s, r)),
                    (0u64..=4096, 0u64..=65535).prop_map(|(s, r)| (3u8, s, r)),
                    proptest::strategy::Just((4u8, 0u64, 0u64)),
                    proptest::strategy::Just((5u8, 0u64, 0u64)),
                    proptest::strategy::Just((6u8, 0u64, 0u64)),
                    (0u64..=10, 0u64..=4096).prop_map(|(c, b)| (7u8, c, b)),
                ],
                1..=50,
            )
        ) {
            let backend = BackendStore::default();
            let user = UserMetrics::new("prop-user".to_string());

            let mut expected_backend_cmds = 0u64;
            let mut expected_backend_sent = 0u64;
            let mut expected_backend_recv = 0u64;
            let mut expected_plain_errors = 0u64;
            let mut expected_4xx = 0u64;
            let mut expected_5xx = 0u64;
            let mut expected_user_cmds = 0u64;
            let mut expected_user_sent = 0u64;
            let mut expected_user_recv = 0u64;
            let mut expected_user_errors = 0u64;

            for (kind, a, b) in ops {
                match kind {
                    0 => {
                        backend.record_command();
                        expected_backend_cmds += 1;
                    }
                    1 => {
                        backend.record_commands(a);
                        expected_backend_cmds += a;
                    }
                    2 => {
                        backend.record_transfer_bytes(a, b);
                        expected_backend_sent += a;
                        expected_backend_recv += b;
                    }
                    3 => {
                        backend.record_command_execution(a, b);
                        expected_backend_cmds += 1;
                        expected_backend_sent += a;
                        expected_backend_recv += b;
                    }
                    4 => {
                        backend.record_error();
                        expected_plain_errors += 1;
                    }
                    5 => {
                        backend.record_error_4xx();
                        expected_4xx += 1;
                    }
                    6 => {
                        backend.record_error_5xx();
                        expected_5xx += 1;
                    }
                    _ => {
                        user.record_commands(a);
                        user.record_bytes_transferred(b, b * 2);
                        user.record_error();
                        expected_user_cmds += a;
                        expected_user_sent += b;
                        expected_user_recv += b * 2;
                        expected_user_errors += 1;
                    }
                }
            }

            proptest::prop_assert_eq!(backend.total_commands(), expected_backend_cmds);
            proptest::prop_assert_eq!(backend.bytes_sent(), expected_backend_sent);
            proptest::prop_assert_eq!(backend.bytes_received(), expected_backend_recv);
            proptest::prop_assert_eq!(backend.errors_4xx(), expected_4xx);
            proptest::prop_assert_eq!(backend.errors_5xx(), expected_5xx);
            proptest::prop_assert_eq!(
                backend.errors(),
                expected_plain_errors + expected_4xx + expected_5xx
            );

            let user_stats = user.to_user_stats();
            proptest::prop_assert_eq!(user_stats.total_commands.get(), expected_user_cmds);
            proptest::prop_assert_eq!(user_stats.bytes_sent.as_u64(), expected_user_sent);
            proptest::prop_assert_eq!(user_stats.bytes_received.as_u64(), expected_user_recv);
            proptest::prop_assert_eq!(user_stats.errors.get(), expected_user_errors);
        }

        #[test]
        fn prop_metrics_store_json_roundtrip_and_out_of_bounds_collector_safety(
            backend_count in 1usize..=4usize,
            ops in proptest::collection::vec(
                (0usize..6usize, 0u8..9u8, 1u64..=8192u64, 0usize..3usize),
                1..=35,
            ),
        ) {
            let names: Vec<String> = (0..backend_count).map(|i| format!("srv-{i}")).collect();
            let collector = crate::metrics::MetricsCollector::new(backend_count);
            let users = ["alice", "bob", "charlie"];

            for (backend_idx, op, amount, user_idx) in ops {
                // Intentionally allow out-of-bounds backend indices (backend_idx >= backend_count)
                // to verify the collector ignores them safely without panicking or corrupting valid slots.
                let backend_id = crate::types::BackendId::from_index(backend_idx);
                let user = users[user_idx];
                match op {
                    0 => collector.record_command(backend_id),
                    1 => collector.record_client_to_backend_bytes_for(backend_id, amount),
                    2 => collector.record_backend_to_client_bytes_for(backend_id, amount),
                    3 => collector.record_article(backend_id, amount),
                    4 => collector.record_error_4xx(backend_id),
                    5 => collector.record_error_5xx(backend_id),
                    6 => collector.record_connection_failure(backend_id),
                    7 => {
                        collector.connection_opened();
                        collector.user_connection_opened(Some(user));
                        collector.user_command(Some(user));
                        collector.user_bytes_transferred(Some(user), amount, amount / 2);
                        collector.user_error(Some(user));
                        collector.user_connection_closed(Some(user));
                        collector.connection_closed();
                    }
                    _ => {
                        collector.record_pipeline_batch((amount % 16) + 1);
                        collector.record_pipeline_enqueue();
                        collector.record_pipeline_complete();
                    }
                }
            }

            let before = collector.snapshot(None);
            let dir = tempfile::tempdir().expect("tempdir");
            let stats_path = dir.path().join("stats.json");
            collector
                .save_to_disk(&stats_path, &names)
                .expect("save_to_disk succeeds");

            let loaded = MetricsStore::load(&stats_path, &names)
                .expect("load succeeds")
                .expect("stats file exists");
            let after = crate::metrics::MetricsCollector::with_store(loaded).snapshot(None);

            proptest::prop_assert_eq!(after.total_connections, before.total_connections);
            proptest::prop_assert_eq!(after.pipeline_batches, before.pipeline_batches);
            proptest::prop_assert_eq!(after.pipeline_commands, before.pipeline_commands);
            proptest::prop_assert_eq!(
                after.pipeline_requests_queued,
                before.pipeline_requests_queued
            );
            proptest::prop_assert_eq!(
                after.pipeline_requests_completed,
                before.pipeline_requests_completed
            );

            for (a, b) in after.backend_stats.iter().zip(before.backend_stats.iter()) {
                proptest::prop_assert_eq!(a.total_commands, b.total_commands);
                proptest::prop_assert_eq!(a.bytes_sent, b.bytes_sent);
                proptest::prop_assert_eq!(a.bytes_received, b.bytes_received);
                proptest::prop_assert_eq!(a.article_count, b.article_count);
                proptest::prop_assert_eq!(a.article_bytes_total, b.article_bytes_total);
                proptest::prop_assert_eq!(a.errors_4xx, b.errors_4xx);
                proptest::prop_assert_eq!(a.errors_5xx, b.errors_5xx);
                proptest::prop_assert_eq!(a.errors, b.errors);
                proptest::prop_assert_eq!(a.connection_failures, b.connection_failures);
            }

            for u in &before.user_stats {
                let lu = after
                    .user_stats
                    .iter()
                    .find(|candidate| candidate.username == u.username)
                    .expect("user persisted");
                proptest::prop_assert_eq!(lu.total_connections, u.total_connections);
                proptest::prop_assert_eq!(lu.total_commands, u.total_commands);
                proptest::prop_assert_eq!(lu.bytes_sent, u.bytes_sent);
                proptest::prop_assert_eq!(lu.bytes_received, u.bytes_received);
                proptest::prop_assert_eq!(lu.errors, u.errors);
                proptest::prop_assert_eq!(lu.active_connections, UserActiveConnections::ZERO);
            }

            // Reordering server names on load must remap persisted backend counters by name
            // and initialize brand-new backends to zero.
            let mut reordered: Vec<String> = names.iter().rev().cloned().collect();
            reordered.push("brand-new-backend".to_string());
            let remapped = MetricsStore::load(&stats_path, &reordered)
                .expect("reordered load succeeds")
                .expect("stats file exists");
            let remapped_snap =
                crate::metrics::MetricsCollector::with_store(remapped).snapshot(None);
            for (orig_idx, b) in before.backend_stats.iter().enumerate() {
                let new_idx = backend_count - 1 - orig_idx;
                let s = &remapped_snap.backend_stats[new_idx];
                proptest::prop_assert_eq!(s.total_commands, b.total_commands);
                proptest::prop_assert_eq!(s.bytes_received, b.bytes_received);
            }
            let fresh = &remapped_snap.backend_stats[backend_count];
            proptest::prop_assert_eq!(fresh.total_commands.get(), 0);
            proptest::prop_assert_eq!(fresh.bytes_received.as_u64(), 0);
        }
    }
}
