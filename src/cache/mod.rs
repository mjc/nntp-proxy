//! Article availability and payload caching.
//!
//! The cache records `430` responses to avoid retrying known misses. It can
//! also retain article payloads to serve cache hits. Availability tracking
//! remains active when payload storage is disabled. `[cache.disk]` adds a disk
//! tier when article bodies are being retained.
//!
//! The `ArticleAvailability` type is a negative bitset for authoritative `430`
//! facts. Cache entries use it to track provider misses across requests, and
//! each retry loop uses a separate copy to track misses for its request.
//!
//! ## Cache Implementations
//!
//! - [`ArticleCache`] - In-memory body cache using moka when article bodies stay in memory
//! - [`HybridArticleCache`] - Memory + disk cache using foyer (when `[cache.disk]` configured)
//! - [`UnifiedCache`] - Enum that wraps availability-only, memory, or hybrid cache modes

mod article;
mod availability;
mod availability_identity;
mod availability_index;
mod hybrid;
mod hybrid_codec;
pub mod ttl;

#[cfg(test)]
mod mock_hybrid;

pub use article::{ArticleCache, CachedArticle};
pub use availability::{ArticleAvailability, BackendStatus, MAX_BACKENDS};
pub(crate) use availability_identity::{AvailabilityIdentity, AvailabilityLayout};
pub use availability_identity::{AvailabilityMask, AvailabilitySlot};
pub use availability_index::AvailabilityIndex;
pub use hybrid::{HybridArticleCache, HybridCacheConfig, HybridCacheStats};

use crate::protocol::StatusCode;
use crate::types::{BackendId, MessageId};
use smallvec::SmallVec;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const CACHE_UPDATE_CONCURRENCY: usize = 64;

/// Retention policy represented by a unified cache implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePayloadPolicy {
    /// Keep availability metadata but discard response payloads.
    AvailabilityOnly,
    /// Retain cacheable response payloads as well as availability metadata.
    StoreBodies,
}

impl CachePayloadPolicy {
    #[must_use]
    pub const fn stores_payloads(self) -> bool {
        matches!(self, Self::StoreBodies)
    }
}

/// Owned response storage passed across the async cache ingest boundary.
///
/// Hot-path code should hand off one of these owned forms directly instead of
/// flattening into a fresh `Vec<u8>` before spawning cache work.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum CacheIngestResponse {
    Owned(Box<[u8]>),
    Pooled(crate::pool::PooledBuffer),
    Chunked(crate::pool::ChunkedResponse),
    /// A framer-owned capture with an established cache payload boundary.
    FramedChunked(FramedChunkedResponse),
    Inline(SmallVec<[u8; 128]>),
}

/// Retained cache input whose response boundary was established before it
/// crossed the asynchronous cache-ingest boundary.
#[derive(Debug)]
pub struct FramedChunkedResponse {
    state: crate::protocol::ArticleState<
        crate::protocol::FramedArticleState<crate::pool::ChunkedResponse>,
    >,
    status_line_end: crate::protocol::StatusLineEnd,
    payload_end: CachePayloadEnd,
}

/// Exclusive end of the cache payload within its captured response.
///
/// This is a cache-codec coordinate, not a generic response content end: for
/// multiline captures it excludes the wire terminator while preserving the
/// payload's final CRLF. The framer establishes it before handing the capture
/// across the cache boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CachePayloadEnd(usize);

impl CachePayloadEnd {
    pub(crate) fn new(end: usize, response_len: usize) -> Option<Self> {
        (end <= response_len).then_some(Self(end))
    }

    pub(crate) const fn as_usize(self) -> usize {
        self.0
    }
}

impl FramedChunkedResponse {
    pub(crate) fn from_article_state(
        state: crate::protocol::ArticleState<
            crate::protocol::FramedArticleState<crate::pool::ChunkedResponse>,
        >,
    ) -> Self {
        let framed = state.into_inner();
        let status_line_end = framed.status_line_end();
        let payload_end = CachePayloadEnd::new(framed.content_end().get(), framed.bytes().len())
            .expect("framer established an in-bounds cache payload boundary");
        Self {
            state: crate::protocol::ArticleState::new(framed),
            status_line_end,
            payload_end,
        }
    }

    pub(crate) const fn status(&self) -> StatusCode {
        self.state.status()
    }

    pub(crate) fn status_line_matches_message_id(
        &self,
        requested: &MessageId<'_>,
    ) -> Result<(), Option<String>> {
        let status = self.state.status();
        let line_end = self.state.bytes().len().min(self.status_line_end.get());
        let mut status_line = SmallVec::<[u8; 128]>::new();
        self.state
            .bytes()
            .copy_prefix_into(line_end, &mut status_line);
        article::verify_status_line_message_id(&status_line, status, requested)
    }

    pub(crate) async fn write_to<W>(&self, writer: &mut W) -> std::io::Result<()>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        use tokio::io::AsyncWriteExt;

        for chunk in self.state.iter_chunks() {
            writer.write_all(chunk).await?;
        }
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.state.bytes().len()
    }
}

impl CacheIngestResponse {
    pub(crate) fn status_line_matches_message_id(
        &self,
        requested: &MessageId<'_>,
    ) -> Result<(), Option<String>> {
        match self {
            Self::Owned(buf) => article::verify_response_message_id(buf, requested),
            Self::Pooled(buf) => article::verify_response_message_id(buf.as_ref(), requested),
            Self::Chunked(buf) => {
                let mut prefix = SmallVec::<[u8; 128]>::new();
                let probe_len = buf.len().min(crate::protocol::MAX_COMMAND_LINE_OCTETS);
                buf.copy_prefix_into(probe_len, &mut prefix);
                article::verify_response_message_id(&prefix, requested)
            }
            Self::FramedChunked(buf) => buf.status_line_matches_message_id(requested),
            Self::Inline(buf) => article::verify_response_message_id(buf, requested),
        }
    }

    #[must_use]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Owned(buf) => buf.len(),
            Self::Pooled(buf) => buf.len(),
            Self::Chunked(buf) => buf.len(),
            Self::FramedChunked(buf) => buf.state.bytes().len(),
            Self::Inline(buf) => buf.len(),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_framed_article(
        state: crate::protocol::ArticleState<
            crate::protocol::FramedArticleState<crate::pool::ChunkedResponse>,
        >,
    ) -> Self {
        Self::FramedChunked(FramedChunkedResponse::from_article_state(state))
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn status_code(&self) -> Option<StatusCode> {
        match self {
            Self::Owned(buf) => StatusCode::parse(buf),
            Self::Pooled(buf) => StatusCode::parse(buf.as_ref()),
            Self::Chunked(buf) => {
                let mut prefix = SmallVec::<[u8; 128]>::new();
                buf.copy_prefix_into(3, &mut prefix);
                StatusCode::parse(&prefix)
            }
            Self::FramedChunked(buf) => Some(buf.state.status()),
            Self::Inline(buf) => StatusCode::parse(buf),
        }
    }
}

#[cfg(test)]
impl PartialEq for CacheIngestResponse {
    fn eq(&self, other: &Self) -> bool {
        fn chunks<'a>(buf: &'a CacheIngestResponse) -> Box<dyn Iterator<Item = &'a [u8]> + 'a> {
            match buf {
                CacheIngestResponse::Owned(v) => Box::new(std::iter::once(v.as_ref())),
                CacheIngestResponse::Pooled(v) => Box::new(std::iter::once(v.as_ref())),
                CacheIngestResponse::Chunked(v) => Box::new(v.iter_chunks()),
                CacheIngestResponse::FramedChunked(v) => Box::new(v.state.iter_chunks()),
                CacheIngestResponse::Inline(v) => Box::new(std::iter::once(v.as_slice())),
            }
        }

        if self.len() != other.len() {
            return false;
        }

        let left = chunks(self).flat_map(|chunk| chunk.iter().copied());
        let mut right = chunks(other).flat_map(|chunk| chunk.iter().copied());
        left.eq(&mut right)
    }
}

#[cfg(test)]
impl Eq for CacheIngestResponse {}

impl From<Vec<u8>> for CacheIngestResponse {
    fn from(value: Vec<u8>) -> Self {
        Self::Owned(value.into_boxed_slice())
    }
}

impl From<crate::pool::PooledBuffer> for CacheIngestResponse {
    fn from(value: crate::pool::PooledBuffer) -> Self {
        Self::Pooled(value)
    }
}

impl From<crate::pool::ChunkedResponse> for CacheIngestResponse {
    fn from(value: crate::pool::ChunkedResponse) -> Self {
        Self::Chunked(value)
    }
}

impl From<SmallVec<[u8; 128]>> for CacheIngestResponse {
    fn from(value: SmallVec<[u8; 128]>) -> Self {
        Self::Inline(value)
    }
}

impl From<&[u8]> for CacheIngestResponse {
    fn from(value: &[u8]) -> Self {
        if value.len() <= 128 {
            Self::Inline(SmallVec::<[u8; 128]>::from_slice(value))
        } else {
            Self::Owned(value.into())
        }
    }
}

impl<const N: usize> From<&[u8; N]> for CacheIngestResponse {
    fn from(value: &[u8; N]) -> Self {
        Self::from(value.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_ingest_response_equality_spans_storage_forms() {
        let bytes = b"220 0 <test@example.com>\r\nBody\r\n.\r\n";
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(1024).unwrap(), 1)
                .with_capture_pool(8, 4);

        let mut pooled = pool.acquire();
        pooled.copy_from_slice(bytes);

        let mut chunked = crate::pool::ChunkedResponse::default();
        chunked.extend_from_slice(&pool, bytes);

        let small = SmallVec::<[u8; 128]>::from_slice(bytes);

        assert_eq!(
            CacheIngestResponse::Owned(bytes.to_vec().into_boxed_slice()),
            CacheIngestResponse::Pooled(pooled)
        );
        assert_eq!(
            CacheIngestResponse::Chunked(chunked),
            CacheIngestResponse::Inline(small)
        );
    }

    #[test]
    fn cache_ingest_response_status_code_spans_storage_forms() {
        let bytes = b"220 0 <test@example.com>\r\nBody\r\n.\r\n";
        let pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(1024).unwrap(), 1)
                .with_capture_pool(8, 4);

        let mut pooled = pool.acquire();
        pooled.copy_from_slice(bytes);

        let mut chunked = crate::pool::ChunkedResponse::default();
        chunked.extend_from_slice(&pool, bytes);

        let small = SmallVec::<[u8; 128]>::from_slice(bytes);

        assert_eq!(
            CacheIngestResponse::Owned(bytes.to_vec().into_boxed_slice()).status_code(),
            Some(StatusCode::new(220))
        );
        assert_eq!(
            CacheIngestResponse::Pooled(pooled).status_code(),
            Some(StatusCode::new(220))
        );
        assert_eq!(
            CacheIngestResponse::Chunked(chunked).status_code(),
            Some(StatusCode::new(220))
        );
        assert_eq!(
            CacheIngestResponse::Inline(small).status_code(),
            Some(StatusCode::new(220))
        );
    }

    #[test]
    fn cache_ingest_response_from_short_slice_uses_inline_storage() {
        let buffer = CacheIngestResponse::from(b"223\r\n".as_slice());

        assert!(matches!(buffer, CacheIngestResponse::Inline(_)));
        assert_eq!(buffer.status_code(), Some(StatusCode::new(223)));
    }

    #[test]
    fn cache_ingest_response_from_large_slice_stores_owned_slice() {
        let bytes = [b'x'; 129];

        let buffer = CacheIngestResponse::from(bytes.as_slice());

        assert!(matches!(buffer, CacheIngestResponse::Owned(_)));
    }

    #[test]
    fn cache_ingest_response_from_vec_stores_tight_owned_slice() {
        let buffer = CacheIngestResponse::from(Vec::from(&b"220 1 <tight@example>\r\n.\r\n"[..]));

        assert!(matches!(buffer, CacheIngestResponse::Owned(_)));
        assert_eq!(buffer.status_code(), Some(StatusCode::new(220)));
    }

    #[tokio::test]
    async fn unified_cache_records_typed_availability_without_payload() {
        let cache = UnifiedCache::memory(1000, std::time::Duration::from_secs(60));
        let msg_id = MessageId::new("<typed-availability@example>".to_string()).unwrap();
        let backend_id = BackendId::from_index(1);
        let backend = backend_id;

        cache
            .record_backend_has_status(
                msg_id.clone(),
                StatusCode::new(220),
                backend,
                ttl::CacheTier::new(2),
            )
            .await;

        let entry = cache.get(&msg_id).await.expect("entry is recorded");
        assert_eq!(entry.status_code(), StatusCode::new(220));
        assert_eq!(
            entry
                .request_cache_metadata(&entry.availability())
                .payload_kind(),
            crate::protocol::RequestCachePayloadKind::AvailabilityOnly
        );
        assert_eq!(entry.payload_len().get(), 0);
        assert!(!entry.has_availability_info());
        assert_eq!(entry.availability().missing_bits(), 0);
        assert!(entry.should_try_slot(AvailabilitySlot::new(backend_id.as_index()).unwrap()));
    }

    #[tokio::test]
    async fn unified_cache_records_typed_stat_payload_without_wire_buffer() {
        let cache = UnifiedCache::memory(1000, std::time::Duration::from_secs(60));
        let msg_id = MessageId::new("<typed-stat@example>".to_string()).unwrap();
        let backend_id = BackendId::from_index(1);

        cache
            .record_backend_stat(msg_id.clone(), backend_id, ttl::CacheTier::new(2))
            .await;

        let entry = cache.get(&msg_id).await.expect("entry is recorded");
        assert_eq!(entry.status_code(), StatusCode::new(223));
        assert_eq!(
            entry
                .request_cache_metadata(&entry.availability())
                .payload_kind(),
            crate::protocol::RequestCachePayloadKind::Stat
        );
        assert!(
            entry
                .cached_response_for(crate::protocol::RequestKind::Stat, "<typed-stat@example>")
                .is_some()
        );
    }

    #[tokio::test]
    async fn unified_cache_stat_from_status_line_rejects_mismatched_message_id() {
        let cache = UnifiedCache::memory(1000, std::time::Duration::from_secs(60));
        let requested = MessageId::new("<stat-req@example>".to_string()).unwrap();
        let backend_id = BackendId::from_index(0);

        assert!(
            !cache
                .record_backend_stat_from_status_line(
                    requested.clone(),
                    b"223 0 <stat-other@example>\r\n",
                    backend_id,
                    ttl::CacheTier::new(0),
                )
                .await
        );
        assert!(cache.get(&requested).await.is_none());

        assert!(
            cache
                .record_backend_stat_from_status_line(
                    requested.clone(),
                    b"223 42 <stat-req@example> exists\r\n",
                    backend_id,
                    ttl::CacheTier::new(0),
                )
                .await
        );
        assert!(cache.get(&requested).await.is_some());
    }

    #[test]
    fn unified_cache_payload_policy_matches_storage_kind() {
        assert_eq!(
            UnifiedCache::availability(std::time::Duration::from_secs(60)).payload_policy(),
            CachePayloadPolicy::AvailabilityOnly
        );
        assert_eq!(
            UnifiedCache::memory(1000, std::time::Duration::from_secs(60)).payload_policy(),
            CachePayloadPolicy::StoreBodies
        );
    }

    #[test]
    fn cache_update_admission_is_bounded() {
        let cache = UnifiedCache::memory(1000, std::time::Duration::from_secs(60));
        let permits: Vec<_> = (0..CACHE_UPDATE_CONCURRENCY)
            .map(|_| cache.try_acquire_update().expect("slot available"))
            .collect();
        assert!(cache.try_acquire_update().is_none());
        drop(permits);
        assert!(cache.try_acquire_update().is_some());
    }

    #[tokio::test]
    async fn cache_update_barrier_blocks_new_updates_while_held() {
        let cache = UnifiedCache::memory(1000, std::time::Duration::from_secs(60));

        let barrier = cache.wait_for_updates().await;
        assert!(cache.try_acquire_update().is_none());

        drop(barrier);
        assert!(cache.try_acquire_update().is_some());
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

        #[test]
        fn prop_unified_cache_isolates_command_variants_and_preserves_missing_bits(
            ops in proptest::collection::vec((0usize..3usize, 0u8..5u8, 0usize..4usize), 1..=20),
        ) {
            // op kinds:
            //   0 = record_backend_stat (223)
            //   1 = upsert HEAD (221)
            //   2 = upsert BODY (222)
            //   3 = upsert ARTICLE (220)
            //   4 = record_availability_missing(slot)
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let cache = UnifiedCache::memory(1_000_000, std::time::Duration::from_secs(60));
                let tier = ttl::CacheTier::new(0);

                #[derive(Default, Clone, Copy)]
                struct EntryModel {
                    has_stat: bool,
                    has_head: bool,
                    has_body: bool,
                    missing_mask: usize,
                }
                let mut models = [EntryModel::default(); 3];

                for (id_idx, op, slot_idx) in ops {
                    let raw_id = format!("<cache-prop-{id_idx}@example.com>");
                    let msg_id = MessageId::new(raw_id.clone()).unwrap();
                    let backend = BackendId::from_index(slot_idx);
                    let slot = AvailabilitySlot::new(slot_idx).unwrap();

                    let slot_already_missing = models[id_idx].missing_mask & slot.bit() != 0;
                    match op {
                        0 => {
                            cache.record_backend_stat(msg_id.clone(), backend, tier).await;
                            if !slot_already_missing {
                                models[id_idx].has_stat = true;
                            }
                        }
                        1 => {
                            let head = format!("221 0 {raw_id}\r\nSubject: h{id_idx}\r\n.\r\n");
                            cache
                                .upsert_test_response(
                                    msg_id.clone(),
                                    head.into_bytes(),
                                    backend,
                                    tier,
                                )
                                .await;
                            if !slot_already_missing {
                                models[id_idx].has_stat = true;
                                models[id_idx].has_head = true;
                            }
                        }
                        2 => {
                            let body = format!("222 0 {raw_id}\r\nbody-{id_idx}\r\n.\r\n");
                            cache
                                .upsert_test_response(
                                    msg_id.clone(),
                                    body.into_bytes(),
                                    backend,
                                    tier,
                                )
                                .await;
                            if !slot_already_missing {
                                models[id_idx].has_stat = true;
                                models[id_idx].has_body = true;
                            }
                        }
                        3 => {
                            let art = format!(
                                "220 0 {raw_id}\r\nSubject: a{id_idx}\r\n\r\nbody-{id_idx}\r\n.\r\n"
                            );
                            cache
                                .upsert_test_response(
                                    msg_id.clone(),
                                    art.into_bytes(),
                                    backend,
                                    tier,
                                )
                                .await;
                            if !slot_already_missing {
                                models[id_idx].has_stat = true;
                                models[id_idx].has_head = true;
                                models[id_idx].has_body = true;
                            }
                        }
                        _ => {
                            cache
                                .record_availability_missing(msg_id.clone(), slot)
                                .await;
                            models[id_idx].missing_mask |= slot.bit();
                        }
                    }

                    cache.sync().await;
                    let entry = cache.get(&msg_id).await.expect("entry should exist");
                    let m = models[id_idx];

                    assert_eq!(
                        entry
                            .cached_response_for(crate::protocol::RequestKind::Stat, &raw_id)
                            .is_some(),
                        m.has_stat,
                        "STAT cacheability mismatch for {raw_id}"
                    );
                    assert_eq!(
                        entry
                            .cached_response_for(crate::protocol::RequestKind::Head, &raw_id)
                            .is_some(),
                        m.has_head,
                        "HEAD cacheability mismatch for {raw_id}"
                    );
                    assert_eq!(
                        entry
                            .cached_response_for(crate::protocol::RequestKind::Body, &raw_id)
                            .is_some(),
                        m.has_body,
                        "BODY cacheability mismatch for {raw_id}"
                    );
                    assert_eq!(
                        entry
                            .cached_response_for(crate::protocol::RequestKind::Article, &raw_id)
                            .is_some(),
                        m.has_head && m.has_body,
                        "ARTICLE must only be served when both HEAD and BODY sections exist"
                    );

                    // Missing bits recorded on slots must be preserved across subsequent updates
                    // unless overwritten by a positive response on that slot.
                    let avail = entry.availability();
                    for s in 0..4usize {
                        let check_slot = AvailabilitySlot::new(s).unwrap();
                        if m.missing_mask & check_slot.bit() != 0 {
                            assert!(
                                !avail.should_try_slot(check_slot),
                                "recorded 430 slot {s} must remain marked missing"
                            );
                        }
                    }

                    let display = cache.display_stats();
                    assert!(display.hit_rate.is_finite());
                    assert!((0.0..=100.0).contains(&display.hit_rate));
                    assert!(display.disk.is_none());
                }
            });
        }
    }
}

/// Statistics for cache display in TUI
#[derive(Debug, Clone, Default)]
pub struct CacheDisplayStats {
    /// Number of cached entries
    pub entry_count: u64,
    /// Total size in bytes (memory tier for hybrid)
    pub size_bytes: u64,
    /// Cache hit rate as percentage (0.0 to 100.0)
    pub hit_rate: f64,
    /// Disk cache statistics (only for hybrid cache)
    pub disk: Option<DiskDisplayStats>,
}

/// Disk-tier statistics for hybrid cache
#[derive(Debug, Clone, Default)]
pub struct DiskDisplayStats {
    /// Hits served from disk tier
    pub disk_hits: u64,
    /// Percentage of total hits served from disk
    pub disk_hit_rate: f64,
    /// Configured disk capacity in bytes
    pub capacity: u64,
    /// Bytes actually written to disk
    pub bytes_written: u64,
    /// Bytes read from disk
    pub bytes_read: u64,
    /// Number of write I/O operations
    pub write_ios: u64,
    /// Number of read I/O operations
    pub read_ios: u64,
}

/// Trait for getting cache statistics for TUI display
pub trait CacheStatsProvider: Send + Sync {
    /// Get statistics for TUI display
    fn display_stats(&self) -> CacheDisplayStats;
}

impl CacheStatsProvider for ArticleCache {
    fn display_stats(&self) -> CacheDisplayStats {
        CacheDisplayStats {
            entry_count: self.entry_count(),
            size_bytes: self.weighted_size(),
            hit_rate: self.hit_rate(),
            disk: None,
        }
    }
}

impl CacheStatsProvider for AvailabilityIndex {
    fn display_stats(&self) -> CacheDisplayStats {
        CacheDisplayStats {
            entry_count: self.entry_count(),
            size_bytes: self.used_bytes(),
            hit_rate: self.hit_rate(),
            disk: None,
        }
    }
}

impl CacheStatsProvider for HybridArticleCache {
    fn display_stats(&self) -> CacheDisplayStats {
        let stats = self.stats();
        CacheDisplayStats {
            entry_count: stats.memory_entries,
            size_bytes: stats.memory_used,
            hit_rate: stats.hit_rate(),
            disk: Some(DiskDisplayStats {
                disk_hits: stats.disk_hits,
                disk_hit_rate: stats.disk_hit_rate(),
                capacity: stats.disk_capacity,
                bytes_written: stats.disk_write_bytes,
                bytes_read: stats.disk_read_bytes,
                write_ios: stats.disk_write_ios,
                read_ios: stats.disk_read_ios,
            }),
        }
    }
}

/// Unified cache that can be availability-only, memory-only (moka), or hybrid (foyer)
///
/// This enum provides a common interface for all cache implementations,
/// allowing the proxy to switch between availability-only, memory, and disk-backed
/// caching based on configuration.
#[derive(Debug)]
enum UnifiedCacheKind {
    /// Availability-only negative index with exact key matches.
    Availability(AvailabilityIndex),
    /// Memory-only cache using moka
    Memory(ArticleCache),
    /// Hybrid memory+disk cache using foyer
    Hybrid(HybridArticleCache),
}

/// Unified cache facade for the configured cache implementation.
#[derive(Debug)]
pub struct UnifiedCache {
    kind: UnifiedCacheKind,
    update_slots: Arc<Semaphore>,
}

impl UnifiedCache {
    /// Create an availability-only negative index.
    #[must_use]
    pub fn availability(ttl: std::time::Duration) -> Self {
        Self::new(UnifiedCacheKind::Availability(AvailabilityIndex::with_ttl(
            ttl,
        )))
    }

    /// Vary lock partitioning without multiplying the production block budget.
    #[cfg(feature = "framing-bench")]
    #[doc(hidden)]
    #[must_use]
    pub fn availability_with_benchmark_shards(ttl: std::time::Duration, shards: usize) -> Self {
        Self::new(UnifiedCacheKind::Availability(
            AvailabilityIndex::with_benchmark_shards(ttl, shards),
        ))
    }

    pub(crate) fn availability_with_layout(
        ttl: std::time::Duration,
        layout: AvailabilityLayout,
    ) -> Self {
        Self::new(UnifiedCacheKind::Availability(
            AvailabilityIndex::with_layout(ttl, layout),
        ))
    }

    /// Create a memory-only cache
    #[must_use]
    pub fn memory(capacity: u64, ttl: std::time::Duration) -> Self {
        Self::new(UnifiedCacheKind::Memory(ArticleCache::new(capacity, ttl)))
    }

    pub(crate) fn memory_with_layout(
        capacity: u64,
        ttl: std::time::Duration,
        layout: AvailabilityLayout,
    ) -> Self {
        Self::new(UnifiedCacheKind::Memory(
            ArticleCache::new(capacity, ttl).with_layout(layout),
        ))
    }

    /// Create a hybrid cache (async because foyer needs async initialization)
    pub async fn hybrid(config: HybridCacheConfig) -> anyhow::Result<Self> {
        Ok(Self::new(UnifiedCacheKind::Hybrid(
            HybridArticleCache::new(config).await?,
        )))
    }

    pub(crate) async fn hybrid_with_layout(
        config: HybridCacheConfig,
        layout: AvailabilityLayout,
    ) -> anyhow::Result<Self> {
        Ok(Self::new(UnifiedCacheKind::Hybrid(
            HybridArticleCache::new_with_layout(config, layout).await?,
        )))
    }

    #[cfg(test)]
    pub(crate) async fn hybrid_disk_for_test(
        config: HybridCacheConfig,
        layout: AvailabilityLayout,
    ) -> anyhow::Result<Self> {
        Ok(Self::new(UnifiedCacheKind::Hybrid(
            HybridArticleCache::new_disk_for_test(config, layout).await?,
        )))
    }

    fn new(kind: UnifiedCacheKind) -> Self {
        Self {
            kind,
            update_slots: Arc::new(Semaphore::new(CACHE_UPDATE_CONCURRENCY)),
        }
    }

    /// Configure yEnc structure/checksum validation applied before caching payloads.
    #[must_use]
    pub fn with_yenc_validation(mut self, validation: crate::protocol::YencValidation) -> Self {
        self.kind = match self.kind {
            UnifiedCacheKind::Availability(index) => UnifiedCacheKind::Availability(index),
            UnifiedCacheKind::Memory(cache) => {
                UnifiedCacheKind::Memory(cache.with_yenc_validation(validation))
            }
            UnifiedCacheKind::Hybrid(cache) => {
                UnifiedCacheKind::Hybrid(cache.with_yenc_validation(validation))
            }
        };
        self
    }

    /// Return the active yEnc validation policy for payload caching.
    #[must_use]
    pub const fn yenc_validation(&self) -> crate::protocol::YencValidation {
        match &self.kind {
            UnifiedCacheKind::Availability(_) => crate::protocol::YencValidation::Disabled,
            UnifiedCacheKind::Memory(cache) => cache.yenc_validation(),
            UnifiedCacheKind::Hybrid(cache) => cache.yenc_validation(),
        }
    }

    /// Reserve bounded capacity before a detached cache update owns response data.
    pub(crate) fn try_acquire_update(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.update_slots).try_acquire_owned().ok()
    }

    async fn wait_for_updates(&self) -> OwnedSemaphorePermit {
        self.update_slots
            .clone()
            .acquire_many_owned(CACHE_UPDATE_CONCURRENCY as u32)
            .await
            .expect("cache update semaphore cannot be closed")
    }

    /// Returns true when successful backend responses update positive
    /// availability metadata.
    #[must_use]
    pub const fn records_backend_has_status(&self) -> bool {
        !matches!(&self.kind, UnifiedCacheKind::Availability(_))
    }

    /// Returns true when this cache stores response payloads.
    #[must_use]
    pub const fn stores_payload_responses(&self) -> bool {
        self.payload_policy().stores_payloads()
    }

    /// Return the retention policy encoded by this cache implementation.
    #[must_use]
    pub const fn payload_policy(&self) -> CachePayloadPolicy {
        match &self.kind {
            UnifiedCacheKind::Availability(_) => CachePayloadPolicy::AvailabilityOnly,
            UnifiedCacheKind::Memory(_) | UnifiedCacheKind::Hybrid(_) => {
                CachePayloadPolicy::StoreBodies
            }
        }
    }

    /// Get an article from the cache
    pub async fn get(&self, message_id: &MessageId<'_>) -> Option<CachedArticle> {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => index.get(message_id),
            UnifiedCacheKind::Memory(cache) => cache.get(message_id).await,
            UnifiedCacheKind::Hybrid(cache) => cache
                .get(message_id)
                .await
                .map(hybrid_codec::DiskCachedArticle::into_cached_article),
        }
    }

    /// Get an article from a validated request message-id string (`<...>`).
    ///
    /// Memory and hybrid cache hits avoid rebuilding a `MessageId` by looking up
    /// the stripped cache key directly.
    pub async fn get_request_message_id(&self, message_id: &str) -> Option<CachedArticle> {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => index.get_request_message_id(message_id),
            UnifiedCacheKind::Memory(cache) => {
                let key = message_id.strip_prefix('<')?.strip_suffix('>')?;
                cache.get_by_cache_key(key).await
            }
            UnifiedCacheKind::Hybrid(cache) => {
                let key = message_id.strip_prefix('<')?.strip_suffix('>')?;
                cache
                    .get_by_cache_key(key)
                    .await
                    .map(hybrid_codec::DiskCachedArticle::into_cached_article)
            }
        }
    }

    /// Refresh authoritative missing-provider bits for a validated request
    /// message-id string (`<...>`) without cloning cached payloads, touching
    /// disk storage, or counting a cache lookup.
    #[must_use]
    pub(crate) fn availability_for_request_message_id(
        &self,
        message_id: &str,
    ) -> Option<ArticleAvailability> {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => {
                index.availability_for_request_message_id(message_id)
            }
            UnifiedCacheKind::Memory(cache) => {
                let key = message_id.strip_prefix('<')?.strip_suffix('>')?;
                cache.availability_by_cache_key(key)
            }
            UnifiedCacheKind::Hybrid(cache) => {
                let key = message_id.strip_prefix('<')?.strip_suffix('>')?;
                cache.availability_by_cache_key(key)
            }
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn lookup_counts(&self) -> (u64, u64, u64) {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => {
                let (hits, misses) = index.lookup_counts();
                (hits, misses, 0)
            }
            UnifiedCacheKind::Memory(cache) => {
                let (hits, misses) = cache.lookup_counts();
                (hits, misses, 0)
            }
            UnifiedCacheKind::Hybrid(cache) => cache.lookup_counts(),
        }
    }

    /// Store a framer-bounded article response for an eligible backend.
    pub async fn upsert_framed_ingest(
        &self,
        message_id: MessageId<'_>,
        buffer: FramedChunkedResponse,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) {
        match &self.kind {
            UnifiedCacheKind::Availability(_) => {}
            UnifiedCacheKind::Memory(cache) => {
                cache
                    .upsert_framed_ingest_for_slot(
                        message_id,
                        buffer,
                        cache.availability_slot(backend),
                        tier,
                    )
                    .await;
            }
            UnifiedCacheKind::Hybrid(cache) => {
                cache
                    .upsert_framed_ingest_for_slot(
                        message_id,
                        buffer,
                        cache.availability_slot(backend),
                        tier,
                    )
                    .await;
            }
        }
    }

    /// Store a framer-bounded article response and return the resulting cached
    /// entry directly so callers do not pay for a second cache lookup.
    pub(crate) async fn upsert_framed_ingest_returning(
        &self,
        message_id: MessageId<'_>,
        buffer: FramedChunkedResponse,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) -> Option<CachedArticle> {
        match &self.kind {
            UnifiedCacheKind::Availability(_) => None,
            UnifiedCacheKind::Memory(cache) => {
                cache
                    .upsert_framed_ingest_for_slot_returning(
                        message_id,
                        buffer,
                        cache.availability_slot(backend),
                        tier,
                    )
                    .await
            }
            UnifiedCacheKind::Hybrid(cache) => cache
                .upsert_framed_ingest_for_slot_returning(
                    message_id,
                    buffer,
                    cache.availability_slot(backend),
                    tier,
                )
                .await
                .map(hybrid_codec::DiskCachedArticle::into_cached_article),
        }
    }

    /// Parse an unframed response for cache compatibility tests.
    /// Production response paths must use [`Self::upsert_framed_ingest`].
    pub(crate) async fn upsert_unframed_ingest(
        &self,
        message_id: MessageId<'_>,
        buffer: impl Into<CacheIngestResponse>,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) {
        let buffer = buffer.into();
        match &self.kind {
            UnifiedCacheKind::Availability(_) => {}
            UnifiedCacheKind::Memory(cache) => {
                cache
                    .upsert_unframed_ingest_for_slot(
                        message_id,
                        buffer,
                        cache.availability_slot(backend),
                        tier,
                    )
                    .await;
            }
            UnifiedCacheKind::Hybrid(cache) => {
                cache
                    .upsert_unframed_ingest_for_slot(
                        message_id,
                        buffer,
                        cache.availability_slot(backend),
                        tier,
                    )
                    .await;
            }
        }
    }

    /// Insert raw bytes for compatibility tests that predate framer-bound
    /// cache ingestion. Production callers must provide a framed response.
    #[doc(hidden)]
    pub async fn upsert_test_response(
        &self,
        message_id: MessageId<'_>,
        response: impl Into<Box<[u8]>>,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) {
        self.upsert_unframed_ingest(
            message_id,
            CacheIngestResponse::Owned(response.into()),
            backend,
            tier,
        )
        .await;
    }

    /// Record that a backend host returned an authoritative 430.
    pub async fn record_availability_missing(
        &self,
        message_id: MessageId<'_>,
        slot: AvailabilitySlot,
    ) {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => {
                index.record_availability_missing(&message_id, slot)
            }
            UnifiedCacheKind::Memory(cache) => {
                cache.record_availability_missing(message_id, slot).await
            }
            UnifiedCacheKind::Hybrid(cache) => {
                cache.record_availability_missing(message_id, slot).await
            }
        }
    }

    /// Record that a backend has an article with a known status, without storing payload bytes.
    pub async fn record_backend_has_status(
        &self,
        message_id: MessageId<'_>,
        status_code: StatusCode,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) {
        match &self.kind {
            UnifiedCacheKind::Availability(_) => {}
            UnifiedCacheKind::Memory(cache) => {
                cache
                    .record_has_status_for_slot(
                        message_id,
                        status_code,
                        cache.availability_slot(backend),
                        tier,
                    )
                    .await;
            }
            UnifiedCacheKind::Hybrid(cache) => {
                cache
                    .record_has_status_for_slot(
                        message_id,
                        status_code,
                        cache.availability_slot(backend),
                        tier,
                    )
                    .await;
            }
        }
    }

    /// Record a successful STAT response after verifying its status-line message-ID.
    ///
    /// Returns `false` and skips caching when the `223` status line reports a
    /// different or missing message-ID.
    pub async fn record_backend_stat_from_status_line(
        &self,
        message_id: MessageId<'_>,
        status_line: &[u8],
        backend: BackendId,
        tier: ttl::CacheTier,
    ) -> bool {
        if let Err(actual) = article::verify_response_message_id(status_line, &message_id) {
            tracing::warn!(
                requested = %message_id,
                response = ?actual,
                "Refusing to cache STAT response with mismatched or missing message-ID"
            );
            return false;
        }
        self.record_backend_stat(message_id, backend, tier).await;
        true
    }

    /// Record a successful STAT response as a typed cache payload.
    ///
    /// STAT has no body to capture, so it must not be represented by an
    /// unframed synthetic wire buffer at the cache-ingest boundary.
    pub async fn record_backend_stat(
        &self,
        message_id: MessageId<'_>,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) {
        match &self.kind {
            UnifiedCacheKind::Availability(_) => {}
            UnifiedCacheKind::Memory(cache) => {
                cache
                    .record_stat_for_slot(message_id, cache.availability_slot(backend), tier)
                    .await;
            }
            UnifiedCacheKind::Hybrid(cache) => {
                cache
                    .record_stat_for_slot(message_id, cache.availability_slot(backend), tier)
                    .await;
            }
        }
    }

    /// Record a successful STAT response and return the resulting cached entry
    /// directly so callers avoid a second cache lookup.
    pub(crate) async fn record_backend_stat_returning(
        &self,
        message_id: MessageId<'_>,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) -> Option<CachedArticle> {
        match &self.kind {
            UnifiedCacheKind::Availability(_) => None,
            UnifiedCacheKind::Memory(cache) => {
                cache
                    .record_stat_for_slot_returning(
                        message_id,
                        cache.availability_slot(backend),
                        tier,
                    )
                    .await
            }
            UnifiedCacheKind::Hybrid(cache) => cache
                .record_stat_for_slot_returning(message_id, cache.availability_slot(backend), tier)
                .await
                .map(hybrid_codec::DiskCachedArticle::into_cached_article),
        }
    }

    /// Load persisted availability state if this is an availability-only cache.
    pub fn load_from_disk(&self, path: &std::path::Path) -> anyhow::Result<bool> {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => index.load_from_path(path),
            UnifiedCacheKind::Memory(_) | UnifiedCacheKind::Hybrid(_) => Ok(false),
        }
    }

    /// Save persisted availability state if this is an availability-only cache.
    pub fn save_to_disk(&self, path: &std::path::Path) -> anyhow::Result<bool> {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => {
                index.save_to_path(path)?;
                Ok(true)
            }
            UnifiedCacheKind::Memory(_) | UnifiedCacheKind::Hybrid(_) => Ok(false),
        }
    }

    /// Get cache capacity
    #[must_use]
    pub fn capacity(&self) -> u64 {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => index.capacity_bytes(),
            UnifiedCacheKind::Memory(cache) => cache.capacity(),
            UnifiedCacheKind::Hybrid(cache) => cache.stats().memory_capacity,
        }
    }

    /// Get number of cached entries
    #[must_use]
    pub fn entry_count(&self) -> u64 {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => index.entry_count(),
            UnifiedCacheKind::Memory(cache) => cache.entry_count(),
            UnifiedCacheKind::Hybrid(_cache) => 0, // foyer doesn't expose this easily
        }
    }

    /// Get weighted size in bytes
    #[must_use]
    pub fn weighted_size(&self) -> u64 {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => index.used_bytes(),
            UnifiedCacheKind::Memory(cache) => cache.weighted_size(),
            UnifiedCacheKind::Hybrid(cache) => cache.stats().memory_capacity,
        }
    }

    /// Get cache hit rate
    #[must_use]
    pub fn hit_rate(&self) -> f64 {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => index.hit_rate(),
            UnifiedCacheKind::Memory(cache) => cache.hit_rate(),
            UnifiedCacheKind::Hybrid(cache) => cache.stats().hit_rate(),
        }
    }

    /// Check if this is a hybrid cache (has disk tier)
    #[must_use]
    pub const fn is_hybrid(&self) -> bool {
        matches!(&self.kind, UnifiedCacheKind::Hybrid(_))
    }

    /// Check if this cache is the dedicated availability-only index.
    #[must_use]
    pub const fn is_availability_only(&self) -> bool {
        matches!(&self.kind, UnifiedCacheKind::Availability(_))
    }

    /// Run pending background tasks (for testing)
    ///
    /// Ensures all async maintenance tasks complete for deterministic testing.
    pub async fn sync(&self) {
        match &self.kind {
            UnifiedCacheKind::Availability(_) | UnifiedCacheKind::Hybrid(_) => {}
            UnifiedCacheKind::Memory(cache) => cache.sync().await,
        }
    }

    /// Close the cache and flush all pending writes
    ///
    /// For hybrid cache, this ensures all enqueued disk writes complete before returning.
    /// For memory cache, this is a no-op (no persistent state).
    pub async fn close(&self) -> anyhow::Result<()> {
        let _update_barrier = self.wait_for_updates().await;
        match &self.kind {
            UnifiedCacheKind::Availability(_) => Ok(()),
            UnifiedCacheKind::Memory(_) => Ok(()), // No persistent state
            UnifiedCacheKind::Hybrid(cache) => cache.close().await,
        }
    }
}

impl CacheStatsProvider for UnifiedCache {
    fn display_stats(&self) -> CacheDisplayStats {
        match &self.kind {
            UnifiedCacheKind::Availability(index) => index.display_stats(),
            UnifiedCacheKind::Memory(cache) => cache.display_stats(),
            UnifiedCacheKind::Hybrid(cache) => cache.display_stats(),
        }
    }
}
