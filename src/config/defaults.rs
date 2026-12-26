//! Default values for configuration fields
//!
//! This module centralizes all default value functions used in serde deserialization.

use super::types::CompressionCodec;
use crate::types::{CacheCapacity, MaxConnections, MaxErrors, QueuePressurePercent};
use std::path::PathBuf;
use std::time::Duration;

/// Default maximum connections per server
///
/// # Panics
/// Panics only if the hard-coded non-zero default becomes invalid.
#[inline]
#[must_use]
pub fn max_connections() -> MaxConnections {
    MaxConnections::try_new(10).expect("10 is non-zero")
}

/// Default for backend `stat_missing` probe mode (disabled).
#[inline]
#[must_use]
pub const fn stat_missing() -> u8 {
    0
}

/// Default health check interval
#[inline]
#[must_use]
pub const fn health_check_interval() -> Duration {
    Duration::from_secs(30)
}

/// Default health check timeout
#[inline]
#[must_use]
pub const fn health_check_timeout() -> Duration {
    Duration::from_secs(5)
}

/// Default unhealthy threshold
///
/// # Panics
/// Panics only if the hard-coded non-zero default becomes invalid.
#[inline]
#[must_use]
pub fn unhealthy_threshold() -> MaxErrors {
    MaxErrors::try_new(3).expect("3 is non-zero")
}

/// Default cache max capacity in bytes (memory tier)
///
/// # Panics
/// Panics only if the hard-coded non-zero default becomes invalid.
#[inline]
#[must_use]
pub fn cache_max_capacity() -> CacheCapacity {
    // 64 MB default (good for availability-only mode)
    CacheCapacity::try_new(64 * 1024 * 1024).expect("64MB is non-zero")
}

/// Default cache TTL (1 hour)
#[inline]
#[must_use]
pub const fn cache_ttl() -> Duration {
    Duration::from_secs(60 * 60)
}

/// Default for caching article bodies in explicit `[cache]` sections.
///
/// Availability-only mode is the default; set `store_article_bodies = true`
/// explicitly when you want full body caching.
#[inline]
pub const fn cache_articles() -> bool {
    false
}

/// Default for adaptive availability prechecking (false = disabled)
#[inline]
pub const fn adaptive_precheck() -> bool {
    false
}

/// Default pre-delivery lookup timeout budget for one message-ID article lookup.
#[inline]
#[must_use]
pub const fn article_lookup_timeout() -> Duration {
    crate::constants::timeout::ARTICLE_LOOKUP
}

/// Default client write stall timeout on a shared backend pipeline.
#[inline]
#[must_use]
pub const fn pipeline_write_idle_timeout() -> Duration {
    crate::constants::timeout::PIPELINE_WRITE_IDLE
}

/// Default routing queue backpressure toggle.
#[inline]
#[must_use]
pub const fn queue_backpressure_enabled() -> bool {
    true
}

/// Default soft queue-pressure limit per connection (percentage).
#[inline]
#[must_use]
pub fn queue_backpressure_soft_waiters_per_connection_percent() -> QueuePressurePercent {
    QueuePressurePercent::try_new(25).expect("25 is a valid percentage")
}

/// Default hard queue-pressure limit per connection (percentage).
#[inline]
#[must_use]
pub fn queue_backpressure_hard_waiters_per_connection_percent() -> QueuePressurePercent {
    QueuePressurePercent::try_new(50).expect("50 is a valid percentage")
}

/// Default delay (ms) before re-trying selection when all tier-local backends are overloaded.
#[inline]
#[must_use]
pub const fn queue_backpressure_all_busy_sleep_ms() -> u64 {
    1
}

/// Default socket receive buffer size.
///
/// On macOS, cap at 1 MiB (matching `buffer_pool_size`) rather than requesting 16 MiB
/// (above `kern.ipc.maxsockbuf = 8 MiB`) or leaving `0` (auto-tunes to 4 MiB per socket
/// and thrashes Apple Silicon's L2/SLC cache under concurrent connections).
#[inline]
#[must_use]
pub const fn socket_recv_buffer_size() -> usize {
    #[cfg(target_os = "macos")]
    {
        crate::constants::buffer::POOL
    }
    #[cfg(not(target_os = "macos"))]
    {
        crate::constants::socket::HIGH_THROUGHPUT_RECV_BUFFER
    }
}

/// Default socket send buffer size.
///
/// On macOS, cap at 1 MiB (matching `buffer_pool_size`) to prevent TCP auto-tuning
/// from bloating per-socket buffers to 4 MiB while still fitting ~811 KiB articles
/// in a single `sendto` call.
#[inline]
#[must_use]
pub const fn socket_send_buffer_size() -> usize {
    #[cfg(target_os = "macos")]
    {
        crate::constants::buffer::POOL
    }
    #[cfg(not(target_os = "macos"))]
    {
        crate::constants::socket::HIGH_THROUGHPUT_SEND_BUFFER
    }
}

/// Default size of each pooled I/O buffer
#[inline]
#[must_use]
pub const fn buffer_pool_size() -> usize {
    crate::constants::buffer::POOL
}

/// Default number of buffers in the main buffer pool
/// Sized for ~100 concurrent connections with single buffer per connection
/// Total memory: 100 × 1MiB = 100MiB
#[inline]
#[must_use]
pub const fn buffer_pool_count() -> usize {
    crate::constants::buffer::POOL_COUNT
}

/// Default size of each capture buffer
#[inline]
#[must_use]
pub const fn capture_pool_size() -> usize {
    crate::constants::buffer::CAPTURE
}

/// Default number of buffers in the capture pool for caching
/// Sized for 16 concurrent caching operations
/// Total memory: 16 × 1MiB = 16MiB
#[inline]
#[must_use]
pub const fn capture_pool_count() -> usize {
    crate::constants::buffer::CAPTURE_COUNT
}

/// Default for TLS certificate verification (true for security)
#[inline]
#[must_use]
pub const fn tls_verify_cert() -> bool {
    true
}

/// Default maximum number of connections to check per health check cycle
#[inline]
#[must_use]
pub const fn health_check_max_per_cycle() -> usize {
    use crate::constants::pool::MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE;
    MAX_CONNECTIONS_PER_HEALTH_CHECK_CYCLE
}

/// Default timeout when acquiring a connection for health checking
#[inline]
#[must_use]
pub const fn health_check_pool_timeout() -> Duration {
    use crate::constants::pool::HEALTH_CHECK_POOL_TIMEOUT_MS;
    Duration::from_millis(HEALTH_CHECK_POOL_TIMEOUT_MS)
}

// Defaults for the optional memory-to-disk article cache tier.

/// Default disk cache path
#[inline]
#[must_use]
pub fn disk_cache_path() -> PathBuf {
    PathBuf::from("/var/cache/nntp-proxy")
}

/// Default disk cache capacity (10 GB)
///
/// # Panics
/// Panics only if the hard-coded non-zero default becomes invalid.
#[inline]
#[must_use]
pub fn disk_cache_capacity() -> CacheCapacity {
    CacheCapacity::try_new(10 * 1024 * 1024 * 1024).expect("10GB is non-zero")
}

/// Default disk cache compression codec (LZ4 = fast, ~60% reduction)
#[inline]
#[must_use]
pub const fn disk_cache_compression_codec() -> CompressionCodec {
    CompressionCodec::Lz4
}

/// Default disk cache shards
#[inline]
#[must_use]
pub const fn disk_cache_shards() -> usize {
    4
}

/// Default backend idle timeout (10 minutes)
///
/// After this duration of proxy-wide inactivity, idle backend connections are cleared.
/// Prevents stale connections from accumulating during overnight idle periods.
#[inline]
pub const fn backend_idle_timeout() -> Duration {
    Duration::from_secs(600)
}

/// Default for backend pipelining (enabled)
#[inline]
#[must_use]
pub const fn enable_pipelining() -> bool {
    true
}

/// Default pipeline queue depth per backend connection
#[inline]
#[must_use]
pub const fn pipeline_queue_depth() -> usize {
    1000
}

/// Default maximum in-flight pipelined commands per backend connection
#[inline]
#[must_use]
pub const fn pipeline_batch_size() -> usize {
    4
}

/// Default connection replacement cooldown.
#[inline]
pub const fn replacement_cooldown() -> Duration {
    Duration::from_secs(30)
}

/// Default connection replacement cooldown option.
#[inline]
#[allow(clippy::unnecessary_wraps)] // Config defaults model an optional field even when the default is always present.
pub const fn replacement_cooldown_option() -> Option<Duration> {
    Some(replacement_cooldown())
}

/// Default log file level (warn)
#[inline]
pub fn log_file_level() -> String {
    "warn".to_string()
}

/// Default disabled interval for response/hot-path metrics logger.
#[inline]
#[allow(clippy::unnecessary_wraps)] // Optional config field uses None as disabled default.
pub const fn response_write_metrics_secs() -> Option<u64> {
    None
}
