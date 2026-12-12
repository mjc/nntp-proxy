//! End-to-end integration tests for cross-client backend pipelining.
//!
//! Verifies that multiple non-pipelining (`d=1`) client connections targeting a
//! smaller backend pool are multiplexed onto shared backend connections using a
//! sliding pipeline window while preserving exact responses, 430 retry tiers,
//! disconnect safety, payload caching, and the direct fast path for `C <= B`.

use anyhow::Result;
use nntp_proxy::config::{Cache, Config, Server};
use nntp_proxy::protocol::{RequestKind, StatusCode};
use nntp_proxy::session::TestResponseReader;
use nntp_proxy::{NntpProxy, RoutingMode};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::test_helpers::{
    connect_and_read_greeting, create_test_server_config_with_max_connections,
    independent_provider_host, read_line_from_stream, spawn_test_proxy_on_random_port,
};

fn build_body_response(msg_id: &str) -> Vec<u8> {
    format!("222 0 {msg_id} body follows\r\npayload-for-{msg_id}\r\n.\r\n").into_bytes()
}

fn parse_status(raw: &str) -> StatusCode {
    StatusCode::parse(raw.as_bytes()).expect("response must start with valid status code")
}

/// Mock NNTP backend that waits until `min_pipeline_batch` `BODY` commands have
/// been received on the SAME TCP connection before replying to the first one.
///
/// This proves the proxy genuinely pipelines cross-client requests onto one
/// backend socket rather than serializing them `d=1`.
struct PipeliningVerifierBackend {
    port: u16,
    max_observed_batch: Arc<AtomicUsize>,
    commands_served: Arc<AtomicUsize>,
    batch_ready_notify: Arc<Notify>,
    release_reply_gate: tokio::sync::watch::Sender<bool>,
    _handle: tokio::task::JoinHandle<()>,
}

async fn spawn_pipelining_verifier_backend(
    min_pipeline_batch: usize,
    hold_replies_until_gate: bool,
    drop_after_batch: bool,
) -> Result<PipeliningVerifierBackend> {
    let listener = TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let max_observed_batch = Arc::new(AtomicUsize::new(0));
    let commands_served = Arc::new(AtomicUsize::new(0));
    let batch_ready_notify = Arc::new(Notify::new());
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(!hold_replies_until_gate);

    let max_batch_clone = Arc::clone(&max_observed_batch);
    let served_clone = Arc::clone(&commands_served);
    let notify_clone = Arc::clone(&batch_ready_notify);

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let max_batch = Arc::clone(&max_batch_clone);
            let served = Arc::clone(&served_clone);
            let ready_notify = Arc::clone(&notify_clone);
            let mut reply_gate = gate_rx.clone();

            tokio::spawn(async move {
                if stream
                    .write_all(b"200 MockPipeline Ready\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let mut reader = BufReader::new(stream);
                let mut pending_body_ids: Vec<String> = Vec::new();
                let mut line = String::new();

                loop {
                    line.clear();
                    let read_result = if pending_body_ids.is_empty() {
                        reader.read_line(&mut line).await
                    } else {
                        match tokio::time::timeout(
                            Duration::from_secs(3),
                            reader.read_line(&mut line),
                        )
                        .await
                        {
                            Ok(res) => res,
                            Err(_) => {
                                // Flush whatever we collected if timeout elapsed.
                                let writer = reader.get_mut();
                                for msg_id in pending_body_ids.drain(..) {
                                    served.fetch_add(1, Ordering::SeqCst);
                                    if writer
                                        .write_all(&build_body_response(&msg_id))
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                let _ = writer.flush().await;
                                continue;
                            }
                        }
                    };

                    let n = match read_result {
                        Ok(n) => n,
                        Err(_) => break,
                    };
                    if n == 0 {
                        break;
                    }

                    let trimmed = line.trim();
                    let upper = trimmed.to_ascii_uppercase();
                    if upper == "COMPRESS DEFLATE" {
                        if reader
                            .get_mut()
                            .write_all(b"500 Not supported\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    if upper == "MODE READER" {
                        if reader
                            .get_mut()
                            .write_all(b"200 Posting allowed\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    if upper == "DATE" {
                        if reader
                            .get_mut()
                            .write_all(b"111 20261203000000\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                    if upper == "QUIT" {
                        let _ = reader.get_mut().write_all(b"205 Goodbye\r\n").await;
                        break;
                    }

                    if upper.starts_with("BODY ")
                        && let Some(msg_id) = trimmed.split_whitespace().nth(1)
                    {
                        pending_body_ids.push(msg_id.to_owned());
                        max_batch.fetch_max(pending_body_ids.len(), Ordering::SeqCst);

                        if pending_body_ids.len() >= min_pipeline_batch {
                            ready_notify.notify_waiters();
                            if drop_after_batch {
                                // Drop TCP connection immediately after receiving the pipelined batch.
                                return;
                            }
                            let _ = reply_gate.wait_for(|&go| go).await;
                            let writer = reader.get_mut();
                            for id in pending_body_ids.drain(..) {
                                served.fetch_add(1, Ordering::SeqCst);
                                if writer.write_all(&build_body_response(&id)).await.is_err() {
                                    return;
                                }
                            }
                            if writer.flush().await.is_err() {
                                return;
                            }
                        }
                        continue;
                    }

                    if reader
                        .get_mut()
                        .write_all(b"500 Unknown command\r\n")
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });

    let mut readiness = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    read_line_from_stream(&mut readiness, "mock pipeline backend readiness").await?;
    drop(readiness);

    Ok(PipeliningVerifierBackend {
        port,
        max_observed_batch,
        commands_served,
        batch_ready_notify,
        release_reply_gate: gate_tx,
        _handle: handle,
    })
}

async fn spawn_simple_article_backend(
    has_predicate: Arc<dyn Fn(&str) -> bool + Send + Sync>,
) -> Result<(u16, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind("0.0.0.0:0").await?;
    let port = listener.local_addr()?.port();
    let requests_received = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests_received);

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let pred = Arc::clone(&has_predicate);
            let req_count = Arc::clone(&counter);
            tokio::spawn(async move {
                if stream.write_all(b"200 MockSimple Ready\r\n").await.is_err() {
                    return;
                }
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    let upper = trimmed.to_ascii_uppercase();
                    let writer = reader.get_mut();
                    if upper == "COMPRESS DEFLATE" {
                        if writer.write_all(b"500 Not supported\r\n").await.is_err() {
                            break;
                        }
                    } else if upper == "MODE READER" {
                        if writer.write_all(b"200 Posting allowed\r\n").await.is_err() {
                            break;
                        }
                    } else if upper == "DATE" {
                        if writer.write_all(b"111 20261203000000\r\n").await.is_err() {
                            break;
                        }
                    } else if upper == "QUIT" {
                        let _ = writer.write_all(b"205 Goodbye\r\n").await;
                        break;
                    } else if upper.starts_with("BODY ")
                        && let Some(msg_id) = trimmed.split_whitespace().nth(1)
                    {
                        req_count.fetch_add(1, Ordering::SeqCst);
                        let resp = if pred(msg_id) {
                            build_body_response(msg_id)
                        } else {
                            b"430 No such article\r\n".to_vec()
                        };
                        if writer.write_all(&resp).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    } else if writer.write_all(b"500 Unknown\r\n").await.is_err() {
                        break;
                    }
                    line.clear();
                }
            });
        }
    });

    let mut readiness = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    read_line_from_stream(&mut readiness, "mock simple backend readiness").await?;
    drop(readiness);

    Ok((port, requests_received, handle))
}

fn pipeline_server(name: &str, host: &str, port: u16, max_connections: usize, tier: u8) -> Server {
    let mut server =
        create_test_server_config_with_max_connections(host, port, name, max_connections);
    server.tier = tier;
    server.backend_pipelining = true;
    server.pipeline_batch_size = 4;
    server.pipeline_queue_depth = 128;
    server
}

#[tokio::test]
async fn cross_client_pipelining_multiplexes_d1_clients_onto_single_backend_connection()
-> Result<()> {
    let backend = spawn_pipelining_verifier_backend(2, false, false).await?;

    let config = Config {
        servers: vec![pipeline_server(
            "SingleConnBackend",
            &independent_provider_host(0),
            backend.port,
            1,
            0,
        )],
        cache: Some(Cache {
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let metrics = proxy.metrics().clone();
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;

    // Connect 4 non-pipelining (d=1) clients before issuing requests so active_clients == 4 > 1.
    let mut clients = Vec::with_capacity(4);
    for _ in 0..4 {
        clients.push(connect_and_read_greeting(proxy_port).await?);
    }

    let mut handles = Vec::with_capacity(4);
    for (idx, mut client) in clients.into_iter().enumerate() {
        handles.push(tokio::spawn(async move {
            let mut reader = TestResponseReader::new();
            for round in 0..2 {
                let msg_id = format!("<pipe-c{idx}-r{round}@example.com>");
                let cmd = format!("BODY {msg_id}\r\n");
                client.write_all(cmd.as_bytes()).await?;
                let resp = reader.read_response(&mut client, RequestKind::Body).await?;
                assert_eq!(parse_status(&resp), StatusCode::new(222));
                assert!(
                    resp.contains(&format!("payload-for-{msg_id}")),
                    "client {idx} round {round} got mismatched response: {resp}"
                );
            }
            Result::<()>::Ok(())
        }));
    }

    for handle in handles {
        handle.await??;
    }

    assert!(
        backend.max_observed_batch.load(Ordering::SeqCst) >= 2,
        "backend must observe >= 2 pipelined commands on the single connection, saw {}",
        backend.max_observed_batch.load(Ordering::SeqCst)
    );
    let snap = metrics.snapshot(None);
    assert!(
        snap.pipeline_requests_queued.get() >= 8,
        "expected >= 8 queued pipeline requests, got {}",
        snap.pipeline_requests_queued.get()
    );
    assert_eq!(
        snap.pipeline_requests_completed.get(),
        snap.pipeline_requests_queued.get(),
        "all queued pipeline requests should complete"
    );
    assert!(
        snap.pipeline_batches.get() >= 1,
        "expected at least 1 pipelined multi-request batch"
    );

    Ok(())
}

#[tokio::test]
async fn single_client_uses_direct_path_without_pipeline_queue() -> Result<()> {
    let backend = spawn_pipelining_verifier_backend(1, false, false).await?;

    let config = Config {
        servers: vec![pipeline_server(
            "DirectBackend",
            &independent_provider_host(0),
            backend.port,
            1,
            0,
        )],
        cache: Some(Cache {
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let metrics = proxy.metrics().clone();
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;

    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();

    client.write_all(b"BODY <direct-1@example.com>\r\n").await?;
    let resp = reader.read_response(&mut client, RequestKind::Body).await?;
    assert_eq!(parse_status(&resp), StatusCode::new(222));
    assert!(resp.contains("payload-for-<direct-1@example.com>"));

    let snap = metrics.snapshot(None);
    assert_eq!(
        snap.pipeline_requests_queued.get(),
        0,
        "single client (active_clients <= tier_capacity) must stay on the direct path"
    );

    Ok(())
}

#[tokio::test]
async fn cross_client_pipelining_preserves_430_retry_tiers() -> Result<()> {
    // Tier 0 A: always 430.
    let (tier0_a_port, _tier0_a_reqs, _h1) =
        spawn_simple_article_backend(Arc::new(|_| false)).await?;
    // Tier 0 B: serves tier0-* articles, returns 430 for tier1-* articles.
    let (tier0_b_port, _tier0_b_reqs, _h2) =
        spawn_simple_article_backend(Arc::new(|msg_id| msg_id.contains("tier0"))).await?;
    // Tier 1 C: serves everything; must NOT be contacted while Tier 0 has the article.
    let (tier1_c_port, tier1_c_reqs, _h3) =
        spawn_simple_article_backend(Arc::new(|_| true)).await?;

    let config = Config {
        servers: vec![
            pipeline_server("Tier0A", &independent_provider_host(0), tier0_a_port, 1, 0),
            pipeline_server("Tier0B", &independent_provider_host(1), tier0_b_port, 1, 0),
            pipeline_server("Tier1C", &independent_provider_host(2), tier1_c_port, 1, 1),
        ],
        cache: Some(Cache {
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let metrics = proxy.metrics().clone();
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;

    // 4 clients > Tier 0 capacity (2) so cross-client pipelining is active.
    let mut clients = Vec::with_capacity(4);
    for _ in 0..4 {
        clients.push(connect_and_read_greeting(proxy_port).await?);
    }

    // Round 1: articles exist on Tier 0 B -> all clients succeed, Tier 1 C untouched.
    let mut handles = Vec::with_capacity(4);
    for (idx, mut client) in clients.into_iter().enumerate() {
        handles.push(tokio::spawn(async move {
            let mut reader = TestResponseReader::new();
            let msg_id = format!("<tier0-art-{idx}@example.com>");
            let cmd = format!("BODY {msg_id}\r\n");
            client.write_all(cmd.as_bytes()).await?;
            let resp = reader.read_response(&mut client, RequestKind::Body).await?;
            assert_eq!(parse_status(&resp), StatusCode::new(222));
            assert!(resp.contains(&format!("payload-for-{msg_id}")));
            Result::<tokio::net::TcpStream>::Ok(client)
        }));
    }

    let mut clients = Vec::with_capacity(4);
    for handle in handles {
        clients.push(handle.await??);
    }

    assert_eq!(
        tier1_c_reqs.load(Ordering::SeqCst),
        0,
        "Tier 1 backend must not be queried when Tier 0 serves the article"
    );
    assert!(
        metrics.snapshot(None).pipeline_requests_queued.get() > 0,
        "expected Tier 0 requests to use cross-client backend pipelining"
    );

    // Round 2: articles missing from both Tier 0 backends -> fall back to Tier 1 C.
    let mut handles = Vec::with_capacity(4);
    for (idx, mut client) in clients.into_iter().enumerate() {
        handles.push(tokio::spawn(async move {
            let mut reader = TestResponseReader::new();
            let msg_id = format!("<tier1-art-{idx}@example.com>");
            let cmd = format!("BODY {msg_id}\r\n");
            client.write_all(cmd.as_bytes()).await?;
            let resp = reader.read_response(&mut client, RequestKind::Body).await?;
            assert_eq!(parse_status(&resp), StatusCode::new(222));
            assert!(resp.contains(&format!("payload-for-{msg_id}")));
            Result::<()>::Ok(())
        }));
    }

    for handle in handles {
        handle.await??;
    }

    assert_eq!(
        tier1_c_reqs.load(Ordering::SeqCst),
        4,
        "all 4 tier1-only articles must fall back to Tier 1 after Tier 0 returns 430"
    );

    Ok(())
}

#[tokio::test]
async fn cross_client_pipelining_handles_client_disconnect_mid_burst() -> Result<()> {
    // Hold replies until we explicitly disconnect client 1 after both commands are in flight.
    let backend = spawn_pipelining_verifier_backend(2, true, false).await?;

    let config = Config {
        servers: vec![pipeline_server(
            "DisconnectTestBackend",
            &independent_provider_host(0),
            backend.port,
            1,
            0,
        )],
        cache: Some(Cache {
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;

    let mut client1 = connect_and_read_greeting(proxy_port).await?;
    let mut client2 = connect_and_read_greeting(proxy_port).await?;

    let batch_ready = backend.batch_ready_notify.notified();
    tokio::pin!(batch_ready);
    batch_ready.as_mut().enable();

    client1
        .write_all(b"BODY <drop-client@example.com>\r\n")
        .await?;
    client2
        .write_all(b"BODY <keep-client@example.com>\r\n")
        .await?;

    tokio::time::timeout(Duration::from_secs(3), batch_ready).await?;

    // Disconnect client 1 while both commands are in flight on the backend socket.
    drop(client1);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Release backend replies: worker drains response 1 (dropped client) and delivers response 2.
    let _ = backend.release_reply_gate.send(true);

    let mut reader = TestResponseReader::new();
    let resp = tokio::time::timeout(
        Duration::from_secs(3),
        reader.read_response(&mut client2, RequestKind::Body),
    )
    .await??;
    assert_eq!(parse_status(&resp), StatusCode::new(222));
    assert!(
        resp.contains("payload-for-<keep-client@example.com>"),
        "surviving client must receive its own body cleanly, got: {resp}"
    );

    Ok(())
}

#[tokio::test]
async fn cross_client_pipelining_retries_cleanly_on_backend_disconnect_mid_window() -> Result<()> {
    // Backend 1 drops the socket as soon as 2 pipelined commands arrive.
    let flaky_backend = spawn_pipelining_verifier_backend(2, false, true).await?;
    // Backend 2 serves all articles reliably.
    let (healthy_port, _healthy_reqs, _h) =
        spawn_simple_article_backend(Arc::new(|_| true)).await?;

    let config = Config {
        servers: vec![
            pipeline_server(
                "FlakyBackend",
                &independent_provider_host(0),
                flaky_backend.port,
                1,
                0,
            ),
            pipeline_server(
                "HealthyBackend",
                &independent_provider_host(1),
                healthy_port,
                1,
                0,
            ),
        ],
        cache: Some(Cache {
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;

    // 4 clients > 2 Tier-0 connections so both backends pipeline.
    let mut clients = Vec::with_capacity(4);
    for _ in 0..4 {
        clients.push(connect_and_read_greeting(proxy_port).await?);
    }

    let mut handles = Vec::with_capacity(4);
    for (idx, mut client) in clients.into_iter().enumerate() {
        handles.push(tokio::spawn(async move {
            let mut reader = TestResponseReader::new();
            let msg_id = format!("<failover-{idx}@example.com>");
            let cmd = format!("BODY {msg_id}\r\n");
            client.write_all(cmd.as_bytes()).await?;
            let resp = tokio::time::timeout(
                Duration::from_secs(5),
                reader.read_response(&mut client, RequestKind::Body),
            )
            .await??;
            assert_eq!(parse_status(&resp), StatusCode::new(222));
            assert!(
                resp.contains(&format!("payload-for-{msg_id}")),
                "client {idx} expected retry payload for {msg_id}, got: {resp}"
            );
            Result::<()>::Ok(())
        }));
    }

    for handle in handles {
        handle.await??;
    }

    Ok(())
}

#[tokio::test]
async fn cross_client_pipelining_caches_payload_when_enabled() -> Result<()> {
    let backend = spawn_pipelining_verifier_backend(2, false, false).await?;

    let config = Config {
        servers: vec![pipeline_server(
            "CachingBackend",
            &independent_provider_host(0),
            backend.port,
            1,
            0,
        )],
        cache: Some(Cache {
            adaptive_precheck: false,
            store_article_bodies: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;

    let mut client1 = connect_and_read_greeting(proxy_port).await?;
    let mut client2 = connect_and_read_greeting(proxy_port).await?;
    let mut client3 = connect_and_read_greeting(proxy_port).await?;

    // Fetch two distinct articles concurrently so they pipeline onto the single backend connection.
    let h1 = tokio::spawn(async move {
        let mut reader = TestResponseReader::new();
        client1
            .write_all(b"BODY <cached-a@example.com>\r\n")
            .await?;
        let resp = reader
            .read_response(&mut client1, RequestKind::Body)
            .await?;
        assert_eq!(parse_status(&resp), StatusCode::new(222));
        assert!(resp.contains("payload-for-<cached-a@example.com>"));
        Result::<()>::Ok(())
    });
    let h2 = tokio::spawn(async move {
        let mut reader = TestResponseReader::new();
        client2
            .write_all(b"BODY <cached-b@example.com>\r\n")
            .await?;
        let resp = reader
            .read_response(&mut client2, RequestKind::Body)
            .await?;
        assert_eq!(parse_status(&resp), StatusCode::new(222));
        assert!(resp.contains("payload-for-<cached-b@example.com>"));
        Result::<()>::Ok(())
    });

    h1.await??;
    h2.await??;
    assert_eq!(backend.commands_served.load(Ordering::SeqCst), 2);

    // Allow the background cache upsert task to finish, then verify a cache hit avoids the backend.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut reader = TestResponseReader::new();
    client3
        .write_all(b"BODY <cached-a@example.com>\r\n")
        .await?;
    let resp = reader
        .read_response(&mut client3, RequestKind::Body)
        .await?;
    assert_eq!(parse_status(&resp), StatusCode::new(222));
    assert!(resp.contains("payload-for-<cached-a@example.com>"));
    assert_eq!(
        backend.commands_served.load(Ordering::SeqCst),
        2,
        "cached pipelined article must be served from cache without another backend round-trip"
    );

    Ok(())
}

#[tokio::test]
async fn cross_client_pipelining_splices_large_768k_bodies_with_exact_payloads() -> Result<()> {
    fn large_body_for(msg_id: &str) -> Vec<u8> {
        let seed = msg_id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
        let fill = b'A'.wrapping_add(seed % 26);
        let mut out = format!("222 0 {msg_id} body follows\r\n").into_bytes();
        let line = [fill; 126];
        for _ in 0..(768 * 1024 / 128) {
            out.extend_from_slice(&line);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b".\r\n");
        out
    }

    let listener = TcpListener::bind("0.0.0.0:0").await?;
    let backend_port = listener.local_addr()?.port();
    let _backend_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                if stream
                    .write_all(b"200 MockLargePipe Ready\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    let upper = trimmed.to_ascii_uppercase();
                    let writer = reader.get_mut();
                    if upper == "COMPRESS DEFLATE" {
                        if writer.write_all(b"500 Not supported\r\n").await.is_err() {
                            break;
                        }
                    } else if upper == "MODE READER" {
                        if writer.write_all(b"200 Posting allowed\r\n").await.is_err() {
                            break;
                        }
                    } else if upper == "DATE" {
                        if writer.write_all(b"111 20261203000000\r\n").await.is_err() {
                            break;
                        }
                    } else if upper == "QUIT" {
                        let _ = writer.write_all(b"205 Goodbye\r\n").await;
                        break;
                    } else if upper.starts_with("BODY ")
                        && let Some(msg_id) = trimmed.split_whitespace().nth(1)
                    {
                        let body = large_body_for(msg_id);
                        if writer.write_all(&body).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    } else if writer.write_all(b"500 Unknown\r\n").await.is_err() {
                        break;
                    }
                    line.clear();
                }
            });
        }
    });

    let config = Config {
        servers: vec![pipeline_server(
            "LargeSpliceBackend",
            &independent_provider_host(0),
            backend_port,
            1,
            0,
        )],
        cache: Some(Cache {
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let metrics = proxy.metrics().clone();
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;

    // 4 non-pipelining clients over 1 backend connection, 3 rounds each of 768 KiB bodies:
    // round 0 warms up into SpliceLargeBodies, rounds 1-2 exercise spliced cross-client pipelining.
    let mut clients = Vec::with_capacity(4);
    for _ in 0..4 {
        clients.push(connect_and_read_greeting(proxy_port).await?);
    }

    let mut handles = Vec::with_capacity(4);
    for (idx, mut client) in clients.into_iter().enumerate() {
        handles.push(tokio::spawn(async move {
            let mut reader = TestResponseReader::new();
            for round in 0..3 {
                let msg_id = format!("<large-c{idx}-r{round}@example.com>");
                let cmd = format!("BODY {msg_id}\r\n");
                client.write_all(cmd.as_bytes()).await?;
                let resp = tokio::time::timeout(
                    Duration::from_secs(10),
                    reader.read_response(&mut client, RequestKind::Body),
                )
                .await??;
                let expected = large_body_for(&msg_id);
                assert_eq!(parse_status(&resp), StatusCode::new(222));
                assert_eq!(
                    resp.as_bytes(),
                    expected.as_slice(),
                    "large spliced pipelined body mismatch for {msg_id}"
                );
            }
            Result::<()>::Ok(())
        }));
    }

    for handle in handles {
        handle.await??;
    }

    let snap = metrics.snapshot(None);
    assert!(snap.pipeline_requests_queued.get() >= 12);
    assert_eq!(
        snap.pipeline_requests_completed.get(),
        snap.pipeline_requests_queued.get()
    );

    Ok(())
}

#[tokio::test]
async fn stalled_front_writer_releases_single_backend_for_undelivered_sibling() -> Result<()> {
    async fn next_body(reader: &mut BufReader<tokio::net::TcpStream>) -> Result<String> {
        let mut line = String::new();
        loop {
            line.clear();
            anyhow::ensure!(reader.read_line(&mut line).await? > 0, "unexpected EOF");
            let reply = match line.trim_end() {
                "MODE READER" => "200 Reader mode\r\n",
                "COMPRESS DEFLATE" => "500 Unsupported\r\n",
                "DATE" => "111 20261203000000\r\n",
                command => return Ok(command.to_owned()),
            };
            reader.get_mut().write_all(reply.as_bytes()).await?;
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let (front_tx, front_rx) = tokio::sync::oneshot::channel();
    let backend = tokio::spawn(async move {
        let mut first = BufReader::new(listener.accept().await?.0);
        first.get_mut().write_all(b"200 Ready\r\n").await?;
        assert_eq!(next_body(&mut first).await?, "BODY <stall@example.com>");
        front_tx.send(()).unwrap();
        assert_eq!(next_body(&mut first).await?, "BODY <fast@example.com>");
        // Leave the first response incomplete. An unbounded drain would also
        // prevent the worker from serving the second request.
        let mut payload = b"222 0 <stall@example.com> body follows\r\n".to_vec();
        payload.extend_from_slice(&b"0123456789abcdef\r\n".repeat(128 * 1024));
        let _ = first.get_mut().write_all(&payload).await;
        let mut fresh = BufReader::new(listener.accept().await?.0);
        fresh.get_mut().write_all(b"200 Ready\r\n").await?;
        assert_eq!(next_body(&mut fresh).await?, "BODY <fast@example.com>");
        fresh
            .get_mut()
            .write_all(&build_body_response("<fast@example.com>"))
            .await?;
        Result::<()>::Ok(())
    });
    let mut config = Config {
        servers: vec![pipeline_server("Shared", "127.0.0.1", port, 1, 0)],
        ..Default::default()
    };
    config.memory.socket_send_buffer_size = 32 * 1024;
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    let mut slow = connect_and_read_greeting(proxy_port).await?;
    let mut fast = connect_and_read_greeting(proxy_port).await?;
    socket2::SockRef::from(&slow).set_recv_buffer_size(32 * 1024)?;
    slow.write_all(b"BODY <stall@example.com>\r\n").await?;
    tokio::time::timeout(Duration::from_secs(3), front_rx).await??;
    fast.write_all(b"BODY <fast@example.com>\r\n").await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), slow.peek(&mut [0])).await??,
        1
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(9), fast.peek(&mut [0])).await??,
        1
    );
    let response = TestResponseReader::new()
        .read_response(&mut fast, RequestKind::Body)
        .await?;
    assert_eq!(
        response.as_bytes(),
        build_body_response("<fast@example.com>")
    );
    backend.await??;
    Ok(())
}

#[tokio::test]
async fn stalled_pipelined_client_bounds_retained_buffers_without_starving_fast_client()
-> Result<()> {
    fn one_mib_body_for(msg_id: &str) -> Vec<u8> {
        let seed = msg_id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
        let fill = b'A'.wrapping_add(seed % 26);
        let mut out = format!("222 0 {msg_id} body follows\r\n").into_bytes();
        let line = [fill; 126];
        for _ in 0..(1024 * 1024 / 128) {
            out.extend_from_slice(&line);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b".\r\n");
        out
    }

    fn resident_rss_bytes() -> u64 {
        let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
            return 0;
        };
        let pages: u64 = statm
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        pages.saturating_mul(4096)
    }

    async fn measure_stalled_window(
        depth: usize,
        backend_pipelining: bool,
        one_mib_body_for: fn(&str) -> Vec<u8>,
        resident_rss_bytes: fn() -> u64,
    ) -> Result<()> {
        let listener = TcpListener::bind("0.0.0.0:0").await?;
        let backend_port = listener.local_addr()?.port();
        let backend_responses = Arc::new(AtomicUsize::new(0));
        let backend_responses_counter = Arc::clone(&backend_responses);

        let backend_task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let counter = Arc::clone(&backend_responses_counter);
                tokio::spawn(async move {
                    if stream
                        .write_all(b"200 BoundedRetention Ready\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let mut reader = BufReader::new(stream);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let trimmed = line.trim();
                        let parts: Vec<&str> = trimmed.split_whitespace().collect();
                        let writer = reader.get_mut();
                        match parts.as_slice() {
                            ["COMPRESS", "DEFLATE"] => {
                                if writer.write_all(b"500 Not supported\r\n").await.is_err() {
                                    break;
                                }
                            }
                            ["MODE", "READER"] => {
                                if writer.write_all(b"200 Posting allowed\r\n").await.is_err() {
                                    break;
                                }
                            }
                            ["DATE"] => {
                                if writer.write_all(b"111 20261205000000\r\n").await.is_err() {
                                    break;
                                }
                            }
                            ["QUIT"] => {
                                let _ = writer.write_all(b"205 Goodbye\r\n").await;
                                break;
                            }
                            ["BODY", msg_id] => {
                                let body = one_mib_body_for(msg_id);
                                if writer.write_all(&body).await.is_err() {
                                    break;
                                }
                                counter.fetch_add(1, Ordering::SeqCst);
                            }
                            _ => {
                                if writer.write_all(b"500 Unknown\r\n").await.is_err() {
                                    break;
                                }
                            }
                        }
                        line.clear();
                    }
                });
            }
        });

        let mut server = pipeline_server(
            "BoundedRetentionBackend",
            &independent_provider_host(0),
            backend_port,
            2,
            0,
        );
        server.backend_pipelining = backend_pipelining;
        server.pipeline_batch_size = depth.max(2);
        let config = Config {
            servers: vec![server],
            cache: Some(Cache {
                adaptive_precheck: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
        let buffer_pool = proxy.buffer_pool().clone();
        let rss_before = resident_rss_bytes();
        let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;

        // Shrink stalled client's TCP recv window so 1 MiB responses quickly
        // backpressure proxy writes even at d=1.
        let mut stalled_client = connect_and_read_greeting(proxy_port).await?;
        let _ = socket2::SockRef::from(&stalled_client).set_recv_buffer_size(64 * 1024);

        let mut burst = String::new();
        for i in 0..depth {
            burst.push_str(&format!("BODY <stalled-d{depth}-{i}@example.com>\r\n"));
        }
        stalled_client.write_all(burst.as_bytes()).await?;
        stalled_client.flush().await?;

        let mut peak_buffers_in_use = 0usize;
        let mut peak_rss = resident_rss_bytes();
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let (_, in_use, _) = buffer_pool.stats();
            peak_buffers_in_use = peak_buffers_in_use.max(in_use);
            peak_rss = peak_rss.max(resident_rss_bytes());
        }

        // Fast active client on same proxy/backend completes 4 x 1 MiB bodies cleanly
        // while `stalled_client` stops calling read().
        let fast_start = std::time::Instant::now();
        let mut fast_client = connect_and_read_greeting(proxy_port).await?;
        let mut fast_reader = TestResponseReader::new();
        for idx in 0..4 {
            let (_, in_use, _) = buffer_pool.stats();
            peak_buffers_in_use = peak_buffers_in_use.max(in_use);
            let msg_id = format!("<fast-d{depth}-{idx}@example.com>");
            let cmd = format!("BODY {msg_id}\r\n");
            fast_client.write_all(cmd.as_bytes()).await?;
            let resp = tokio::time::timeout(
                Duration::from_secs(5),
                fast_reader.read_response(&mut fast_client, RequestKind::Body),
            )
            .await??;
            assert_eq!(parse_status(&resp), StatusCode::new(222));
            assert_eq!(resp.as_bytes(), one_mib_body_for(&msg_id).as_slice());
        }
        let fast_elapsed = fast_start.elapsed();
        peak_rss = peak_rss.max(resident_rss_bytes());

        drop(fast_client);
        drop(stalled_client);

        for _ in 0..50 {
            if buffer_pool.buffers_in_use() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let leaked_buffers = buffer_pool.buffers_in_use();
        let _rss_delta_kib = peak_rss.saturating_sub(rss_before) / 1024;

        assert!(
            peak_buffers_in_use <= 2,
            "stalled window depth={depth} must stay bounded to single active PooledBuffer per connection (peak_in_use={peak_buffers_in_use})"
        );
        assert_eq!(
            leaked_buffers, 0,
            "dropping stalled client must release all pooled buffers"
        );
        assert!(
            fast_elapsed < Duration::from_secs(3),
            "fast client stalled behind slow client: {fast_elapsed:?}"
        );

        backend_task.abort();
        Ok(())
    }

    measure_stalled_window(1, false, one_mib_body_for, resident_rss_bytes).await?;
    measure_stalled_window(16, false, one_mib_body_for, resident_rss_bytes).await?;
    measure_stalled_window(16, true, one_mib_body_for, resident_rss_bytes).await?;
    Ok(())
}
