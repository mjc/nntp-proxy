//! Regression tests for per-command backend pool ownership.

use anyhow::Result;
use nntp_proxy::config::{Cache, Config, Memory};
use nntp_proxy::protocol::{RequestKind, StatusCode};
use nntp_proxy::session::TestResponseReader;
use nntp_proxy::{NntpProxy, RoutingMode};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpSocket};

use crate::test_helpers::{
    connect_and_read_greeting, create_test_server_config_with_max_connections,
    send_command_read_line, spawn_test_proxy_on_random_port, wait_for_server,
};

struct CountingBackend {
    port: u16,
    accepts: Arc<AtomicUsize>,
    stat_requests: Arc<AtomicUsize>,
    _handle: tokio::task::JoinHandle<()>,
}

async fn spawn_counting_stat_backend() -> Result<CountingBackend> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let stat_requests = Arc::new(AtomicUsize::new(0));
    let accepts_for_task = Arc::clone(&accepts);
    let requests_for_task = Arc::clone(&stat_requests);

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepts_for_task.fetch_add(1, Ordering::SeqCst);
            let requests = Arc::clone(&requests_for_task);

            tokio::spawn(async move {
                if stream
                    .write_all(b"200 CountingBackend Ready\r\n")
                    .await
                    .is_err()
                {
                    return;
                }

                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let cmd = line.trim().to_uppercase();
                    let writer = reader.get_mut();

                    if cmd.starts_with("STAT") {
                        requests.fetch_add(1, Ordering::SeqCst);
                        if writer
                            .write_all(b"223 0 <pool-release@example.com> status\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else if cmd.starts_with("BODY") {
                        if writer
                            .write_all(b"222 0 <body@example.com> body\r\nhello\r\n.\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else if cmd.starts_with("DATE") {
                        let _ = writer.write_all(b"111 20260520000000\r\n").await;
                    } else if cmd.starts_with("QUIT") {
                        let _ = writer.write_all(b"205 Goodbye\r\n").await;
                        break;
                    } else {
                        let _ = writer.write_all(b"200 OK\r\n").await;
                    }
                    line.clear();
                }
            });
        }
    });

    // The greeting is sent after the accept counter advances. TCP connection
    // readiness alone can leave a probe pending when tests take their snapshot.
    let mut readiness = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    crate::test_helpers::read_line_from_stream(&mut readiness, "counting backend readiness")
        .await?;
    drop(readiness);

    Ok(CountingBackend {
        port,
        accepts,
        stat_requests,
        _handle: handle,
    })
}

async fn spawn_single_slot_per_command_proxy(backend_port: u16) -> Result<u16> {
    spawn_per_command_proxy(backend_port, 1).await
}

async fn spawn_per_command_proxy(backend_port: u16, max_connections: usize) -> Result<u16> {
    let config = Config {
        servers: vec![create_test_server_config_with_max_connections(
            "127.0.0.1",
            backend_port,
            "CountingBackend",
            max_connections,
        )],
        cache: Some(Cache {
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    spawn_test_proxy_on_random_port(proxy, true).await
}

#[tokio::test]
async fn per_command_releases_backend_connection_between_client_batches() -> Result<()> {
    let backend = spawn_counting_stat_backend().await?;
    let proxy_port = spawn_single_slot_per_command_proxy(backend.port).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut idle_client = connect_and_read_greeting(proxy_port).await?;
    let first = send_command_read_line(&mut idle_client, "STAT <first@example.com>").await?;
    assert!(
        first.starts_with("223"),
        "first STAT should succeed, got {first:?}"
    );

    let mut second_client = connect_and_read_greeting(proxy_port).await?;
    let second = tokio::time::timeout(
        Duration::from_millis(500),
        send_command_read_line(&mut second_client, "STAT <second@example.com>"),
    )
    .await
    .map_err(|_| anyhow::anyhow!("second client blocked waiting for the only backend slot"))??;

    assert!(
        second.starts_with("223"),
        "second STAT should succeed, got {second:?}"
    );
    assert_eq!(backend.stat_requests.load(Ordering::SeqCst), 2);

    Ok(())
}

#[tokio::test]
async fn per_command_reuses_backend_connection_inside_one_pipeline_batch() -> Result<()> {
    let backend = spawn_counting_stat_backend().await?;
    let proxy_port = spawn_single_slot_per_command_proxy(backend.port).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;
    let accepts_before_commands = backend.accepts.load(Ordering::SeqCst);

    let mut client = connect_and_read_greeting(proxy_port).await?;
    client
        .write_all(b"STAT <first@example.com>\r\nSTAT <second@example.com>\r\n")
        .await?;

    let first = crate::test_helpers::read_line_from_stream(&mut client, "first STAT").await?;
    let second = crate::test_helpers::read_line_from_stream(&mut client, "second STAT").await?;

    assert!(first.starts_with("223"), "first STAT got {first:?}");
    assert!(second.starts_with("223"), "second STAT got {second:?}");
    assert_eq!(backend.stat_requests.load(Ordering::SeqCst), 2);
    assert_eq!(
        backend.accepts.load(Ordering::SeqCst),
        accepts_before_commands + 1,
        "pipelined commands in one batch should reuse one backend connection"
    );

    Ok(())
}

#[tokio::test]
async fn per_command_pipeline_uses_idle_pool_capacity_before_reusing_connection() -> Result<()> {
    let backend = spawn_counting_stat_backend().await?;
    let proxy_port = spawn_per_command_proxy(backend.port, 2).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;
    let accepts_before_commands = backend.accepts.load(Ordering::SeqCst);

    let mut client = connect_and_read_greeting(proxy_port).await?;
    client
        .write_all(b"STAT <first@example.com>\r\nSTAT <second@example.com>\r\n")
        .await?;

    let first = crate::test_helpers::read_line_from_stream(&mut client, "first STAT").await?;
    let second = crate::test_helpers::read_line_from_stream(&mut client, "second STAT").await?;

    assert!(first.starts_with("223"), "first STAT got {first:?}");
    assert!(second.starts_with("223"), "second STAT got {second:?}");
    assert_eq!(backend.stat_requests.load(Ordering::SeqCst), 2);
    assert_eq!(
        backend.accepts.load(Ordering::SeqCst),
        accepts_before_commands + 2,
        "pipelined commands should use another backend connection before reusing a checked-out one"
    );

    Ok(())
}

#[tokio::test]
async fn per_command_releases_backend_connection_after_trailing_non_pipelineable_command()
-> Result<()> {
    let backend = spawn_counting_stat_backend().await?;
    let proxy_port = spawn_single_slot_per_command_proxy(backend.port).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut client = connect_and_read_greeting(proxy_port).await?;
    client
        .write_all(b"STAT <first@example.com>\r\nDATE\r\n")
        .await?;

    let stat = crate::test_helpers::read_line_from_stream(&mut client, "STAT").await?;
    let date = crate::test_helpers::read_line_from_stream(&mut client, "DATE").await?;
    assert!(stat.starts_with("223"), "STAT got {stat:?}");
    assert!(date.starts_with("111"), "DATE got {date:?}");

    let mut second_client = connect_and_read_greeting(proxy_port).await?;
    let second = tokio::time::timeout(
        Duration::from_millis(500),
        send_command_read_line(&mut second_client, "STAT <second@example.com>"),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!("second client blocked after a batch with a trailing command")
    })??;

    assert!(second.starts_with("223"), "second STAT got {second:?}");

    Ok(())
}

#[tokio::test]
async fn per_command_releases_backend_connection_after_single_non_pipelineable_command()
-> Result<()> {
    let backend = spawn_counting_stat_backend().await?;
    let proxy_port = spawn_single_slot_per_command_proxy(backend.port).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut idle_client = connect_and_read_greeting(proxy_port).await?;
    let date = send_command_read_line(&mut idle_client, "DATE").await?;
    assert!(date.starts_with("111"), "DATE got {date:?}");

    let mut second_client = connect_and_read_greeting(proxy_port).await?;
    let second = tokio::time::timeout(
        Duration::from_millis(500),
        send_command_read_line(&mut second_client, "STAT <after-date@example.com>"),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!("second client blocked after a single non-pipelineable command")
    })??;

    assert!(second.starts_with("223"), "second STAT got {second:?}");

    Ok(())
}

async fn send_command_with_reader(
    stream: &mut tokio::net::TcpStream,
    reader: &mut TestResponseReader,
    command: &str,
    kind: RequestKind,
) -> Result<String> {
    stream
        .write_all(format!("{command}\r\n").as_bytes())
        .await?;
    reader.read_response(stream, kind).await
}

fn assert_response_status(response: &str, expected: u16, context: &str) {
    let preview: String = response.chars().take(120).collect();
    assert_eq!(
        StatusCode::parse(response.as_bytes()),
        Some(StatusCode::new(expected)),
        "{context} should return status {expected}, got {preview:?}"
    );
}

#[tokio::test]
async fn per_command_depth_one_reuses_backend_connection_across_batches() -> Result<()> {
    let backend = spawn_counting_stat_backend().await?;
    let proxy_port = spawn_per_command_proxy(backend.port, 4).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;
    let accepts_before_commands = backend.accepts.load(Ordering::SeqCst);

    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();
    for i in 0..5 {
        let reply = send_command_with_reader(
            &mut client,
            &mut reader,
            &format!("STAT <depth1-{i}@example.com>"),
            RequestKind::Stat,
        )
        .await?;
        assert_response_status(&reply, 223, &format!("depth-1 STAT #{i}"));
    }

    assert_eq!(backend.stat_requests.load(Ordering::SeqCst), 5);
    assert_eq!(
        backend.accepts.load(Ordering::SeqCst),
        accepts_before_commands + 1,
        "consecutive depth-1 batches should reuse the same backend connection"
    );

    Ok(())
}

#[tokio::test]
async fn per_command_releases_retained_connection_after_idle_timeout() -> Result<()> {
    let backend = spawn_counting_stat_backend().await?;
    let config = Config {
        servers: vec![create_test_server_config_with_max_connections(
            "127.0.0.1",
            backend.port,
            "CountingBackend",
            1,
        )],
        cache: Some(Cache {
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let provider = proxy.connection_providers()[0].clone();
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();
    let reply = send_command_with_reader(
        &mut client,
        &mut reader,
        "STAT <idle-release@example.com>",
        RequestKind::Stat,
    )
    .await?;
    assert_response_status(&reply, 223, "STAT");

    tokio::time::timeout(Duration::from_secs(1), async {
        while provider.status_counts().available != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("retained connection was not released after idle timeout"))?;

    Ok(())
}

#[tokio::test]
async fn per_command_releases_retained_lease_before_writing_cached_payload() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let backend_port = listener.local_addr()?.port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let cached_backend_requests = Arc::new(AtomicUsize::new(0));
    let accepts_task = Arc::clone(&accepts);
    let cached_requests_task = Arc::clone(&cached_backend_requests);

    // 2 MiB body (< 4 MiB capture limit) saturates small TCP socket buffers when client pauses reading.
    let large_line = "A".repeat(1022) + "\r\n";
    let large_body = format!(
        "222 0 <cached@example.com>\r\n{}.\r\n",
        large_line.repeat(2048)
    );
    let large_body_bytes: Arc<[u8]> = Arc::from(large_body.into_bytes());

    let backend_handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepts_task.fetch_add(1, Ordering::SeqCst);
            let cached_reqs = Arc::clone(&cached_requests_task);
            let large_payload = Arc::clone(&large_body_bytes);

            tokio::spawn(async move {
                if stream
                    .write_all(b"200 CacheBodyBackend Ready\r\n")
                    .await
                    .is_err()
                {
                    return;
                }

                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let cmd = line.trim();
                    let writer = reader.get_mut();
                    if cmd.eq_ignore_ascii_case("BODY <cached@example.com>") {
                        cached_reqs.fetch_add(1, Ordering::SeqCst);
                        if writer.write_all(&large_payload).await.is_err() {
                            break;
                        }
                    } else if cmd.eq_ignore_ascii_case("BODY <miss-1@example.com>") {
                        if writer
                            .write_all(b"222 0 <miss-1@example.com> body\r\nmiss-1\r\n.\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else if cmd.eq_ignore_ascii_case("BODY <miss-2@example.com>") {
                        if writer
                            .write_all(b"222 0 <miss-2@example.com> body\r\nmiss-2\r\n.\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else if cmd.eq_ignore_ascii_case("QUIT") {
                        let _ = writer.write_all(b"205 Goodbye\r\n").await;
                        break;
                    } else {
                        let _ = writer.write_all(b"200 OK\r\n").await;
                    }
                    line.clear();
                }
            });
        }
    });

    let mut server = create_test_server_config_with_max_connections(
        "127.0.0.1",
        backend_port,
        "CacheBodyBackend",
        1,
    );
    // Exercise direct retained-lease behavior without cross-client backend pipelining.
    server.backend_pipelining = false;
    let config = Config {
        servers: vec![server],
        memory: Memory {
            socket_recv_buffer_size: 4096,
            socket_send_buffer_size: 4096,
            ..Default::default()
        },
        cache: Some(Cache {
            store_article_bodies: true,
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let provider = proxy.connection_providers()[0].clone();
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    // Warm the payload cache with the large article and wait for the slot to return to idle.
    let mut warmup = connect_and_read_greeting(proxy_port).await?;
    let mut warmup_reader = TestResponseReader::new();
    let warmup_reply = send_command_with_reader(
        &mut warmup,
        &mut warmup_reader,
        "BODY <cached@example.com>",
        RequestKind::Body,
    )
    .await?;
    assert_response_status(&warmup_reply, 222, "warmup BODY");
    drop(warmup);

    tokio::time::timeout(Duration::from_secs(1), async {
        while provider.status_counts().available != 1 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("backend slot did not return to pool after warmup"))?;
    let accepts_after_warmup = accepts.load(Ordering::SeqCst);

    // Connect client 1 with a tiny receive buffer so pausing reads stalls the proxy's TCP write.
    let socket1 = TcpSocket::new_v4()?;
    socket1.set_recv_buffer_size(4096)?;
    let mut client1 = socket1
        .connect(format!("127.0.0.1:{proxy_port}").parse()?)
        .await?;
    let mut reader1 = TestResponseReader::new();
    let greeting1 = reader1
        .read_response(&mut client1, RequestKind::Date)
        .await?;
    assert!(
        StatusCode::parse(greeting1.as_bytes()).is_some_and(|status| status.is_greeting()),
        "client1 should receive greeting, got {greeting1:?}"
    );
    let mut client2 = connect_and_read_greeting(proxy_port).await?;
    let mut reader2 = TestResponseReader::new();

    // Client 1 executes a miss and retains the sole backend connection.
    let miss1_reply = send_command_with_reader(
        &mut client1,
        &mut reader1,
        "BODY <miss-1@example.com>",
        RequestKind::Body,
    )
    .await?;
    assert_response_status(&miss1_reply, 222, "client1 miss-1 BODY");
    assert_eq!(provider.status_counts().available, 0);
    assert_eq!(provider.status_counts().size, 1);

    // Client 1 requests the cached large body and intentionally stops reading so the write blocks.
    client1.write_all(b"BODY <cached@example.com>\r\n").await?;

    // Retained backend lease must return to the pool immediately before writing the cached body.
    tokio::time::timeout(Duration::from_secs(1), async {
        while provider.status_counts().available != 1 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("client1 pinned backend lease across stalled cache-hit write"))?;

    // Client 2 acquires the sole backend slot for a cache miss while client 1's cache write is stalled.
    client2.write_all(b"BODY <miss-2@example.com>\r\n").await?;
    let miss2_reply = tokio::time::timeout(
        Duration::from_millis(500),
        reader2.read_response(&mut client2, RequestKind::Body),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!("client2 blocked waiting on client1's stalled cache-hit write")
    })??;
    assert_eq!(
        miss2_reply,
        "222 0 <miss-2@example.com> body\r\nmiss-2\r\n.\r\n"
    );

    // Now drain client 1's large cached response and verify full payload delivery and cache hit.
    let cached_reply = tokio::time::timeout(
        Duration::from_secs(2),
        reader1.read_response(&mut client1, RequestKind::Body),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out draining client1 cached response"))??;
    assert_response_status(&cached_reply, 222, "client1 cached BODY");
    assert_eq!(cached_reply.len(), warmup_reply.len());
    assert_eq!(cached_backend_requests.load(Ordering::SeqCst), 1);
    assert_eq!(accepts.load(Ordering::SeqCst), accepts_after_warmup);

    backend_handle.abort();
    Ok(())
}

#[tokio::test]
async fn per_command_waiter_releases_retained_lease_immediately() -> Result<()> {
    let backend = spawn_counting_stat_backend().await?;
    let mut server = create_test_server_config_with_max_connections(
        "127.0.0.1",
        backend.port,
        "CountingBackend",
        1,
    );
    // Exercise direct retained-lease wakeup without cross-client backend pipelining.
    server.backend_pipelining = false;
    let config = Config {
        servers: vec![server],
        cache: Some(Cache {
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let provider = proxy.connection_providers()[0].clone();
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;
    let accepts_before = backend.accepts.load(Ordering::SeqCst);

    let mut client1 = connect_and_read_greeting(proxy_port).await?;
    let mut reader1 = TestResponseReader::new();
    let mut client2 = connect_and_read_greeting(proxy_port).await?;
    let mut reader2 = TestResponseReader::new();

    let first = send_command_with_reader(
        &mut client1,
        &mut reader1,
        "STAT <retained@example.com>",
        RequestKind::Stat,
    )
    .await?;
    assert_response_status(&first, 223, "first STAT");
    assert_eq!(provider.status_counts().size, 1);
    assert_eq!(
        provider.status_counts().available,
        0,
        "client1 should retain the clean lease idle"
    );

    let start = std::time::Instant::now();
    let second = tokio::time::timeout(
        Duration::from_millis(500),
        send_command_with_reader(
            &mut client2,
            &mut reader2,
            "STAT <waiter@example.com>",
            RequestKind::Stat,
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("client2 timed out waiting for retained lease release"))??;
    let elapsed = start.elapsed();

    assert_response_status(&second, 223, "second STAT");
    assert!(
        elapsed < Duration::from_millis(15),
        "waiter should wake retained lease immediately without waiting for 20ms idle hold timeout (elapsed: {elapsed:?})"
    );
    assert_eq!(backend.stat_requests.load(Ordering::SeqCst), 2);
    assert_eq!(backend.accepts.load(Ordering::SeqCst), accepts_before + 1);

    Ok(())
}

#[tokio::test]
async fn per_command_adaptive_precheck_releases_retained_lease_before_checkout() -> Result<()> {
    let backend = spawn_counting_stat_backend().await?;
    let config = Config {
        servers: vec![create_test_server_config_with_max_connections(
            "127.0.0.1",
            backend.port,
            "CountingBackend",
            1,
        )],
        cache: Some(Cache {
            adaptive_precheck: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let provider = proxy.connection_providers()[0].clone();
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();
    let body = send_command_with_reader(
        &mut client,
        &mut reader,
        "BODY <a@example.com>",
        RequestKind::Body,
    )
    .await?;
    assert_response_status(&body, 222, "BODY");
    assert_eq!(provider.status_counts().size, 1);
    assert_eq!(
        provider.status_counts().available,
        0,
        "BODY should retain the clean lease idle across batches"
    );

    let start = std::time::Instant::now();
    let stat = tokio::time::timeout(
        Duration::from_millis(500),
        send_command_with_reader(
            &mut client,
            &mut reader,
            "STAT <b@example.com>",
            RequestKind::Stat,
        ),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!("STAT with adaptive_precheck self-deadlocked on retained backend lease")
    })??;
    let elapsed = start.elapsed();

    assert_response_status(&stat, 223, "STAT");
    assert!(
        elapsed < Duration::from_millis(250),
        "STAT should complete promptly without hitting pool timeout (elapsed: {elapsed:?})"
    );
    assert_eq!(backend.stat_requests.load(Ordering::SeqCst), 1);

    Ok(())
}

fn synthetic_4k_article_response(msgid: &str, seed: usize) -> String {
    let header =
        format!("220 0 {msgid}\r\nFrom: user{seed}@example.com\r\nSubject: Part {seed}\r\n\r\n");
    let line_payload = format!("Line-{seed:03}-{}", "X".repeat(120));
    let mut body = String::with_capacity(4300);
    body.push_str(&header);
    while body.len() < 4096 {
        body.push_str(&line_payload);
        body.push_str("\r\n");
    }
    body.push_str(".\r\n");
    body
}

async fn spawn_d32_article_backend(
    missing_mod_7: bool,
) -> Result<(
    u16,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let article_hits = Arc::new(AtomicUsize::new(0));
    let accepts_clone = Arc::clone(&accepts);
    let hits_clone = Arc::clone(&article_hits);

    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            accepts_clone.fetch_add(1, Ordering::SeqCst);
            let hits = Arc::clone(&hits_clone);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                if w.write_all(b"200 D32Backend Ready\r\n").await.is_err() {
                    return;
                }
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                let mut out_buf = Vec::with_capacity(16 * 4500);
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    loop {
                        let trimmed = line.trim();
                        if trimmed.eq_ignore_ascii_case("QUIT") {
                            if !out_buf.is_empty() {
                                let _ = w.write_all(&out_buf).await;
                                out_buf.clear();
                            }
                            let _ = w.write_all(b"205 Goodbye\r\n").await;
                            return;
                        }
                        if trimmed.eq_ignore_ascii_case("MODE READER") {
                            out_buf.extend_from_slice(b"200 Posting allowed\r\n");
                        } else if trimmed.eq_ignore_ascii_case("DATE") {
                            out_buf.extend_from_slice(b"111 20261202000000\r\n");
                        } else if let Some(msgid) = trimmed.strip_prefix("ARTICLE ") {
                            hits.fetch_add(1, Ordering::SeqCst);
                            let idx: usize = msgid
                                .trim_start_matches('<')
                                .split('@')
                                .next()
                                .and_then(|s| s.rsplit('-').next())
                                .and_then(|n| n.parse().ok())
                                .unwrap_or(0);
                            if missing_mod_7 && idx % 7 == 3 {
                                out_buf.extend_from_slice(b"430 No such article\r\n");
                            } else {
                                out_buf.extend_from_slice(
                                    synthetic_4k_article_response(msgid, idx).as_bytes(),
                                );
                            }
                        } else {
                            out_buf.extend_from_slice(b"500 Unknown command\r\n");
                        }

                        if reader.buffer().contains(&b'\n') {
                            line.clear();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    if !out_buf.is_empty() {
                        if w.write_all(&out_buf).await.is_err() {
                            return;
                        }
                        out_buf.clear();
                    }
                }
            });
        }
    });

    let mut readiness = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    crate::test_helpers::read_line_from_stream(&mut readiness, "d32 backend readiness").await?;
    drop(readiness);

    Ok((port, accepts, article_hits, handle))
}

#[tokio::test]
async fn per_command_d32_4k_article_batch_delivers_all_32_byte_exact() -> Result<()> {
    let (port, accepts, hits, handle) = spawn_d32_article_backend(false).await?;
    let accepts_before = accepts.load(Ordering::SeqCst);
    let config = Config {
        servers: vec![create_test_server_config_with_max_connections(
            "127.0.0.1",
            port,
            "D32Backend",
            1,
        )],
        cache: None,
        memory: Memory {
            buffer_pool_size: 256 * 1024,
            buffer_pool_count: 8,
            ..Default::default()
        },
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let provider = proxy.connection_providers()[0].clone();
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();

    let mut batch_wire = String::new();
    let mut expected = Vec::with_capacity(32);
    for k in 0..32usize {
        let msgid = format!("<d32-{k}@example.com>");
        batch_wire.push_str(&format!("ARTICLE {msgid}\r\n"));
        expected.push(synthetic_4k_article_response(&msgid, k));
    }
    client.write_all(batch_wire.as_bytes()).await?;
    client.flush().await?;

    let kinds = vec![RequestKind::Article; 32];
    let replies = tokio::time::timeout(
        Duration::from_secs(5),
        reader.read_responses(&mut client, &kinds),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out reading d=32 4 KiB article responses"))??;

    assert_eq!(replies.len(), 32);
    for (k, (actual, want)) in replies.iter().zip(expected.iter()).enumerate() {
        assert_eq!(actual, want, "response {k} mismatch");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 32);
    assert_eq!(accepts.load(Ordering::SeqCst), accepts_before + 1);

    drop(client);
    tokio::time::timeout(Duration::from_secs(1), async {
        while provider.status_counts().available != 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("backend slot did not return clean after d=32 batch"))?;

    handle.abort();
    Ok(())
}

#[tokio::test]
async fn per_command_d32_mixed_220_430_220_batch_records_430_availability_and_preserves_order()
-> Result<()> {
    let (port, _accepts, hits, handle) = spawn_d32_article_backend(true).await?;
    let config = Config {
        servers: vec![create_test_server_config_with_max_connections(
            "127.0.0.1",
            port,
            "D32MixedBackend",
            1,
        )],
        cache: Some(Cache {
            adaptive_precheck: false,
            store_article_bodies: false,
            ..Default::default()
        }),
        memory: Memory {
            buffer_pool_size: 256 * 1024,
            buffer_pool_count: 8,
            ..Default::default()
        },
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();

    let mut batch_wire = String::new();
    let mut expected = Vec::with_capacity(32);
    for k in 0..32usize {
        let msgid = format!("<mix-{k}@example.com>");
        batch_wire.push_str(&format!("ARTICLE {msgid}\r\n"));
        if k % 7 == 3 {
            expected.push("430 No such article\r\n".to_string());
        } else {
            expected.push(synthetic_4k_article_response(&msgid, k));
        }
    }
    client.write_all(batch_wire.as_bytes()).await?;
    client.flush().await?;

    let kinds = vec![RequestKind::Article; 32];
    let replies = tokio::time::timeout(
        Duration::from_secs(5),
        reader.read_responses(&mut client, &kinds),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out reading mixed d=32 batch"))??;

    for (k, (actual, want)) in replies.iter().zip(expected.iter()).enumerate() {
        assert_eq!(actual, want, "first mixed batch response {k} mismatch");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 32);

    // Allow async availability writes to finish, then replay the same d=32 batch.
    // All 5 missing IDs (3, 10, 17, 24, 31) must be served locally without hitting backend.
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.write_all(batch_wire.as_bytes()).await?;
    client.flush().await?;

    let replay_replies = tokio::time::timeout(
        Duration::from_secs(5),
        reader.read_responses(&mut client, &kinds),
    )
    .await
    .map_err(|_| anyhow::anyhow!("timed out reading replayed mixed d=32 batch"))??;

    for (k, (actual, want)) in replay_replies.iter().zip(expected.iter()).enumerate() {
        assert_eq!(actual, want, "replayed mixed batch response {k} mismatch");
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        32 + 27,
        "missing articles from first mixed d=32 batch must be cached as 430"
    );

    handle.abort();
    Ok(())
}

#[tokio::test]
async fn per_command_client_disconnect_during_packed_write_retires_backend_without_error_metrics()
-> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let backend_port = listener.local_addr()?.port();
    let backend_received = Arc::new(tokio::sync::Notify::new());
    let backend_send_now = Arc::new(tokio::sync::Notify::new());
    let received_notify = Arc::clone(&backend_received);
    let send_notify = Arc::clone(&backend_send_now);

    let first_article_conn = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let first_conn_flag = Arc::clone(&first_article_conn);

    let handle = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let first_conn_flag = Arc::clone(&first_conn_flag);
            let received_notify = Arc::clone(&received_notify);
            let send_notify = Arc::clone(&send_notify);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                if w.write_all(b"200 DisconnectBackend Ready\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let mut reader = BufReader::new(r);
                let mut line = String::new();
                let mut article_count = 0usize;
                let mut is_first_session = None;
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let trimmed = line.trim();
                    if trimmed.eq_ignore_ascii_case("QUIT") {
                        let _ = w.write_all(b"205 Goodbye\r\n").await;
                        break;
                    }
                    if trimmed.eq_ignore_ascii_case("MODE READER") {
                        let _ = w.write_all(b"200 Posting allowed\r\n").await;
                        continue;
                    }
                    if trimmed.eq_ignore_ascii_case("DATE") {
                        let _ = w.write_all(b"111 20261202000000\r\n").await;
                        continue;
                    }
                    if let Some(msgid) = trimmed.strip_prefix("ARTICLE ") {
                        let is_first = *is_first_session
                            .get_or_insert_with(|| first_conn_flag.swap(false, Ordering::SeqCst));
                        if is_first {
                            article_count += 1;
                            if article_count == 16 {
                                received_notify.notify_one();
                                send_notify.notified().await;
                                let mut payload = Vec::new();
                                for k in 0..4usize {
                                    payload.extend_from_slice(
                                        synthetic_4k_article_response(
                                            &format!("<dc-{k}@example.com>"),
                                            k,
                                        )
                                        .as_bytes(),
                                    );
                                }
                                // Send packed batch with large body so client close triggers BrokenPipe/ECONNRESET.
                                for _ in 0..16 {
                                    if w.write_all(&payload).await.is_err() {
                                        return;
                                    }
                                    tokio::time::sleep(Duration::from_millis(5)).await;
                                }
                                return;
                            }
                        } else {
                            let resp = synthetic_4k_article_response(msgid, 99);
                            if w.write_all(resp.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    } else {
                        let _ = w.write_all(b"500 Unknown command\r\n").await;
                    }
                }
            });
        }
    });

    let config = Config {
        servers: vec![create_test_server_config_with_max_connections(
            "127.0.0.1",
            backend_port,
            "DisconnectBackend",
            1,
        )],
        cache: None,
        memory: Memory {
            buffer_pool_size: 256 * 1024,
            buffer_pool_count: 8,
            socket_send_buffer_size: 4096,
            ..Default::default()
        },
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, RoutingMode::PerCommand).await?;
    let metrics = proxy.metrics().clone();
    let provider = proxy.connection_providers()[0].clone();
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    // Drain readiness probe before starting test client.
    let mut probe = connect_and_read_greeting(proxy_port).await?;
    drop(probe.write_all(b"QUIT\r\n").await);
    drop(probe);

    // Wait for pool slot to be available after probe.
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Wait: first_conn above tracks backend accepts; prewarmed pool connects on startup or first demand.
    // Connect client 1, send 32 ARTICLE commands, wait until backend has 16, then drop client 1.
    let socket1 = TcpSocket::new_v4()?;
    socket1.set_recv_buffer_size(4096)?;
    let mut client1 = socket1
        .connect(format!("127.0.0.1:{proxy_port}").parse()?)
        .await?;
    let mut reader1 = TestResponseReader::new();
    let greeting = reader1
        .read_response(&mut client1, RequestKind::Date)
        .await?;
    assert!(StatusCode::parse(greeting.as_bytes()).is_some_and(|s| s.is_greeting()));

    let mut batch_wire = String::new();
    for k in 0..32usize {
        batch_wire.push_str(&format!("ARTICLE <dc-{k}@example.com>\r\n"));
    }
    client1.write_all(batch_wire.as_bytes()).await?;
    client1.flush().await?;

    tokio::time::timeout(Duration::from_secs(2), backend_received.notified())
        .await
        .map_err(|_| anyhow::anyhow!("backend did not receive first 16 commands"))?;
    drop(client1);
    tokio::time::sleep(Duration::from_millis(20)).await;
    backend_send_now.notify_one();

    // A healthy follow-up client must succeed without cooldown or backend error metrics.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let mut client2 = connect_and_read_greeting(proxy_port).await?;
    let mut reader2 = TestResponseReader::new();
    let reply = tokio::time::timeout(
        Duration::from_secs(2),
        send_command_with_reader(
            &mut client2,
            &mut reader2,
            "ARTICLE <healthy@example.com>",
            RequestKind::Article,
        ),
    )
    .await
    .map_err(|_| anyhow::anyhow!("follow-up client stalled after client disconnect"))??;
    assert_response_status(&reply, 220, "follow-up ARTICLE");
    assert_eq!(metrics.snapshot(None).backend_stats[0].errors.get(), 0);
    assert_eq!(provider.status_counts().max_size, 1);

    handle.abort();
    Ok(())
}
