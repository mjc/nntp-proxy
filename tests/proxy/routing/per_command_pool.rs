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

    let config = Config {
        servers: vec![create_test_server_config_with_max_connections(
            "127.0.0.1",
            backend_port,
            "CacheBodyBackend",
            1,
        )],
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
