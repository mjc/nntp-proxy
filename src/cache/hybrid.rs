//! Hybrid memory+disk article cache using foyer
//!
//! This module provides a two-tier cache that stores hot articles in memory
//! and spills to disk when memory capacity is exceeded. The entry type and
//! its foyer codec are in [`super::hybrid_codec`].
//!
//! # Architecture
//!
//! ```text
//! Client Request → Memory Cache (fast, limited)
//!                         ↓ miss
//!                  Disk Cache (slower, larger)
//!                         ↓ miss
//!                  Backend Server
//! ```
//!
//! # Usage
//!
//! Configure disk cache in your config.toml:
//! ```toml
//! [cache]
//! article_cache_capacity = "256mb"
//! store_article_bodies = true
//!
//! [cache.disk]
//! path = "/var/cache/nntp-proxy"
//! capacity = "10gb"
//! ```
//!
//! # Compression Options
//!
//! The disk cache supports three compression codecs:
//! - **LZ4** (default): Fast compression (~60% reduction), minimal CPU overhead, SIMD-accelerated
//! - **Zstd**: Better compression ratio, moderate CPU overhead, SIMD-accelerated
//! - **None**: No compression, fastest but largest disk usage
//!
//! The LZ4 and Zstd codecs use auto-detected SIMD (SSE2/AVX2/AVX512) for maximum performance;
//! the `None` codec disables compression entirely and performs no codec-level SIMD work.
//!
//! # Performance Characteristics
//!
//! - Memory tier: ~1μs access latency, bounded by configured memory capacity
//! - Disk tier: ~100μs-1ms access latency, bounded by disk capacity
//! - Automatic promotion: Frequently accessed disk entries promoted to memory
//! - Compression: Reduces disk usage (LZ4: ~60%, Zstd: ~65%+ for typical NNTP articles)

use crate::config::CompressionCodec;
use crate::protocol::{StatusCode, YencValidation};
use crate::types::{BackendId, MessageId};
use foyer::{
    BlockEngineConfig, DeviceBuilder, FsDeviceBuilder, HybridCache, HybridCacheBuilder,
    HybridCachePolicy, LruConfig, PsyncIoEngineConfig, RecoverMode, Source, Spawner,
};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::{debug, info, warn};

use super::availability::ArticleAvailability;
use super::availability_index::RecentMissingAvailability;
use super::hybrid_codec::{CacheableStatusCode, DiskCachedArticle};
use super::ttl;
use super::{AvailabilityLayout, AvailabilitySlot};

const HYBRID_CACHE_NAME: &str = "nntp-article-cache-v4";

/// Weight charged to the hybrid memory budget.
///
/// Payload length alone is zero for missing, availability-only, and STAT
/// entries. Each entry still owns its key and the cached article record, so
/// those costs are always charged. Foyer's byte capacity is the only limit:
/// a separate metadata count is unnecessary while this weight stays positive.
/// Expired entries keep that weight until capacity pressure evicts them.
fn hybrid_entry_weight(key: &String, value: &DiskCachedArticle) -> usize {
    size_of::<String>()
        .saturating_add(key.capacity())
        .saturating_add(size_of::<DiskCachedArticle>())
        .saturating_add(value.encoded_len())
}

/// Check available disk space at the given path using df command
fn check_available_space(_path: &Path) -> Option<u64> {
    // Try to use statfs on Linux/Unix
    #[cfg(unix)]
    {
        let path = _path;
        // Get filesystem stats using a known working approach
        // We'll create a temp file to trigger actual space check
        if let Ok(temp_file) = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path.join(".space_check_tmp"))
        {
            drop(temp_file);
            let _ = std::fs::remove_file(path.join(".space_check_tmp"));
        }
    }
    None // For now, skip the check - let foyer handle it
}

/// Configuration for hybrid cache
#[derive(Debug, Clone)]
pub struct HybridCacheConfig {
    /// Memory cache capacity in bytes
    pub memory_capacity: u64,
    /// Disk cache capacity in bytes
    pub disk_capacity: u64,
    /// Path to disk cache directory
    pub disk_path: std::path::PathBuf,
    /// Time-to-live for cached articles (not directly used by foyer, but kept for API consistency)
    pub ttl: Duration,
    /// Compression codec for disk storage (lz4, zstd, or none)
    pub compression: CompressionCodec,
    /// Number of shards for concurrent access
    pub shards: usize,
}

impl Default for HybridCacheConfig {
    fn default() -> Self {
        Self {
            memory_capacity: 256 * 1024 * 1024,     // 256 MB memory
            disk_capacity: 10 * 1024 * 1024 * 1024, // 10 GB disk
            disk_path: std::path::PathBuf::from("/var/cache/nntp-proxy"),
            ttl: Duration::from_secs(60 * 60), // 1 hour
            compression: CompressionCodec::Lz4,
            shards: 16, // Match indexer shards for consistent lock contention
        }
    }
}

const KEYED_MUTATION_LOCK_SHARDS: usize = 16;

#[derive(Clone, Copy)]
enum UpsertReturnMode {
    Discard,
    ReturnStored,
}

type KeyedLockShard = std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>;

/// Per-key async mutation locks with automatic entry cleanup on drop.
///
/// The sync shard mutexes only protect map lookup/insert/remove and are never
/// held across `.await`, so unrelated keys never stall behind another key's
/// foyer psync disk I/O.
struct KeyedMutationLocks {
    shards: Box<[KeyedLockShard; KEYED_MUTATION_LOCK_SHARDS]>,
}

impl KeyedMutationLocks {
    fn new() -> Self {
        Self {
            shards: Box::new(std::array::from_fn(|_| {
                std::sync::Mutex::new(HashMap::new())
            })),
        }
    }

    fn shard_index(key: &str) -> usize {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        hasher.finish() as usize % KEYED_MUTATION_LOCK_SHARDS
    }

    async fn lock(&self, key: &str) -> KeyMutationGuard<'_> {
        let shard_index = Self::shard_index(key);
        let lock = {
            let mut entries = self.shards[shard_index]
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = entries.get(key) {
                Arc::clone(existing)
            } else {
                let created = Arc::new(Mutex::new(()));
                entries.insert(key.to_owned(), Arc::clone(&created));
                created
            }
        };
        let slot = KeyMutationSlot {
            locks: self,
            shard_index,
            key: key.to_owned(),
            lock: Arc::clone(&lock),
        };
        // Local `slot` outlives this future/guard so `_guard` drops before `_slot`.
        let guard = lock.lock_owned().await;
        KeyMutationGuard {
            _guard: guard,
            _slot: slot,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.lock().unwrap_or_else(|e| e.into_inner()).len())
            .sum()
    }
}

struct KeyMutationSlot<'a> {
    locks: &'a KeyedMutationLocks,
    shard_index: usize,
    key: String,
    lock: Arc<Mutex<()>>,
}

impl Drop for KeyMutationSlot<'_> {
    fn drop(&mut self) {
        let mut entries = self.locks.shards[self.shard_index]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = entries.get(&self.key)
            && Arc::ptr_eq(existing, &self.lock)
            && Arc::strong_count(existing) == 2
        {
            entries.remove(&self.key);
        }
    }
}

struct KeyMutationGuard<'a> {
    _guard: OwnedMutexGuard<()>,
    _slot: KeyMutationSlot<'a>,
}

/// Hybrid article cache with memory and disk tiers
///
/// Uses foyer's `HybridCache` for automatic memory→disk spillover.
/// Hot articles stay in memory, cold articles spill to disk.
///
/// Supports tier-aware TTL: entries from higher tier backends get longer TTLs.
/// Formula: `effective_ttl = base_ttl * (2 ^ tier)`
///
/// Note: Keys are stored as `String` (message ID without brackets) because
/// foyer requires keys to implement the `Code` trait for disk serialization.
pub struct HybridArticleCache {
    cache: HybridCache<String, DiskCachedArticle>,
    recent_missing: RecentMissingAvailability,
    hits: AtomicU64,
    misses: AtomicU64,
    disk_hits: AtomicU64,
    config: HybridCacheConfig,
    /// Base TTL in milliseconds (used for tier-aware expiration via `effective_ttl`)
    ttl_millis: ttl::CacheTtlMillis,
    availability_epoch: u64,
    layout: AvailabilityLayout,
    yenc_validation: YencValidation,
    mutation_locks: KeyedMutationLocks,
}

impl std::fmt::Debug for HybridArticleCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridArticleCache")
            .field("hits", &self.hits.load(Ordering::Relaxed))
            .field("misses", &self.misses.load(Ordering::Relaxed))
            .field("disk_hits", &self.disk_hits.load(Ordering::Relaxed))
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl HybridArticleCache {
    pub(crate) fn availability_slot(&self, backend: BackendId) -> AvailabilitySlot {
        self.layout.slot_for_backend(backend)
    }
    /// Create a new hybrid cache with the given configuration
    ///
    /// This will create the disk cache directory if it doesn't exist.
    pub async fn new(config: HybridCacheConfig) -> anyhow::Result<Self> {
        Self::new_with_layout(
            config,
            AvailabilityLayout::synthetic(crate::cache::MAX_BACKENDS),
        )
        .await
    }

    pub(crate) async fn new_with_layout(
        config: HybridCacheConfig,
        availability_layout: AvailabilityLayout,
    ) -> anyhow::Result<Self> {
        // Ensure disk cache directory exists
        std::fs::create_dir_all(&config.disk_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::Other && e.to_string().contains("No space left") {
                anyhow::anyhow!(
                    "Failed to create cache directory '{}': DISK FULL - No space left on device. \
                     Free up disk space or choose a different disk_path in config.",
                    config.disk_path.display()
                )
            } else {
                anyhow::anyhow!(
                    "Failed to create cache directory '{}': {}",
                    config.disk_path.display(),
                    e
                )
            }
        })?;

        // Check available disk space before initializing
        if let Ok(_metadata) = std::fs::metadata(&config.disk_path)
            && let Some(available_bytes) = check_available_space(&config.disk_path)
        {
            let required_bytes = config.disk_capacity;
            if available_bytes < required_bytes {
                anyhow::bail!(
                    "Insufficient disk space for cache:\n\
                     Path: {}\n\
                     Required: {} GB\n\
                     Available: {} GB\n\
                     Solution: Free up {} GB or reduce 'disk_capacity' in config.",
                    config.disk_path.display(),
                    required_bytes / (1024 * 1024 * 1024),
                    available_bytes / (1024 * 1024 * 1024),
                    (required_bytes - available_bytes) / (1024 * 1024 * 1024)
                );
            }
        }

        // Use FsDevice - optimized for filesystem use (uses pread/pwrite properly)
        // Block engine controls partition sizes via block_size
        let disk_capacity_usize: usize = config.disk_capacity.try_into().map_err(|_| {
            anyhow::anyhow!(
                "Disk capacity {} bytes too large for platform (max {} bytes)",
                config.disk_capacity,
                usize::MAX
            )
        })?;

        let device = FsDeviceBuilder::new(&config.disk_path)
            .with_capacity(disk_capacity_usize)
            .build()
            .map_err(|e| {
                if e.to_string().contains("No space left") || e.to_string().contains("ENOSPC") {
                    anyhow::anyhow!(
                        "Failed to initialize disk cache at '{}': DISK FULL - No space left on device.\n\
                         Required: {} GB\n\
                         Solution: Free up disk space or reduce 'disk_capacity' in config.",
                        config.disk_path.display(),
                        config.disk_capacity / (1024 * 1024 * 1024)
                    )
                } else {
                    anyhow::anyhow!("Failed to initialize disk cache: {e}")
                }
            })?;

        let memory_capacity_usize: usize = config
            .memory_capacity
            .try_into()
            .map_err(|_| anyhow::anyhow!("Memory capacity too large for platform"))?;

        // Block size controls the disk partition file size used by foyer's block engine.
        // Smaller blocks = faster reclaim cycles but more FDs (~160 for 10GB at 64MB).

        // Create a dedicated tokio runtime for foyer disk I/O.
        // With WriteOnInsertion, every cache insert triggers a background disk write.
        // A separate runtime prevents disk I/O from starving the main proxy event loop.
        let mut foyer_runtime_builder = tokio::runtime::Builder::new_multi_thread();
        foyer_runtime_builder
            .worker_threads(8)
            .max_blocking_threads(16)
            .thread_name("foyer-disk-io")
            .enable_all();
        #[cfg(all(feature = "hotlap-tokio", tokio_unstable))]
        crate::runtime::install_hotlap_tokio(&mut foyer_runtime_builder);
        let foyer_runtime = foyer_runtime_builder
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to create foyer runtime: {e}"))?;

        let mut builder = HybridCacheBuilder::new()
            .with_name(HYBRID_CACHE_NAME)
            .with_policy(HybridCachePolicy::WriteOnInsertion)
            .memory(memory_capacity_usize)
            .with_shards(config.shards)
            .with_eviction_config(LruConfig {
                high_priority_pool_ratio: 0.1,
            })
            .with_weighter(|key: &String, value| hybrid_entry_weight(key, value))
            .storage()
            .with_io_engine_config(PsyncIoEngineConfig::new())
            .with_engine_config(
                BlockEngineConfig::new(device)
                    .with_block_size(64 * 1024 * 1024) // 64MB blocks - faster reclaim, ~160 FDs for 10GB
                    .with_indexer_shards(16)
                    .with_flushers(4)
                    .with_reclaimers(2),
            )
            .with_recover_mode(RecoverMode::Quiet)
            .with_spawner(Spawner::from(foyer_runtime));

        match config.compression {
            CompressionCodec::None => {
                // No compression - builder already has no compression by default
            }
            CompressionCodec::Lz4 => {
                builder = builder.with_compression(foyer::Compression::Lz4);
            }
            CompressionCodec::Zstd => {
                builder = builder.with_compression(foyer::Compression::Zstd);
            }
        }

        let cache = builder.build().await.map_err(|e| {
            if e.to_string().contains("No space left") || e.to_string().contains("ENOSPC") {
                anyhow::anyhow!(
                    "Failed to build disk cache: DISK FULL - No space left on device.\n\
                     Cache path: {}\n\
                     Memory size: {} MB\n\
                     Disk size: {} GB\n\
                     Solution: Free up disk space or reduce cache sizes in config.",
                    config.disk_path.display(),
                    config.memory_capacity / (1024 * 1024),
                    config.disk_capacity / (1024 * 1024 * 1024)
                )
            } else {
                anyhow::anyhow!("Failed to build hybrid cache: {e}")
            }
        })?;

        info!(
            memory_mb = config.memory_capacity / (1024 * 1024),
            disk_gb = config.disk_capacity / (1024 * 1024 * 1024),
            path = %config.disk_path.display(),
            compression = %config.compression,
            "Hybrid article cache initialized"
        );

        let ttl_millis = ttl::CacheTtlMillis::from_duration(config.ttl);
        Ok(Self {
            cache,
            recent_missing: RecentMissingAvailability::new(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            disk_hits: AtomicU64::new(0),
            config,
            ttl_millis,
            availability_epoch: availability_layout.availability_epoch(),
            layout: availability_layout,
            yenc_validation: YencValidation::Enabled,
            mutation_locks: KeyedMutationLocks::new(),
        })
    }

    /// Configure whether yEnc payloads are validated before cache insertion.
    #[must_use]
    pub fn with_yenc_validation(mut self, validation: YencValidation) -> Self {
        self.yenc_validation = validation;
        self
    }

    /// Return the active yEnc validation policy for cache insertion.
    #[must_use]
    pub const fn yenc_validation(&self) -> YencValidation {
        self.yenc_validation
    }

    async fn get_fresh_entry_for_mutation(&self, key: &str) -> Option<DiskCachedArticle> {
        let existing = self.cache.get(key).await.ok()??;
        let mut entry = existing.value().clone();
        if entry.availability_epoch() != self.availability_epoch {
            entry.clear_availability();
        }
        entry.expire_stale_availability(self.ttl_millis);
        (!entry.is_expired(self.ttl_millis)).then_some(entry)
    }

    /// Read recent authoritative 430 bits without touching foyer RAM/disk storage,
    /// cloning payloads, or mutating cache hit/miss/disk counters.
    #[must_use]
    pub(crate) fn availability_by_cache_key(&self, key: &str) -> Option<ArticleAvailability> {
        self.recent_missing.lookup(key, self.ttl_millis)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn lookup_counts(&self) -> (u64, u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            self.disk_hits.load(Ordering::Relaxed),
        )
    }

    /// Get an article from the cache
    ///
    /// Checks memory first, then disk. Returns None if not found in either tier.
    /// Applies tier-aware TTL expiration - higher tier entries get longer TTLs.
    pub(crate) async fn get(&self, message_id: &MessageId<'_>) -> Option<DiskCachedArticle> {
        self.get_by_cache_key(message_id.without_brackets()).await
    }

    /// Get an article by the cache key form of a message ID (without brackets).
    ///
    /// The hybrid cache accepts borrowed lookup keys and only owns the key if it
    /// has to populate from disk, so RAM-tier hits avoid allocating a `String`.
    pub(crate) async fn get_by_cache_key(&self, key: &str) -> Option<DiskCachedArticle> {
        let result = self.cache.get(key).await;
        match result {
            Ok(Some(entry)) => {
                let mut cloned = entry.value().clone();
                if cloned.availability_epoch() != self.availability_epoch {
                    cloned.clear_availability();
                }
                cloned.expire_stale_availability(self.ttl_millis);

                // Check tier-aware TTL expiration
                if cloned.is_expired(self.ttl_millis) {
                    // Expired by tier-aware TTL - treat as cache miss
                    // We intentionally do NOT remove from foyer. Eviction decisions are delegated
                    // to foyer's capacity-based and LRU policies. Expired entries may linger on
                    // disk until capacity pressure forces eviction, avoiding explicit removal overhead.
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    return None;
                }

                self.hits.fetch_add(1, Ordering::Relaxed);
                let source = entry.source();
                // Track disk hits for monitoring
                if source == Source::Disk {
                    self.disk_hits.fetch_add(1, Ordering::Relaxed);
                }
                Some(cloned)
            }
            Ok(None) => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
            Err(e) => {
                warn!(error = %e, "Error reading from hybrid cache");
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// Insert or update an article in the cache
    ///
    /// With `WriteOnInsertion` policy, articles are written to disk immediately
    /// in a background task (non-blocking).
    ///
    /// **UPSERT SEMANTICS**: Never overwrites a larger semantic payload with a smaller one.
    /// A cached full article (220/222 response) must not be replaced by STAT availability.
    ///
    /// The tier is stored with the entry for tier-aware TTL calculation.
    pub async fn upsert_framed_ingest(
        &self,
        message_id: MessageId<'_>,
        buffer: super::FramedChunkedResponse,
        backend: super::BackendId,
        tier: super::ttl::CacheTier,
    ) {
        self.upsert_framed_ingest_for_slot(
            message_id,
            buffer,
            self.availability_slot(backend),
            tier,
        )
        .await;
    }

    pub(crate) async fn upsert_framed_ingest_for_slot(
        &self,
        message_id: MessageId<'_>,
        buffer: super::FramedChunkedResponse,
        slot: AvailabilitySlot,
        tier: super::ttl::CacheTier,
    ) {
        if let Err(actual) = buffer.status_line_matches_message_id(&message_id) {
            warn!(
                requested = %message_id,
                response = ?actual,
                status = buffer.status().as_u16(),
                "Refusing to cache framed response with mismatched or missing message-ID"
            );
            return;
        }
        let key = message_id.without_brackets().to_string();
        let buffer_len = buffer.len();
        let Some(entry) = DiskCachedArticle::from_framed_chunked_with_tier(buffer, tier) else {
            warn!(msg_id = %key, buffer_len, "Cannot cache: invalid framed status code");
            return;
        };
        if let Err(err) = entry.validate_yenc(self.yenc_validation) {
            warn!(
                msg_id = %key,
                error = %err,
                "Refusing to cache framed response with invalid yEnc payload"
            );
            return;
        }
        let _mutation_guard = self.mutation_locks.lock(&key).await;
        let _ = self
            .upsert_entry_for_slot(key, entry, slot, tier, UpsertReturnMode::Discard)
            .await;
    }

    pub(crate) async fn upsert_framed_ingest_for_slot_returning(
        &self,
        message_id: MessageId<'_>,
        buffer: super::FramedChunkedResponse,
        slot: AvailabilitySlot,
        tier: super::ttl::CacheTier,
    ) -> Option<DiskCachedArticle> {
        if let Err(actual) = buffer.status_line_matches_message_id(&message_id) {
            warn!(
                requested = %message_id,
                response = ?actual,
                status = buffer.status().as_u16(),
                "Refusing to cache framed response with mismatched or missing message-ID"
            );
            return None;
        }
        let key = message_id.without_brackets().to_string();
        let buffer_len = buffer.len();
        let Some(entry) = DiskCachedArticle::from_framed_chunked_with_tier(buffer, tier) else {
            warn!(msg_id = %key, buffer_len, "Cannot cache: invalid framed status code");
            return None;
        };
        if let Err(err) = entry.validate_yenc(self.yenc_validation) {
            warn!(
                msg_id = %key,
                error = %err,
                "Refusing to cache framed response with invalid yEnc payload"
            );
            return None;
        }
        let _mutation_guard = self.mutation_locks.lock(&key).await;
        self.upsert_entry_for_slot(key, entry, slot, tier, UpsertReturnMode::ReturnStored)
            .await
            .filter(|stored| !stored.is_expired(self.ttl_millis))
    }

    /// Parse an unframed response for cache compatibility tests.
    #[cfg(test)]
    pub(crate) async fn upsert_unframed_ingest(
        &self,
        message_id: MessageId<'_>,
        buffer: impl Into<super::CacheIngestResponse>,
        backend: super::BackendId,
        tier: super::ttl::CacheTier,
    ) {
        self.upsert_unframed_ingest_for_slot(
            message_id,
            buffer,
            self.availability_slot(backend),
            tier,
        )
        .await;
    }

    pub(crate) async fn upsert_unframed_ingest_for_slot(
        &self,
        message_id: MessageId<'_>,
        buffer: impl Into<super::CacheIngestResponse>,
        slot: AvailabilitySlot,
        tier: super::ttl::CacheTier,
    ) {
        let buffer = buffer.into();
        if let Err(actual) = buffer.status_line_matches_message_id(&message_id) {
            warn!(
                requested = %message_id,
                response = ?actual,
                "Refusing to cache response with mismatched or missing message-ID"
            );
            return;
        }
        let key = message_id.without_brackets().to_string();
        let buffer_len = buffer.len();
        let Some(entry) = DiskCachedArticle::from_unframed_ingest_for_test(buffer, tier) else {
            warn!(msg_id = %key, buffer_len, "Cannot cache: invalid status code");
            return;
        };
        if let Err(err) = entry.validate_yenc(self.yenc_validation) {
            warn!(
                msg_id = %key,
                error = %err,
                "Refusing to cache response with invalid yEnc payload"
            );
            return;
        }
        let _mutation_guard = self.mutation_locks.lock(&key).await;
        let _ = self
            .upsert_entry_for_slot(key, entry, slot, tier, UpsertReturnMode::Discard)
            .await;
    }

    async fn upsert_entry_for_slot(
        &self,
        key: String,
        mut entry: DiskCachedArticle,
        slot: AvailabilitySlot,
        tier: super::ttl::CacheTier,
        return_mode: UpsertReturnMode,
    ) -> Option<DiskCachedArticle> {
        entry.set_availability_epoch(self.availability_epoch);
        let entry_len = entry.payload_len();

        let mut existing_availability = None;
        let mut existing_negative_timestamps = None;

        // Check for existing entry - don't overwrite larger semantic payloads with smaller ones.
        if let Some(existing) = self.get_fresh_entry_for_mutation(&key).await {
            existing_availability = Some(existing.availability());
            existing_negative_timestamps = Some(existing.negative_timestamps());
            if existing.availability().is_missing_slot(slot) {
                return matches!(return_mode, UpsertReturnMode::ReturnStored).then_some(existing);
            }
            let mut merged = existing;
            if merged.merge_compatible_sections(&entry) {
                merged.set_availability_epoch(self.availability_epoch);
                let stored =
                    matches!(return_mode, UpsertReturnMode::ReturnStored).then(|| merged.clone());
                self.cache.insert(key, merged);
                return stored;
            }
            let existing = merged;
            let existing_len = existing.payload_len();
            let existing_complete = existing.is_complete_article();
            let new_complete = entry.is_complete_article();
            let keep_existing = match (existing_complete, new_complete) {
                (true, false) => true,
                (false, true) => false,
                (true, true) | (false, false) => existing.keep_over_same_completeness(&entry),
            };
            if keep_existing {
                // The stored payload stays, and its lifetime stays with it.
                // Refreshing the timestamp here would keep a rejected entry from expiring.
                debug!(
                    msg_id = %key,
                    existing_bytes = existing_len.get(),
                    new_bytes = entry_len.get(),
                    "Hybrid cache upsert: preserved existing entry"
                );
                return matches!(return_mode, UpsertReturnMode::ReturnStored).then_some(existing);
            }
        }

        if let Some(availability) = existing_availability {
            entry.availability = availability;
        }
        if let Some(timestamps) = existing_negative_timestamps {
            entry.set_negative_timestamps(timestamps);
        }
        entry.set_availability_epoch(self.availability_epoch);
        let stored = matches!(return_mode, UpsertReturnMode::ReturnStored).then(|| entry.clone());
        self.cache.insert(key.clone(), entry);
        debug!(msg_id = %key, stored_bytes = entry_len.get(), tier = tier.get(), "Hybrid cache upsert");
        stored
    }

    /// Record that a backend host returned an authoritative 430.
    pub(crate) async fn record_availability_missing(
        &self,
        message_id: MessageId<'_>,
        slot: AvailabilitySlot,
    ) {
        let key_str = message_id.without_brackets();
        self.recent_missing
            .record_missing(key_str, slot, self.ttl_millis);
        let key = key_str.to_string();
        let _mutation_guard = self.mutation_locks.lock(&key).await;

        // Get existing entry or create a typed missing entry.
        let mut entry = if let Some(existing) = self.get_fresh_entry_for_mutation(&key).await {
            let mut updated = existing;
            updated.record_availability_missing(slot);
            updated
        } else {
            let mut entry = DiskCachedArticle::missing(super::ttl::CacheTier::new(0));
            entry.record_availability_missing(slot);
            entry
        };
        entry.set_availability_epoch(self.availability_epoch);

        self.cache.insert(key, entry);
    }

    /// Record successful provider-slot availability without storing response payload bytes.
    pub async fn record_has_status(
        &self,
        message_id: MessageId<'_>,
        status_code: StatusCode,
        backend: super::BackendId,
        tier: super::ttl::CacheTier,
    ) {
        self.record_has_status_for_slot(
            message_id,
            status_code,
            self.availability_slot(backend),
            tier,
        )
        .await;
    }

    pub(crate) async fn record_has_status_for_slot(
        &self,
        message_id: MessageId<'_>,
        status_code: StatusCode,
        slot: AvailabilitySlot,
        tier: super::ttl::CacheTier,
    ) {
        let Ok(cacheable_status) = CacheableStatusCode::try_from(status_code.as_u16()) else {
            warn!(
                msg_id = %message_id,
                status_code = status_code.as_u16(),
                "Cannot record availability: invalid cache status code"
            );
            return;
        };

        let key = message_id.without_brackets().to_string();
        let _mutation_guard = self.mutation_locks.lock(&key).await;
        let mut entry = if let Some(existing) = self.get_fresh_entry_for_mutation(&key).await {
            if existing.availability().is_missing_slot(slot) {
                return;
            }
            let mut updated = existing;
            updated.record_backend_has_status(cacheable_status, tier);
            updated
        } else {
            DiskCachedArticle::availability_only(cacheable_status, tier)
        };
        entry.set_availability_epoch(self.availability_epoch);

        self.cache.insert(key, entry);
    }

    pub(crate) async fn record_stat_for_slot(
        &self,
        message_id: MessageId<'_>,
        slot: AvailabilitySlot,
        tier: super::ttl::CacheTier,
    ) {
        let _ = self
            .record_stat_for_slot_with_mode(message_id, slot, tier, UpsertReturnMode::Discard)
            .await;
    }

    pub(crate) async fn record_stat_for_slot_returning(
        &self,
        message_id: MessageId<'_>,
        slot: AvailabilitySlot,
        tier: super::ttl::CacheTier,
    ) -> Option<DiskCachedArticle> {
        self.record_stat_for_slot_with_mode(message_id, slot, tier, UpsertReturnMode::ReturnStored)
            .await
            .filter(|stored| !stored.is_expired(self.ttl_millis))
    }

    async fn record_stat_for_slot_with_mode(
        &self,
        message_id: MessageId<'_>,
        slot: AvailabilitySlot,
        tier: super::ttl::CacheTier,
        return_mode: UpsertReturnMode,
    ) -> Option<DiskCachedArticle> {
        let key = message_id.without_brackets().to_string();
        let _mutation_guard = self.mutation_locks.lock(&key).await;
        let mut entry = if let Some(existing) = self.get_fresh_entry_for_mutation(&key).await {
            if existing.availability().is_missing_slot(slot) {
                return matches!(return_mode, UpsertReturnMode::ReturnStored).then_some(existing);
            }
            let mut updated = existing;
            updated.record_backend_stat(tier);
            updated
        } else {
            DiskCachedArticle::stat(tier)
        };
        entry.set_availability_epoch(self.availability_epoch);

        let stored = matches!(return_mode, UpsertReturnMode::ReturnStored).then(|| entry.clone());
        self.cache.insert(key, entry);
        stored
    }

    /// Get cache statistics
    pub fn stats(&self) -> HybridCacheStats {
        let foyer_stats = self.cache.statistics();
        let memory = self.cache.memory();
        HybridCacheStats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            disk_hits: self.disk_hits.load(Ordering::Relaxed),
            memory_entries: memory.entries() as u64,
            memory_used: memory.usage() as u64,
            memory_capacity: self.config.memory_capacity,
            disk_capacity: self.config.disk_capacity,
            disk_write_bytes: foyer_stats.disk_write_bytes() as u64,
            disk_read_bytes: foyer_stats.disk_read_bytes() as u64,
            disk_write_ios: foyer_stats.disk_write_ios() as u64,
            disk_read_ios: foyer_stats.disk_read_ios() as u64,
        }
    }

    /// Close the cache gracefully
    ///
    /// Flushes pending writes to disk before returning.
    /// This waits for all enqueued disk writes to complete.
    pub async fn close(&self) -> anyhow::Result<()> {
        self.cache
            .close()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to close cache: {e}"))
    }
}

/// Statistics for hybrid cache
#[derive(Debug, Clone)]
pub struct HybridCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub disk_hits: u64,
    pub memory_entries: u64,
    pub memory_used: u64,
    pub memory_capacity: u64,
    pub disk_capacity: u64,
    /// Bytes written to disk (from foyer Statistics)
    pub disk_write_bytes: u64,
    /// Bytes read from disk (from foyer Statistics)
    pub disk_read_bytes: u64,
    /// Number of write I/O operations
    pub disk_write_ios: u64,
    /// Number of read I/O operations
    pub disk_read_ios: u64,
}

impl HybridCacheStats {
    /// Calculate hit rate as a percentage
    #[must_use]
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0.0
        } else {
            (self.hits as f64 / total as f64) * 100.0
        }
    }

    /// Calculate disk hit rate (hits from disk vs total hits)
    #[must_use]
    pub fn disk_hit_rate(&self) -> f64 {
        if self.hits == 0 {
            0.0
        } else {
            (self.disk_hits as f64 / self.hits as f64) * 100.0
        }
    }
}

#[cfg(test)]
impl HybridArticleCache {
    /// Create a memory-only cache for testing.
    ///
    /// Uses `NoopIoEngineConfig` without a block engine config so foyer falls back
    /// to `NoopEngineConfig` — a trivially synchronous engine that spawns zero
    /// background tasks. Safe with any tokio runtime flavor.
    pub async fn new_memory_only(memory_capacity: u64) -> anyhow::Result<Self> {
        use foyer::NoopIoEngineConfig;
        use std::sync::atomic::{AtomicU64, Ordering};

        static TEST_CACHE_ID: AtomicU64 = AtomicU64::new(0);
        let cache_id = TEST_CACHE_ID.fetch_add(1, Ordering::Relaxed);

        let memory_capacity_usize: usize = memory_capacity
            .try_into()
            .map_err(|_| anyhow::anyhow!("Memory capacity too large for platform"))?;

        // NoopIoEngineConfig + no with_engine_config() call → foyer uses NoopEngineConfig,
        // which is completely synchronous and never spawns background flusher/reclaimer tasks.
        let builder = HybridCacheBuilder::new()
            .with_name(format!("nntp-article-cache-test-{cache_id}"))
            .with_policy(HybridCachePolicy::WriteOnEviction)
            .memory(memory_capacity_usize)
            .with_shards(1)
            .with_eviction_config(LruConfig {
                high_priority_pool_ratio: 0.1,
            })
            .with_weighter(|key: &String, value| hybrid_entry_weight(key, value))
            .storage()
            .with_io_engine_config(Box::new(NoopIoEngineConfig) as Box<dyn foyer::IoEngineConfig>);

        let cache = builder.build().await?;

        let config = HybridCacheConfig {
            memory_capacity,
            disk_capacity: 0, // No disk in memory-only mode
            disk_path: std::path::PathBuf::new(),
            ttl: Duration::from_secs(3600),
            compression: CompressionCodec::None,
            shards: 1,
        };

        Ok(Self {
            cache,
            recent_missing: RecentMissingAvailability::new(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            disk_hits: AtomicU64::new(0),
            config,
            ttl_millis: ttl::CacheTtlMillis::new(3600 * 1000), // 1 hour in milliseconds
            availability_epoch: AvailabilityLayout::synthetic(crate::cache::MAX_BACKENDS)
                .availability_epoch(),
            layout: AvailabilityLayout::synthetic(crate::cache::MAX_BACKENDS),
            yenc_validation: YencValidation::Enabled,
            mutation_locks: KeyedMutationLocks::new(),
        })
    }

    /// Create a real psync-backed foyer disk cache with compact 1 MiB blocks for fast tests.
    pub(crate) async fn new_disk_for_test(
        config: HybridCacheConfig,
        availability_layout: AvailabilityLayout,
    ) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&config.disk_path)?;
        let disk_capacity_usize: usize = config.disk_capacity.try_into()?;
        let memory_capacity_usize: usize = config.memory_capacity.try_into()?;
        let device = FsDeviceBuilder::new(&config.disk_path)
            .with_capacity(disk_capacity_usize)
            .build()?;
        let foyer_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .thread_name("foyer-test-io")
            .enable_all()
            .build()?;
        let cache = HybridCacheBuilder::new()
            .with_name(HYBRID_CACHE_NAME)
            .with_policy(HybridCachePolicy::WriteOnInsertion)
            .memory(memory_capacity_usize)
            .with_shards(config.shards)
            .with_eviction_config(LruConfig {
                high_priority_pool_ratio: 0.1,
            })
            .with_weighter(|key: &String, value| hybrid_entry_weight(key, value))
            .storage()
            .with_io_engine_config(PsyncIoEngineConfig::new())
            .with_engine_config(
                BlockEngineConfig::new(device)
                    .with_block_size(1024 * 1024)
                    .with_indexer_shards(1)
                    .with_flushers(1)
                    .with_reclaimers(1),
            )
            .with_recover_mode(RecoverMode::Quiet)
            .with_spawner(Spawner::from(foyer_runtime))
            .build()
            .await?;

        let ttl_millis = ttl::CacheTtlMillis::from_duration(config.ttl);
        Ok(Self {
            cache,
            recent_missing: RecentMissingAvailability::new(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            disk_hits: AtomicU64::new(0),
            config,
            ttl_millis,
            availability_epoch: availability_layout.availability_epoch(),
            layout: availability_layout,
            yenc_validation: YencValidation::Enabled,
            mutation_locks: KeyedMutationLocks::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    //! Cache-level integration tests for `HybridArticleCache`
    //!
    use super::*;

    #[test]
    fn hybrid_weight_includes_key_metadata_and_payload_framing() {
        let missing = DiskCachedArticle::missing(super::ttl::CacheTier::new(0));
        let article = DiskCachedArticle::from_unframed_ingest_for_test(
            crate::cache::CacheIngestResponse::from(
                b"220 1 <weight@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".as_slice(),
            ),
            super::ttl::CacheTier::new(0),
        )
        .expect("valid cache entry");

        let short_key = String::from("a");
        let long_key = String::from("a-long-message-id");
        let missing_weight = hybrid_entry_weight(&short_key, &missing);

        assert_eq!(
            missing_weight,
            size_of::<String>()
                + short_key.capacity()
                + size_of::<DiskCachedArticle>()
                + missing.encoded_len()
        );
        assert!(hybrid_entry_weight(&long_key, &missing) > missing_weight);
        assert!(hybrid_entry_weight(&short_key, &article) > missing_weight);

        let mut overallocated_key = String::from("a");
        overallocated_key.reserve(128);
        assert!(hybrid_entry_weight(&overallocated_key, &missing) > missing_weight);
    }

    fn metadata_sample(index: usize) -> DiskCachedArticle {
        let tier = super::ttl::CacheTier::new(0);
        match index % 3 {
            0 => DiskCachedArticle::missing(tier),
            1 => DiskCachedArticle::availability_only(super::CacheableStatusCode::Missing, tier),
            _ => DiskCachedArticle::stat(tier),
        }
    }

    fn metadata_unit_weight() -> usize {
        let key = "meta-0000".to_string();
        (0..3)
            .map(|index| hybrid_entry_weight(&key, &metadata_sample(index)))
            .max()
            .expect("three metadata samples")
    }

    /// Inserts enough positive-weight metadata to force eviction.
    ///
    /// Proves a mix of missing, availability-only, and STAT entries stays inside
    /// the memory budget. Does not measure process RSS or the disk tier.
    #[tokio::test]
    async fn metadata_entries_stay_within_memory_capacity() {
        let unit = metadata_unit_weight();
        let capacity = unit.saturating_mul(4);
        let cache = HybridArticleCache::new_memory_only(capacity as u64)
            .await
            .expect("memory cache");
        let inserted = 48;

        for index in 0..inserted {
            let key = format!("meta-{index:04}");
            cache.cache.insert(key, metadata_sample(index));
        }

        let entries = cache.cache.memory().entries();
        let usage = cache.cache.memory().usage();
        assert!(entries > 0, "metadata should be admitted");
        assert!(
            entries < inserted,
            "metadata count {entries} should be bounded below {inserted}"
        );
        assert!(
            usage <= capacity,
            "weighted usage {usage} exceeded capacity {capacity}"
        );
        assert!(
            entries <= capacity / unit,
            "entries {entries} exceed capacity/unit {}",
            capacity / unit
        );
    }

    /// Each metadata variant is retained when the budget can hold all three.
    #[tokio::test]
    async fn each_metadata_type_is_admitted() {
        let cache = HybridArticleCache::new_memory_only(1 << 20)
            .await
            .expect("memory cache");

        for index in 0..3 {
            cache
                .cache
                .insert(format!("kind-{index}"), metadata_sample(index));
        }

        assert_eq!(cache.cache.memory().entries(), 3);
    }

    /// Expired missing, availability-only, and STAT entries keep their weight until pressure evicts them.
    #[tokio::test]
    async fn expired_metadata_is_reclaimed_under_pressure() {
        let unit = metadata_unit_weight();
        let capacity = unit.saturating_mul(3);
        let cache = HybridArticleCache::new_memory_only(capacity as u64)
            .await
            .expect("memory cache");

        for index in 0..3 {
            let mut expired = metadata_sample(index);
            expired.timestamp = super::ttl::CacheTimestampMillis::new(0);
            cache.cache.insert(format!("old-{index}"), expired);
        }

        let occupied = cache.cache.memory().usage();
        assert!(
            occupied > 0,
            "expired metadata must not be free in the memory budget"
        );

        for index in 0..24 {
            cache
                .cache
                .insert(format!("new-{index:04}"), metadata_sample(index));
        }

        assert!(cache.cache.memory().usage() <= capacity);
        assert!(cache.cache.memory().entries() <= capacity / unit);
        for index in 0..3 {
            let still_present = cache
                .cache
                .get(&format!("old-{index}"))
                .await
                .expect("cache get")
                .is_some();
            assert!(
                !still_present,
                "expired metadata old-{index} should be evicted under pressure"
            );
        }
    }

    #[test]
    fn hybrid_cache_name_cold_invalidates_old_disk_formats() {
        assert_eq!(HYBRID_CACHE_NAME, "nntp-article-cache-v4");
    }

    #[tokio::test]
    async fn test_hybrid_cache_basic() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();

        // Insert an article
        let msg_id = MessageId::from_borrowed("<test123@example.com>").unwrap();
        let buffer = b"220 0 <test123@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".to_vec();
        cache
            .upsert_unframed_ingest(msg_id, buffer.clone(), BackendId::from_index(0), 0.into())
            .await;

        // Retrieve it
        let msg_id = MessageId::from_borrowed("<test123@example.com>").unwrap();
        let entry = cache.get(&msg_id).await.unwrap();
        let response = entry
            .cached_response_for(crate::protocol::RequestKind::Article, msg_id.as_str())
            .unwrap();
        let mut rendered = Vec::with_capacity(response.wire_len().get());
        response.write_to(&mut rendered).await.unwrap();
        assert_eq!(rendered, buffer);
        assert!(entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));

        // Check stats
        let stats = cache.stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 0);

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_hybrid_cache_availability_tracking() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();

        // Record a 430 response
        let msg_id = MessageId::from_borrowed("<missing@example.com>").unwrap();
        cache
            .record_availability_missing(msg_id, AvailabilitySlot::new(0).unwrap())
            .await;

        // Check availability
        let msg_id = MessageId::from_borrowed("<missing@example.com>").unwrap();
        let entry = cache.get(&msg_id).await.unwrap();
        assert_eq!(
            entry.payload_len().get(),
            0,
            "missing hybrid cache entries must not retain response payload bytes"
        );
        assert!(!entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_hybrid_cached_430_prevents_same_backend_success_token() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();
        let msg_id = MessageId::from_borrowed("<hybrid-permanent-missing@example.com>").unwrap();
        let backend = BackendId::from_index(0);
        let buffer =
            b"220 0 <hybrid-permanent-missing@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n"
                .to_vec();

        cache
            .record_availability_missing(msg_id, AvailabilitySlot::new(backend.as_index()).unwrap())
            .await;

        let msg_id = MessageId::from_borrowed("<hybrid-permanent-missing@example.com>").unwrap();
        let entry = cache.get(&msg_id).await.unwrap();
        assert!(
            entry
                .availability()
                .is_missing_slot(AvailabilitySlot::new(backend.as_index()).unwrap()),
            "cached 430 must not produce an eligible success token"
        );

        let msg_id = MessageId::from_borrowed("<hybrid-permanent-missing@example.com>").unwrap();
        cache
            .upsert_unframed_ingest(msg_id, buffer, backend, 0.into())
            .await;

        let msg_id = MessageId::from_borrowed("<hybrid-permanent-missing@example.com>").unwrap();
        let entry = cache.get(&msg_id).await.unwrap();
        assert_eq!(entry.status_code(), StatusCode::new(430));
        assert!(!entry.should_try_slot(AvailabilitySlot::new(backend.as_index()).unwrap()));
        assert_eq!(entry.payload_len().get(), 0);

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_hybrid_expired_missing_does_not_block_successful_upsert() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();
        let msg_id = MessageId::from_borrowed("<expired-missing-upsert@example.com>").unwrap();
        let key = msg_id.without_brackets().to_string();
        let backend = BackendId::from_index(0);
        let mut expired = DiskCachedArticle::missing(super::ttl::CacheTier::new(0));
        expired.record_availability_missing(AvailabilitySlot::new(backend.as_index()).unwrap());
        expired.timestamp = super::ttl::CacheTimestampMillis::new(0);
        cache.cache.insert(key, expired);

        let buffer =
            b"220 0 <expired-missing-upsert@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n"
                .to_vec();
        cache
            .upsert_unframed_ingest(msg_id, buffer.clone(), backend, 0.into())
            .await;

        let msg_id = MessageId::from_borrowed("<expired-missing-upsert@example.com>").unwrap();
        let entry = cache
            .get(&msg_id)
            .await
            .expect("successful fetch should replace expired missing metadata");
        assert_eq!(entry.status_code(), StatusCode::new(220));
        assert!(entry.should_try_slot(AvailabilitySlot::new(backend.as_index()).unwrap()));
        let response = entry
            .cached_response_for(crate::protocol::RequestKind::Article, msg_id.as_str())
            .expect("replacement should store a complete article response");
        let mut rendered = Vec::with_capacity(response.wire_len().get());
        response.write_to(&mut rendered).await.unwrap();
        assert_eq!(rendered, buffer);

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_hybrid_expired_missing_does_not_block_status_record() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();
        let msg_id = MessageId::from_borrowed("<expired-missing-status@example.com>").unwrap();
        let key = msg_id.without_brackets().to_string();
        let backend = BackendId::from_index(0);
        let mut expired = DiskCachedArticle::missing(super::ttl::CacheTier::new(0));
        expired.record_availability_missing(AvailabilitySlot::new(backend.as_index()).unwrap());
        expired.timestamp = super::ttl::CacheTimestampMillis::new(0);
        cache.cache.insert(key, expired);

        cache
            .record_has_status(
                msg_id,
                StatusCode::new(223),
                backend,
                super::ttl::CacheTier::new(0),
            )
            .await;

        let msg_id = MessageId::from_borrowed("<expired-missing-status@example.com>").unwrap();
        let entry = cache
            .get(&msg_id)
            .await
            .expect("successful status should replace expired missing metadata");
        assert_eq!(entry.status_code(), StatusCode::new(223));
        assert!(entry.should_try_slot(AvailabilitySlot::new(backend.as_index()).unwrap()));
        assert_eq!(entry.payload_len().get(), 0);

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_hybrid_record_missing_replaces_expired_entry() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();
        let msg_id = MessageId::from_borrowed("<expired-record-missing@example.com>").unwrap();
        let key = msg_id.without_brackets().to_string();
        let backend = BackendId::from_index(0);
        let mut expired = DiskCachedArticle::from_unframed_ingest_for_test(
            crate::cache::CacheIngestResponse::from(
                b"220 0 <expired-record-missing@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n"
                    .as_slice(),
            ),
            super::ttl::CacheTier::new(0),
        )
        .expect("valid cache entry");
        expired.timestamp = super::ttl::CacheTimestampMillis::new(0);
        cache.cache.insert(key, expired);

        cache
            .record_availability_missing(msg_id, AvailabilitySlot::new(backend.as_index()).unwrap())
            .await;

        let msg_id = MessageId::from_borrowed("<expired-record-missing@example.com>").unwrap();
        let entry = cache
            .get(&msg_id)
            .await
            .expect("fresh missing fact should replace expired payload");
        assert_eq!(entry.status_code(), StatusCode::new(430));
        assert!(!entry.should_try_slot(AvailabilitySlot::new(backend.as_index()).unwrap()));
        assert_eq!(entry.payload_len().get(), 0);

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_hybrid_records_mixed_availability_facts() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();
        let msg_id = MessageId::from_borrowed("<mixed@example.com>").unwrap();
        cache
            .record_availability_missing(msg_id, AvailabilitySlot::new(0).unwrap())
            .await;
        let msg_id = MessageId::from_borrowed("<mixed@example.com>").unwrap();
        cache
            .record_has_status(
                msg_id,
                StatusCode::new(223),
                BackendId::from_index(1),
                super::ttl::CacheTier::new(0),
            )
            .await;

        let msg_id = MessageId::from_borrowed("<mixed@example.com>").unwrap();
        let entry = cache
            .get(&msg_id)
            .await
            .expect("mixed facts should create a status-only entry");
        assert_eq!(entry.status_code(), StatusCode::new(223));
        assert_eq!(entry.payload_len().get(), 0);
        assert!(!entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_hybrid_missing_fact_preserves_existing_payload() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();
        let msg_id = MessageId::from_borrowed("<mixed-payload@example.com>").unwrap();
        let buffer =
            b"220 0 <mixed-payload@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".to_vec();
        cache
            .upsert_unframed_ingest(msg_id, buffer.clone(), BackendId::from_index(1), 0.into())
            .await;

        let msg_id = MessageId::from_borrowed("<mixed-payload@example.com>").unwrap();
        cache
            .record_availability_missing(msg_id, AvailabilitySlot::new(0).unwrap())
            .await;

        let msg_id = MessageId::from_borrowed("<mixed-payload@example.com>").unwrap();
        let entry = cache
            .get(&msg_id)
            .await
            .expect("payload entry should remain cached");
        let response = entry
            .cached_response_for(crate::protocol::RequestKind::Article, msg_id.as_str())
            .expect("missing fact must not replace payload with status-only entry");
        let mut rendered = Vec::with_capacity(response.wire_len().get());
        response.write_to(&mut rendered).await.unwrap();
        assert_eq!(rendered, buffer);
        assert!(!entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn test_hybrid_complete_payload_replaces_larger_metadata() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();
        let msg_id = MessageId::from_borrowed("<complete-replaces-metadata@example.com>").unwrap();
        let head = b"221 0 <complete-replaces-metadata@example.com>\r\nSubject: A very long header value that should not block a later body\r\nX-Test: metadata only\r\n.\r\n".to_vec();
        let body = b"222 0 <complete-replaces-metadata@example.com>\r\nbody\r\n.\r\n".to_vec();

        cache
            .upsert_unframed_ingest(msg_id, head, BackendId::from_index(0), 0.into())
            .await;

        let msg_id = MessageId::from_borrowed("<complete-replaces-metadata@example.com>").unwrap();
        cache
            .upsert_unframed_ingest(msg_id, body.clone(), BackendId::from_index(1), 0.into())
            .await;

        let msg_id = MessageId::from_borrowed("<complete-replaces-metadata@example.com>").unwrap();
        let entry = cache
            .get(&msg_id)
            .await
            .expect("body entry should be cached");
        assert!(entry.is_complete_article());
        assert!(
            entry
                .cached_response_for(crate::protocol::RequestKind::Body, msg_id.as_str())
                .is_some(),
            "HEAD and BODY for the same message should merge into an article"
        );
        assert!(entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn rejected_body_keeps_its_cache_time_and_article_replaces_it() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();
        let msg_id = MessageId::from_borrowed("<hybrid-replace-body@example.com>").unwrap();
        let key = msg_id.without_brackets().to_string();
        let mut body = DiskCachedArticle::from_unframed_ingest_for_test(
            b"222 0 <hybrid-replace-body@example.com>\r\nBody content that is long enough\r\n.\r\n"
                .to_vec()
                .into(),
            super::ttl::CacheTier::new(0),
        )
        .expect("body ingest");
        // Still inside the one-hour memory-only TTL. An ancient timestamp is
        // expired and is replaced outright.
        let stored_at = super::ttl::now_millis().saturating_sub(60_000);
        body.timestamp = super::ttl::CacheTimestampMillis::new(stored_at);
        cache.cache.insert(key, body);

        cache
            .upsert_unframed_ingest(
                msg_id,
                b"222 0 <hybrid-replace-body@example.com>\r\nBody content that is long enough\r\n.\r\n"
                    .to_vec(),
                BackendId::from_index(0),
                0.into(),
            )
            .await;
        let msg_id = MessageId::from_borrowed("<hybrid-replace-body@example.com>").unwrap();
        let kept = cache.get(&msg_id).await.expect("equal-length body stays");
        assert_eq!(kept.timestamp.get(), stored_at);

        cache
            .upsert_unframed_ingest(
                msg_id,
                b"222 0 <hybrid-replace-body@example.com>\r\nshort\r\n.\r\n".to_vec(),
                BackendId::from_index(0),
                0.into(),
            )
            .await;
        let msg_id = MessageId::from_borrowed("<hybrid-replace-body@example.com>").unwrap();
        let kept = cache.get(&msg_id).await.expect("body stays cached");
        assert_eq!(kept.timestamp.get(), stored_at);
        assert!(!kept.is_complete_article());

        cache
            .upsert_unframed_ingest(
                msg_id,
                b"220 0 <hybrid-replace-body@example.com>\r\nSubject: T\r\n\r\nHi\r\n.\r\n"
                    .to_vec(),
                BackendId::from_index(0),
                0.into(),
            )
            .await;
        let msg_id = MessageId::from_borrowed("<hybrid-replace-body@example.com>").unwrap();
        let replaced = cache.get(&msg_id).await.expect("article replaced body");
        assert!(replaced.is_complete_article());
        assert_ne!(replaced.timestamp.get(), stored_at);

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn empty_body_replaces_missing_marker_from_another_backend() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();
        let msg_id = MessageId::from_borrowed("<hybrid-empty-body@example.com>").unwrap();
        cache
            .record_availability_missing(msg_id, AvailabilitySlot::new(0).unwrap())
            .await;

        let msg_id = MessageId::from_borrowed("<hybrid-empty-body@example.com>").unwrap();
        cache
            .upsert_unframed_ingest(
                msg_id,
                b"222 0 <hybrid-empty-body@example.com>\r\n.\r\n".to_vec(),
                BackendId::from_index(1),
                0.into(),
            )
            .await;

        let msg_id = MessageId::from_borrowed("<hybrid-empty-body@example.com>").unwrap();
        let entry = cache.get(&msg_id).await.expect("empty body is cached");
        assert!(
            entry
                .cached_response_for(crate::protocol::RequestKind::Body, msg_id.as_str())
                .is_some()
        );
        assert!(!entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn display_stats_reports_live_memory_usage_instead_of_capacity() {
        use super::super::CacheStatsProvider;

        let capacity = 1024 * 1024;
        let cache = HybridArticleCache::new_memory_only(capacity).await.unwrap();

        let empty_display = cache.display_stats();
        assert_eq!(empty_display.entry_count, 0);
        assert_eq!(empty_display.size_bytes, 0);

        let msg_id = MessageId::from_borrowed("<hybrid-display-usage@example.com>").unwrap();
        let buffer =
            b"220 0 <hybrid-display-usage@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n"
                .to_vec();
        cache
            .upsert_unframed_ingest(msg_id, buffer, BackendId::from_index(0), 0.into())
            .await;

        let populated_stats = cache.stats();
        let populated_display = cache.display_stats();
        assert_eq!(
            populated_display.entry_count,
            populated_stats.memory_entries
        );
        assert_eq!(populated_display.size_bytes, populated_stats.memory_used);
        assert!(populated_display.entry_count >= 1);
        assert!(populated_display.size_bytes > 0);
        assert!(populated_display.size_bytes < capacity);

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn keyed_mutation_locks_do_not_stall_same_shard_keys_and_clean_up() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();

        let key_a = "key-a@example.com";
        let target_shard = KeyedMutationLocks::shard_index(key_a);
        let key_b = (0..1000)
            .map(|i| format!("key-b-{i}@example.com"))
            .find(|candidate| KeyedMutationLocks::shard_index(candidate) == target_shard)
            .expect("find colliding key on same shard");

        // Hold the per-key mutation lock for key_a (simulating slow foyer disk I/O).
        let guard_a = cache.mutation_locks.lock(key_a).await;
        assert_eq!(cache.mutation_locks.len(), 1);

        let msg_b_str = format!("<{key_b}>");
        let msg_b = MessageId::from_borrowed(&msg_b_str).unwrap();
        let slot0 = AvailabilitySlot::new(0).unwrap();
        tokio::time::timeout(
            Duration::from_millis(250),
            cache.record_availability_missing(msg_b, slot0),
        )
        .await
        .expect("unrelated key sharing a shard must not stall behind key_a");

        // Dropping a cancelled waiter on key_a must not leak its map entry either.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), cache.mutation_locks.lock(key_a))
                .await
                .is_err()
        );

        drop(guard_a);
        assert_eq!(
            cache.mutation_locks.len(),
            0,
            "per-key lock map entries must be cleaned up when holders drop"
        );

        let msg_b = MessageId::from_borrowed(&msg_b_str).unwrap();
        let entry = cache.get(&msg_b).await.expect("key_b missing fact stored");
        assert!(!entry.should_try_slot(slot0));

        cache.close().await.unwrap();
    }

    #[tokio::test]
    async fn hybrid_rejects_mismatched_message_id_and_corrupt_yenc() {
        let cache = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap();
        let requested = MessageId::from_borrowed("<hybrid-req@example.com>").unwrap();
        let backend = BackendId::from_index(0);

        cache
            .upsert_unframed_ingest(
                requested,
                b"222 0 <hybrid-other@example.com>\r\nWrong\r\n.\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        let requested = MessageId::from_borrowed("<hybrid-req@example.com>").unwrap();
        assert!(cache.get(&requested).await.is_none());

        let bad_yenc_id = MessageId::from_borrowed("<hybrid-bad-yenc@example.com>").unwrap();
        let bad_yenc = b"222 0 <hybrid-bad-yenc@example.com>\r\n\
=ybegin line=128 size=12 name=test.txt\r\n\
r\x8f\x96\x96\x99VJ\xa3o\x98\x8dK\r\n\
=yend size=12 crc32=deadbeef\r\n\
.\r\n";
        cache
            .upsert_unframed_ingest(bad_yenc_id, bad_yenc.to_vec(), backend, 0.into())
            .await;
        let bad_yenc_id = MessageId::from_borrowed("<hybrid-bad-yenc@example.com>").unwrap();
        assert!(cache.get(&bad_yenc_id).await.is_none());

        // Valid HEAD + mismatched BODY must not merge into ARTICLE.
        let merge_id = MessageId::from_borrowed("<hybrid-merge@example.com>").unwrap();
        cache
            .upsert_unframed_ingest(
                merge_id,
                b"221 0 <hybrid-merge@example.com>\r\nSubject: H\r\n.\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        let merge_id = MessageId::from_borrowed("<hybrid-merge@example.com>").unwrap();
        cache
            .upsert_unframed_ingest(
                merge_id,
                b"222 0 <hybrid-wrong@example.com>\r\nWrong body\r\n.\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        let merge_id = MessageId::from_borrowed("<hybrid-merge@example.com>").unwrap();
        let entry = cache.get(&merge_id).await.expect("HEAD stays cached");
        assert!(!entry.is_complete_article());
        assert!(
            entry
                .cached_response_for(crate::protocol::RequestKind::Body, merge_id.as_str())
                .is_none()
        );

        // When yEnc validation is disabled, corrupt yEnc is allowed.
        let lenient = HybridArticleCache::new_memory_only(1024 * 1024)
            .await
            .unwrap()
            .with_yenc_validation(YencValidation::Disabled);
        let lenient_id = MessageId::from_borrowed("<hybrid-bad-yenc@example.com>").unwrap();
        lenient
            .upsert_unframed_ingest(lenient_id, bad_yenc.to_vec(), backend, 0.into())
            .await;
        let lenient_id = MessageId::from_borrowed("<hybrid-bad-yenc@example.com>").unwrap();
        assert!(lenient.get(&lenient_id).await.is_some());

        lenient.close().await.unwrap();
        cache.close().await.unwrap();
    }
}
