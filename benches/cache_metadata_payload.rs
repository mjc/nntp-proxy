//! Mixed hybrid-cache workload for metadata and retained-payload updates.
//!
//! Run with: `cargo bench --bench cache_metadata_payload`

use divan::Bencher;
use nntp_proxy::cache::{HybridCacheConfig, UnifiedCache};
use nntp_proxy::protocol::RequestKind;
use nntp_proxy::protocol::StatusCode;
use nntp_proxy::session::benchmark_framed_cache_response;
use nntp_proxy::types::{BackendId, MessageId};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tempfile::{TempDir, tempdir};

const ARTICLE_BODY: &str = "x";

fn main() {
    divan::main();
}

fn benchmark_cache() -> (tokio::runtime::Runtime, TempDir, UnifiedCache) {
    let runtime = tokio::runtime::Runtime::new().expect("benchmark runtime");
    let directory = tempdir().expect("benchmark cache directory");
    let config = HybridCacheConfig {
        memory_capacity: 4 * 1024 * 1024,
        // Leave spare blocks after the four flushers reserve their active blocks.
        disk_capacity: 1024 * 1024 * 1024,
        disk_path: directory.path().to_path_buf(),
        ttl: Duration::from_secs(300),
        compression: nntp_proxy::config::CompressionCodec::None,
        shards: 16,
    };
    let cache = runtime
        .block_on(UnifiedCache::hybrid(config))
        .expect("hybrid cache");
    (runtime, directory, cache)
}

fn message_id(sequence: u64) -> MessageId<'static> {
    MessageId::new(format!("<bench-{sequence}@example.com>")).expect("benchmark message ID")
}

fn article_response(sequence: u64) -> Vec<u8> {
    format!(
        "220 42 <bench-{sequence}@example.com>\r\nSubject: Benchmark\r\n\r\n{ARTICLE_BODY}\r\n.\r\n"
    )
    .into_bytes()
}

#[divan::bench(sample_count = 20, sample_size = 1)]
fn metadata_only_updates(bencher: Bencher) {
    let (runtime, _directory, cache) = benchmark_cache();
    let sequence = AtomicU64::new(0);

    bencher
        .with_inputs(|| message_id(sequence.fetch_add(1, Ordering::Relaxed)))
        .bench_values(|id| {
            runtime.block_on(cache.record_backend_has_status(
                id,
                StatusCode::new(223),
                BackendId::from_index(0),
                0.into(),
            ));
        });

    runtime
        .block_on(cache.close())
        .expect("close benchmark cache");
}

#[divan::bench(sample_count = 20, sample_size = 1)]
fn retained_payload_updates(bencher: Bencher) {
    let (runtime, _directory, cache) = benchmark_cache();
    let sequence = AtomicU64::new(0);

    bencher
        .with_inputs(|| {
            let sequence = sequence.fetch_add(1, Ordering::Relaxed);
            let response = article_response(sequence);
            (
                message_id(sequence),
                benchmark_framed_cache_response(&response, RequestKind::Article, 4096),
            )
        })
        .bench_values(|(id, response)| {
            runtime.block_on(cache.upsert_framed_ingest(
                id,
                response,
                BackendId::from_index(0),
                0.into(),
            ));
        });

    runtime
        .block_on(cache.close())
        .expect("close benchmark cache");
}

#[divan::bench(sample_count = 20, sample_size = 1)]
fn mixed_metadata_and_payload_updates(bencher: Bencher) {
    let (runtime, _directory, cache) = benchmark_cache();
    let sequence = AtomicU64::new(0);

    bencher
        .with_inputs(|| {
            let sequence = sequence.fetch_add(2, Ordering::Relaxed);
            let response = article_response(sequence + 1);
            (
                message_id(sequence),
                message_id(sequence + 1),
                benchmark_framed_cache_response(&response, RequestKind::Article, 4096),
            )
        })
        .bench_values(|(metadata_id, payload_id, response)| {
            runtime.block_on(async {
                cache
                    .record_backend_has_status(
                        metadata_id,
                        StatusCode::new(223),
                        BackendId::from_index(0),
                        0.into(),
                    )
                    .await;
                cache
                    .upsert_framed_ingest(payload_id, response, BackendId::from_index(0), 0.into())
                    .await;
            });
        });

    runtime
        .block_on(cache.close())
        .expect("close benchmark cache");
}

#[divan::bench(sample_count = 10, sample_size = 1)]
fn concurrent_interleaved_16_tasks(bencher: Bencher) {
    let (runtime, _directory, cache) = benchmark_cache();
    let cache = std::sync::Arc::new(cache);
    let sequence = std::sync::Arc::new(AtomicU64::new(0));

    bencher.bench(|| {
        runtime.block_on(async {
            let mut handles = Vec::with_capacity(16);
            for task_idx in 0..16 {
                let cache = std::sync::Arc::clone(&cache);
                let seq = std::sync::Arc::clone(&sequence);
                handles.push(tokio::spawn(async move {
                    let n = seq.fetch_add(1, Ordering::Relaxed);
                    // Hot collision key every 8th op + cold metadata + cold payload ingest.
                    let key_id = if task_idx % 4 == 0 {
                        message_id(n % 4)
                    } else {
                        message_id(n)
                    };
                    if task_idx % 3 == 0 {
                        let response = article_response(n);
                        let framed =
                            benchmark_framed_cache_response(&response, RequestKind::Article, 4096);
                        cache
                            .upsert_framed_ingest(
                                key_id,
                                framed,
                                BackendId::from_index(0),
                                0.into(),
                            )
                            .await;
                    } else {
                        cache
                            .record_backend_has_status(
                                key_id,
                                StatusCode::new(223),
                                BackendId::from_index(0),
                                0.into(),
                            )
                            .await;
                    }
                }));
            }
            for handle in handles {
                handle.await.expect("concurrent worker");
            }
        });
    });

    runtime
        .block_on(cache.close())
        .expect("close benchmark cache");
}
