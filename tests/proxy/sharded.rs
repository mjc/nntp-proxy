//! Integration tests for in-process sharded thread-per-core workers with
//! single-listener least-connections/round-robin dispatch.

use nntp_proxy::SharedProxyState;
use nntp_proxy::config::{Cache, Config, RoutingMode, Server};
use nntp_proxy::runtime::{
    ShardedAcceptConfig, ShardedWorkerSet, ShardedWorkersConfig, WorkerHandles,
    is_sharded_worker_eligible, run_sharded_accept_loop, spawn_sharded_workers,
};
use nntp_proxy::types::{CacheCapacity, MaxConnections, Port};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

async fn read_line(reader: &mut BufReader<TcpStream>) -> String {
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    line
}

async fn read_multiline_response(reader: &mut BufReader<TcpStream>) -> Vec<String> {
    let mut lines = Vec::new();
    let first = read_line(reader).await;
    let is_multiline = first.starts_with("220")
        || first.starts_with("221")
        || first.starts_with("222")
        || first.starts_with("215");
    lines.push(first);
    if !is_multiline {
        return lines;
    }
    loop {
        let line = read_line(reader).await;
        let is_end = line == ".\r\n";
        lines.push(line);
        if is_end {
            break;
        }
    }
    lines
}

async fn spawn_counting_mock_backend(
    bind_ip: &'static str,
    name: &'static str,
    missing_msgid: Option<&'static str>,
) -> (u16, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind(format!("{bind_ip}:0")).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_clone);
            tokio::spawn(async move {
                if stream
                    .write_all(format!("200 {name} Ready\r\n").as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }

                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let trimmed = line.trim();
                    if trimmed.eq_ignore_ascii_case("QUIT") {
                        let _ = reader.get_mut().write_all(b"205 Goodbye\r\n").await;
                        break;
                    }
                    if trimmed.eq_ignore_ascii_case("MODE READER") {
                        let _ = reader.get_mut().write_all(b"200 Reader ready\r\n").await;
                        continue;
                    }
                    if trimmed.eq_ignore_ascii_case("DATE") {
                        let _ = reader.get_mut().write_all(b"111 20261202000000\r\n").await;
                        continue;
                    }
                    if let Some(msgid) = trimmed.strip_prefix("ARTICLE ") {
                        hits.fetch_add(1, Ordering::Relaxed);
                        if missing_msgid == Some(msgid) {
                            let _ = reader.get_mut().write_all(b"430 No such article\r\n").await;
                        } else {
                            let response = format!(
                                "220 0 {msgid}\r\nFrom: {name}@example.com\r\nSubject: Test\r\n\r\nBody from {name} for {msgid}\r\n.\r\n"
                            );
                            let _ = reader.get_mut().write_all(response.as_bytes()).await;
                        }
                        continue;
                    }
                    let _ = reader.get_mut().write_all(b"500 Unknown command\r\n").await;
                }
            });
        }
    });

    (port, hits, handle)
}

fn sharded_config(backends: &[(&str, u16, &str, usize)], store_bodies: bool) -> Config {
    let mut config = Config {
        servers: backends
            .iter()
            .enumerate()
            .map(|(idx, &(host, port, name, max_conns))| {
                Server::builder(host, Port::try_new(port).unwrap())
                    .name(name)
                    .max_connections(MaxConnections::try_new(max_conns).unwrap())
                    .tier(idx as u8)
                    .build()
                    .unwrap()
            })
            .collect(),
        cache: Some(Cache {
            article_cache_capacity: CacheCapacity::try_new(64 * 1024 * 1024).unwrap(),
            article_cache_ttl_secs: Duration::from_secs(60),
            store_article_bodies: store_bodies,
            adaptive_precheck: false,
            disk: None,
            availability_index_path: None,
        }),
        ..Default::default()
    };
    config.memory.buffer_pool_count = 32;
    config.memory.capture_pool_count = 16;
    config
}

struct TestShardedHarness {
    listen_addr: SocketAddr,
    shared_state: SharedProxyState,
    handles: Vec<WorkerHandles>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: tokio::task::JoinHandle<anyhow::Result<()>>,
    threads: nntp_proxy::runtime::WorkerThreadGroup,
}

impl TestShardedHarness {
    async fn start(config: Config, workers: usize, routing_mode: RoutingMode) -> Self {
        assert!(is_sharded_worker_eligible(&config, workers));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listen_addr = listener.local_addr().unwrap();
        assert_ne!(listen_addr.port(), 0);

        let shared_state = SharedProxyState::build(&config, None).await.unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let ShardedWorkerSet {
            handles,
            dispatcher,
            prewarm_rxs,
            worker_done_rx,
            threads,
        } = spawn_sharded_workers(ShardedWorkersConfig {
            worker_count: workers,
            config,
            routing_mode,
            shared_state: shared_state.clone(),
            cpu_pinning: false,
            shutdown_tx: shutdown_tx.clone(),
            shutdown_rx: shutdown_rx.clone(),
        })
        .await
        .unwrap();

        for rx in prewarm_rxs {
            rx.await.unwrap().unwrap();
        }

        let accept_task = tokio::spawn(run_sharded_accept_loop(ShardedAcceptConfig {
            listener,
            dispatcher,
            shutdown_tx: shutdown_tx.clone(),
            shutdown_rx,
            worker_done_rx,
            worker_count: workers,
        }));

        Self {
            listen_addr,
            shared_state,
            handles,
            shutdown_tx,
            accept_task,
            threads,
        }
    }

    fn worker_active_counts(&self) -> Vec<usize> {
        self.handles
            .iter()
            .map(|h| h.active_connections.load(Ordering::Acquire))
            .collect()
    }

    async fn shutdown(self) {
        self.shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), self.accept_task)
            .await
            .expect("sharded accept loop should stop promptly")
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), self.threads.join_all())
            .await
            .expect("workers should shut down promptly")
            .unwrap();
    }
}

#[tokio::test]
async fn sharded_workers_balance_exactly_and_rebalance_on_close() {
    let (backend_port, _backend_hits, backend_handle) =
        spawn_counting_mock_backend("127.0.0.1", "backend-0", None).await;
    let workers = 4usize;
    let config = sharded_config(&[("127.0.0.1", backend_port, "backend-0", 16)], false);
    let harness = TestShardedHarness::start(config, workers, RoutingMode::PerCommand).await;

    // Open 8 connections sequentially so round-robin maps i -> worker (i % 4):
    // c0,c4 -> worker 0; c1,c5 -> worker 1; c2,c6 -> worker 2; c3,c7 -> worker 3.
    let mut clients = Vec::with_capacity(8);
    for _ in 0..8 {
        let stream = TcpStream::connect(harness.listen_addr).await.unwrap();
        let mut reader = BufReader::new(stream);
        let greeting = read_line(&mut reader).await;
        assert!(
            greeting.starts_with("200") || greeting.starts_with("201"),
            "greeting: {greeting}"
        );
        reader.get_mut().write_all(b"DATE\r\n").await.unwrap();
        let date_resp = read_line(&mut reader).await;
        assert!(date_resp.starts_with("111"), "date: {date_resp}");
        clients.push(Some(reader));
    }

    assert_eq!(harness.worker_active_counts(), vec![2, 2, 2, 2]);

    // Close the 2 connections assigned to worker 1 (indices 1 and 5).
    for idx in [1usize, 5] {
        let mut reader = clients[idx].take().unwrap();
        reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();
        let bye = read_line(&mut reader).await;
        assert!(bye.starts_with("205"), "bye: {bye}");
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness.worker_active_counts() != vec![2, 0, 2, 2] {
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected [2, 0, 2, 2], got {:?}",
            harness.worker_active_counts()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Open 2 new connections: least-connections must route both back onto worker 1.
    let mut replacement_clients = Vec::with_capacity(2);
    for _ in 0..2 {
        let stream = TcpStream::connect(harness.listen_addr).await.unwrap();
        let mut reader = BufReader::new(stream);
        let greeting = read_line(&mut reader).await;
        assert!(greeting.starts_with("200") || greeting.starts_with("201"));
        replacement_clients.push(reader);
    }
    assert_eq!(harness.worker_active_counts(), vec![2, 2, 2, 2]);

    // Cleanly close all remaining connections and verify counts return to zero.
    for mut reader in clients
        .into_iter()
        .flatten()
        .chain(replacement_clients.into_iter())
    {
        reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();
        let bye = read_line(&mut reader).await;
        assert!(bye.starts_with("205"), "bye: {bye}");
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness.worker_active_counts() != vec![0, 0, 0, 0]
        || harness
            .shared_state
            .metrics()
            .snapshot(None)
            .active_connections
            .get()
            != 0
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "active counts did not drain to 0: {:?}",
            harness.worker_active_counts()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let snapshot = harness.shared_state.metrics().snapshot(None);
    assert_eq!(snapshot.total_connections.get(), 10);
    assert_eq!(snapshot.active_connections.get(), 0);

    let listen_addr = harness.listen_addr;
    harness.shutdown().await;
    assert!(
        TcpStream::connect(listen_addr).await.is_err(),
        "listening port should be closed after shutdown"
    );

    backend_handle.abort();
}

#[tokio::test]
async fn sharded_workers_accept_concurrent_burst_and_shut_down_cleanly() {
    let (backend_port, backend_hits, backend_handle) =
        spawn_counting_mock_backend("127.0.0.1", "backend-0", None).await;
    let workers = 4usize;
    let config = sharded_config(&[("127.0.0.1", backend_port, "backend-0", 16)], false);
    let harness = TestShardedHarness::start(config, workers, RoutingMode::PerCommand).await;

    let client_count = 24usize;
    let listen_addr = harness.listen_addr;
    let mut client_tasks = Vec::with_capacity(client_count);
    for i in 0..client_count {
        client_tasks.push(tokio::spawn(async move {
            let stream = TcpStream::connect(listen_addr).await.unwrap();
            let mut reader = BufReader::new(stream);
            let greeting = read_line(&mut reader).await;
            assert!(
                greeting.starts_with("200") || greeting.starts_with("201"),
                "greeting: {greeting}"
            );

            let cmd = format!("ARTICLE <msg-{i}@example.com>\r\n");
            reader.get_mut().write_all(cmd.as_bytes()).await.unwrap();
            let resp = read_multiline_response(&mut reader).await;
            assert!(resp[0].starts_with("220"), "status: {}", resp[0]);

            reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();
            let bye = read_line(&mut reader).await;
            assert!(bye.starts_with("205"), "bye: {bye}");
        }));
    }

    for task in client_tasks {
        task.await.unwrap();
    }

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness
        .shared_state
        .metrics()
        .snapshot(None)
        .active_connections
        .get()
        != 0
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "active_connections did not return to 0 after clients closed"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let snapshot = harness.shared_state.metrics().snapshot(None);
    assert_eq!(snapshot.total_connections.get(), client_count as u64);
    assert_eq!(snapshot.active_connections.get(), 0);
    assert_eq!(
        snapshot.backend_stats[0].total_commands.get(),
        client_count as u64
    );
    assert_eq!(backend_hits.load(Ordering::Relaxed), client_count);

    let workers_with_traffic = harness
        .handles
        .iter()
        .filter(|h| h.buffer_pool.stats().0 > 0)
        .count();
    assert_eq!(
        workers_with_traffic, workers,
        "expected dispatcher to distribute connections across all {workers} workers"
    );

    harness.shutdown().await;
    assert!(
        TcpStream::connect(listen_addr).await.is_err(),
        "listening port should be closed after shutdown"
    );

    backend_handle.abort();
}

#[tokio::test]
async fn sharded_workers_share_negative_availability_and_payload_cache() {
    let missing_id = "<missing-on-tier0@example.com>";
    let cached_id = "<cached-article@example.com>";

    let tier0_host = crate::test_helpers::independent_provider_host(0);
    let tier1_host = crate::test_helpers::independent_provider_host(1);
    let (port0, hits0, handle0) =
        spawn_counting_mock_backend("127.0.0.1", "tier0", Some(missing_id)).await;
    let (port1, hits1, handle1) = spawn_counting_mock_backend("127.0.0.1", "tier1", None).await;

    let workers = 4usize;
    let config = sharded_config(
        &[
            (&tier0_host, port0, "tier0", 16),
            (&tier1_host, port1, "tier1", 16),
        ],
        true,
    );
    let harness = TestShardedHarness::start(config, workers, RoutingMode::PerCommand).await;

    // First client triggers 430 on tier0 -> fallback to tier1 -> caches body + tier0 availability miss.
    {
        let stream = TcpStream::connect(harness.listen_addr).await.unwrap();
        let mut reader = BufReader::new(stream);
        let _ = read_line(&mut reader).await;

        reader
            .get_mut()
            .write_all(format!("ARTICLE {missing_id}\r\n").as_bytes())
            .await
            .unwrap();
        let resp = read_multiline_response(&mut reader).await;
        assert!(resp[0].starts_with("220"));
        assert!(resp.iter().any(|l| l.contains("Body from tier1")));

        reader
            .get_mut()
            .write_all(format!("ARTICLE {cached_id}\r\n").as_bytes())
            .await
            .unwrap();
        let resp = read_multiline_response(&mut reader).await;
        assert!(resp[0].starts_with("220"));
        assert!(resp.iter().any(|l| l.contains("Body from tier0")));

        reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();
        let _ = read_line(&mut reader).await;
    }

    // Wait briefly for async cache ingest to finish before fanning out 20 clients across workers.
    harness.shared_state.cache().sync().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let hits0_before = hits0.load(Ordering::Relaxed);
    let hits1_before = hits1.load(Ordering::Relaxed);
    assert_eq!(hits0_before, 2); // missing_id (430) + cached_id (220)
    assert_eq!(hits1_before, 1); // missing_id fallback (220)

    // Fan out 20 separate connections across the sharded workers requesting both articles.
    let mut seen_greetings = HashSet::new();
    for _ in 0..20 {
        let stream = TcpStream::connect(harness.listen_addr).await.unwrap();
        let mut reader = BufReader::new(stream);
        seen_greetings.insert(read_line(&mut reader).await);

        for id in [missing_id, cached_id] {
            reader
                .get_mut()
                .write_all(format!("ARTICLE {id}\r\n").as_bytes())
                .await
                .unwrap();
            let resp = read_multiline_response(&mut reader).await;
            assert!(resp[0].starts_with("220"));
        }

        reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();
        let _ = read_line(&mut reader).await;
    }
    assert!(!seen_greetings.is_empty());

    // Every subsequent request must be served from shared cache without hitting backends again.
    assert_eq!(hits0.load(Ordering::Relaxed), hits0_before);
    assert_eq!(hits1.load(Ordering::Relaxed), hits1_before);

    harness.shutdown().await;
    handle0.abort();
    handle1.abort();
}

#[tokio::test]
async fn sharded_workers_route_stateful_connections_across_workers() {
    let (backend_port, backend_hits, backend_handle) =
        spawn_counting_mock_backend("127.0.0.1", "stateful-backend", None).await;
    let workers = 3usize;
    let config = sharded_config(
        &[("127.0.0.1", backend_port, "stateful-backend", 12)],
        false,
    );
    let harness = TestShardedHarness::start(config, workers, RoutingMode::Stateful).await;

    let listen_addr = harness.listen_addr;
    let mut tasks = Vec::new();
    for i in 0..9usize {
        tasks.push(tokio::spawn(async move {
            let stream = TcpStream::connect(listen_addr).await.unwrap();
            let mut reader = BufReader::new(stream);
            let greeting = read_line(&mut reader).await;
            assert!(
                greeting.starts_with("200") || greeting.starts_with("201"),
                "greeting: {greeting}"
            );

            reader
                .get_mut()
                .write_all(format!("ARTICLE <stateful-{i}@example.com>\r\n").as_bytes())
                .await
                .unwrap();
            let resp = read_multiline_response(&mut reader).await;
            assert!(resp[0].starts_with("220"));

            reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();
            let _ = read_line(&mut reader).await;
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }

    assert_eq!(backend_hits.load(Ordering::Relaxed), 9);
    assert_eq!(
        harness
            .shared_state
            .metrics()
            .snapshot(None)
            .total_connections
            .get(),
        9
    );

    harness.shutdown().await;
    backend_handle.abort();
}

#[tokio::test]
async fn sharded_workers_share_negative_availability_in_availability_only_mode() {
    let missing_id = "<missing-only-on-tier0@example.com>";

    let tier0_host = crate::test_helpers::independent_provider_host(0);
    let tier1_host = crate::test_helpers::independent_provider_host(1);
    let (port0, hits0, handle0) =
        spawn_counting_mock_backend("127.0.0.1", "tier0", Some(missing_id)).await;
    let (port1, hits1, handle1) = spawn_counting_mock_backend("127.0.0.1", "tier1", None).await;

    let workers = 4usize;
    let config = sharded_config(
        &[
            (&tier0_host, port0, "tier0", 16),
            (&tier1_host, port1, "tier1", 16),
        ],
        false,
    );
    let harness = TestShardedHarness::start(config, workers, RoutingMode::PerCommand).await;

    // First client probes tier0 -> 430 -> fallback to tier1.
    {
        let stream = TcpStream::connect(harness.listen_addr).await.unwrap();
        let mut reader = BufReader::new(stream);
        let _ = read_line(&mut reader).await;

        reader
            .get_mut()
            .write_all(format!("ARTICLE {missing_id}\r\n").as_bytes())
            .await
            .unwrap();
        let resp = read_multiline_response(&mut reader).await;
        assert!(resp[0].starts_with("220"));
        assert!(resp.iter().any(|l| l.contains("Body from tier1")));

        reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();
        let _ = read_line(&mut reader).await;
    }

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(hits0.load(Ordering::Relaxed), 1);
    assert_eq!(hits1.load(Ordering::Relaxed), 1);

    // Next 16 connections across workers must skip tier0 and hit tier1 directly.
    for _ in 0..16 {
        let stream = TcpStream::connect(harness.listen_addr).await.unwrap();
        let mut reader = BufReader::new(stream);
        let _ = read_line(&mut reader).await;

        reader
            .get_mut()
            .write_all(format!("ARTICLE {missing_id}\r\n").as_bytes())
            .await
            .unwrap();
        let resp = read_multiline_response(&mut reader).await;
        assert!(resp[0].starts_with("220"));
        assert!(resp.iter().any(|l| l.contains("Body from tier1")));

        reader.get_mut().write_all(b"QUIT\r\n").await.unwrap();
        let _ = read_line(&mut reader).await;
    }

    assert_eq!(hits0.load(Ordering::Relaxed), 1);
    assert_eq!(hits1.load(Ordering::Relaxed), 17);

    harness.shutdown().await;
    handle0.abort();
    handle1.abort();
}
