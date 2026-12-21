//! End-to-end integration tests for Linux splice multiline passthrough.

use anyhow::Result;
use nntp_proxy::config::{Cache, Config};
use nntp_proxy::protocol::{RequestKind, StatusCode};
use nntp_proxy::session::TestResponseReader;
use nntp_proxy::{NntpProxy, RoutingMode};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use crate::test_helpers::{
    connect_and_read_greeting, create_test_server_config_with_max_connections,
    spawn_test_proxy_on_random_port, wait_for_server,
};

fn build_yenc_article(msg_id: &str, body_bytes: usize, seed: u8) -> Vec<u8> {
    let header = format!(
        "220 0 {msg_id} article follows\r\nSubject: Splice Test {msg_id}\r\nNewsgroups: alt.test\r\n\r\n"
    );
    let yenc_head = format!("=ybegin line=128 size={body_bytes} name=test.bin\r\n");
    let yenc_tail = b"\r\n=yend size=0 crc32=00000000\r\n.\r\n";

    let mut out = Vec::with_capacity(header.len() + yenc_head.len() + body_bytes + yenc_tail.len());
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(yenc_head.as_bytes());

    let line = [b'A'.wrapping_add(seed % 26); 128];
    let mut written = 0usize;
    let mut line_idx = 0usize;
    while written + 132 < body_bytes {
        // Include occasional dot-stuffed lines to exercise framing on binary payloads.
        if line_idx.is_multiple_of(97) {
            out.extend_from_slice(b"..");
            out.extend_from_slice(&line[..126]);
        } else {
            out.extend_from_slice(&line);
        }
        written += 128;
        out.extend_from_slice(b"\r\n");
        written += 2;
        line_idx += 1;
    }
    let rem = body_bytes.saturating_sub(written);
    if rem > 0 {
        out.extend(std::iter::repeat_n(b'B'.wrapping_add(seed % 20), rem));
    }
    out.extend_from_slice(yenc_tail);
    out
}

fn build_small_article(msg_id: &str, body_bytes: usize, fill: u8) -> Vec<u8> {
    let mut out = format!("220 0 {msg_id}\r\nSubject: Small\r\n\r\n").into_bytes();
    out.extend(std::iter::repeat_n(fill, body_bytes));
    out.extend_from_slice(b"\r\n.\r\n");
    out
}

fn parse_status_from_response(raw: &str) -> StatusCode {
    StatusCode::parse(raw.as_bytes()).expect("response must start with valid status code")
}

struct MockSpliceBackend {
    port: u16,
    accepts: Arc<AtomicUsize>,
    huge_second_chunk_gate: tokio::sync::watch::Sender<bool>,
    _handle: tokio::task::JoinHandle<()>,
}

async fn spawn_splice_backend() -> Result<MockSpliceBackend> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_clone = Arc::clone(&accepts);
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);

    let handle = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepts_clone.fetch_add(1, Ordering::SeqCst);
            let mut conn_gate_rx = gate_rx.clone();
            tokio::spawn(async move {
                if stream.write_all(b"200 MockSplice Ready\r\n").await.is_err() {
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
                        if writer.write_all(b"111 20260520000000\r\n").await.is_err() {
                            break;
                        }
                    } else if upper == "QUIT" {
                        let _ = writer.write_all(b"205 Goodbye\r\n").await;
                        break;
                    } else if let Some(msg_id) = trimmed.split_whitespace().nth(1) {
                        if msg_id.contains("huge") {
                            let full = build_yenc_article(msg_id, 2 * 1024 * 1024, 9);
                            let split = (768 * 1024).min(full.len());
                            if writer.write_all(&full[..split]).await.is_err() {
                                break;
                            }
                            let _ = writer.flush().await;
                            let _ = conn_gate_rx.wait_for(|&go| go).await;
                            if writer.write_all(&full[split..]).await.is_err() {
                                break;
                            }
                        } else {
                            let response = if msg_id.contains("missing") {
                                b"430 No such article\r\n".to_vec()
                            } else if msg_id.contains("1m") {
                                let idx = msg_id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
                                build_yenc_article(msg_id, 1024 * 1024, idx)
                            } else if msg_id.contains("4k") {
                                let idx = msg_id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
                                build_small_article(msg_id, 4096, b'a'.wrapping_add(idx % 20))
                            } else {
                                let idx = msg_id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
                                build_yenc_article(msg_id, 768 * 1024, idx)
                            };
                            if writer.write_all(&response).await.is_err() {
                                break;
                            }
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
    crate::test_helpers::read_line_from_stream(&mut readiness, "mock splice backend readiness")
        .await?;
    drop(readiness);

    Ok(MockSpliceBackend {
        port,
        accepts,
        huge_second_chunk_gate: gate_tx,
        _handle: handle,
    })
}

async fn spawn_splice_proxy(
    backend_port: u16,
    max_connections: usize,
    mode: RoutingMode,
) -> Result<u16> {
    let config = Config {
        servers: vec![create_test_server_config_with_max_connections(
            "127.0.0.1",
            backend_port,
            "MockSpliceBackend",
            max_connections,
        )],
        cache: Some(Cache {
            adaptive_precheck: false,
            ..Default::default()
        }),
        ..Default::default()
    };
    let proxy = NntpProxy::new(config, mode).await?;
    spawn_test_proxy_on_random_port(proxy, true).await
}

async fn assert_768k_and_1m_yenc_d1_and_d32(proxy_port: u16) -> Result<()> {
    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();

    // Warmup 768 KiB triggers SpliceLargeBodies, followed by d=1 768 KiB & 1 MiB.
    for msg_id in ["<w768k@test>", "<d1-768k@test>", "<d1-1m@test>"] {
        let cmd = format!("ARTICLE {msg_id}\r\n");
        client.write_all(cmd.as_bytes()).await?;
        let resp = reader
            .read_response(&mut client, RequestKind::Article)
            .await?;
        assert_eq!(parse_status_from_response(&resp), StatusCode::new(220));

        let expected = if msg_id.contains("1m") {
            let idx = msg_id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
            build_yenc_article(msg_id, 1024 * 1024, idx)
        } else {
            let idx = msg_id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
            build_yenc_article(msg_id, 768 * 1024, idx)
        };
        assert_eq!(
            resp.as_bytes(),
            expected.as_slice(),
            "mismatch for {msg_id}"
        );
    }

    // d=32 pipelined batch mixing 768 KiB and 1 MiB responses so 1 MiB splices pack boundaries.
    let mut batch_cmds = String::new();
    let mut expected_list = Vec::with_capacity(32);
    let mut kinds = Vec::with_capacity(32);
    for i in 0..32usize {
        let msg_id = if i % 3 == 0 {
            format!("<pipe-{i}-1m@test>")
        } else {
            format!("<pipe-{i}-768k@test>")
        };
        batch_cmds.push_str(&format!("ARTICLE {msg_id}\r\n"));
        let idx = msg_id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
        let size = if i % 3 == 0 { 1024 * 1024 } else { 768 * 1024 };
        expected_list.push(build_yenc_article(&msg_id, size, idx));
        kinds.push(RequestKind::Article);
    }

    client.write_all(batch_cmds.as_bytes()).await?;
    let responses = reader.read_responses(&mut client, &kinds).await?;
    assert_eq!(responses.len(), 32);
    for (i, (resp, expected)) in responses.iter().zip(expected_list.iter()).enumerate() {
        assert_eq!(parse_status_from_response(resp), StatusCode::new(220));
        assert_eq!(
            resp.as_bytes(),
            expected.as_slice(),
            "d=32 pipelined mismatch at index {i}"
        );
    }

    client.write_all(b"QUIT\r\n").await?;
    let quit = reader.read_response(&mut client, RequestKind::Quit).await?;
    assert_eq!(parse_status_from_response(&quit), StatusCode::new(205));
    Ok(())
}

#[tokio::test]
async fn splice_e2e_768k_and_1m_yenc_d1_and_d32_pipelined() -> Result<()> {
    let backend = spawn_splice_backend().await?;
    let proxy_port = spawn_splice_proxy(backend.port, 4, RoutingMode::PerCommand).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    assert_768k_and_1m_yenc_d1_and_d32(proxy_port).await
}

#[tokio::test]
async fn splice_e2e_stateful_768k_and_1m_yenc_d1_and_d32_pipelined() -> Result<()> {
    let backend = spawn_splice_backend().await?;
    let proxy_port = spawn_splice_proxy(backend.port, 4, RoutingMode::Stateful).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    assert_768k_and_1m_yenc_d1_and_d32(proxy_port).await
}

#[tokio::test]
async fn splice_e2e_d32_mid_window_430_and_recovery() -> Result<()> {
    let backend = spawn_splice_backend().await?;
    let proxy_port = spawn_splice_proxy(backend.port, 2, RoutingMode::PerCommand).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();

    // Activate SpliceLargeBodies first.
    client.write_all(b"ARTICLE <warmup@test>\r\n").await?;
    let warmup = reader
        .read_response(&mut client, RequestKind::Article)
        .await?;
    assert_eq!(parse_status_from_response(&warmup), StatusCode::new(220));

    // Send a pipelined batch with 220 -> 430 -> 220 -> 430 -> 220.
    let ids = [
        "<ok-a@test>",
        "<missing-1@test>",
        "<ok-b@test>",
        "<missing-2@test>",
        "<ok-c-1m@test>",
    ];
    let mut pipeline = String::new();
    for id in ids {
        pipeline.push_str(&format!("ARTICLE {id}\r\n"));
    }
    client.write_all(pipeline.as_bytes()).await?;
    let kinds = [RequestKind::Article; 5];
    let responses = reader.read_responses(&mut client, &kinds).await?;

    for (idx, (id, resp)) in ids.iter().zip(responses.iter()).enumerate() {
        let status = parse_status_from_response(resp);
        if id.contains("missing") {
            assert_eq!(status, StatusCode::new(430), "slot {idx} should be 430");
        } else {
            assert_eq!(status, StatusCode::new(220), "slot {idx} should be 220");
            let seed = id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
            let size = if id.contains("1m") {
                1024 * 1024
            } else {
                768 * 1024
            };
            let expected = build_yenc_article(id, size, seed);
            assert_eq!(
                resp.as_bytes(),
                expected.as_slice(),
                "slot {idx} body mismatch"
            );
        }
    }

    // Follow-up request on the same session still succeeds cleanly.
    client.write_all(b"ARTICLE <after-430@test>\r\n").await?;
    let after = reader
        .read_response(&mut client, RequestKind::Article)
        .await?;
    assert_eq!(parse_status_from_response(&after), StatusCode::new(220));
    let seed = b"<after-430@test>"
        .iter()
        .copied()
        .fold(0u8, |acc, b| acc.wrapping_add(b));
    assert_eq!(
        after.as_bytes(),
        build_yenc_article("<after-430@test>", 768 * 1024, seed).as_slice()
    );

    Ok(())
}

#[tokio::test]
async fn splice_e2e_small_4k_hysteresis_and_disconnect_retires_backend() -> Result<()> {
    let backend = spawn_splice_backend().await?;
    // Single-slot backend guarantees any leaked/dirty connection breaks the next client.
    let proxy_port = spawn_splice_proxy(backend.port, 1, RoutingMode::PerCommand).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();

    // 1. 4 KiB stays Buffered, 768 KiB switches to SpliceLargeBodies, 4 KiB switches back to Buffered,
    //    and 768 KiB activates splice again.
    for msg_id in [
        "<first-4k@test>",
        "<grow-768k@test>",
        "<drop-4k@test>",
        "<again-4k@test>",
        "<regrow-768k@test>",
    ] {
        client
            .write_all(format!("ARTICLE {msg_id}\r\n").as_bytes())
            .await?;
        let resp = reader
            .read_response(&mut client, RequestKind::Article)
            .await?;
        assert_eq!(parse_status_from_response(&resp), StatusCode::new(220));
        let idx = msg_id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
        let expected = if msg_id.contains("4k") {
            build_small_article(msg_id, 4096, b'a'.wrapping_add(idx % 20))
        } else {
            build_yenc_article(msg_id, 768 * 1024, idx)
        };
        assert_eq!(
            resp.as_bytes(),
            expected.as_slice(),
            "mismatch for {msg_id}"
        );
    }

    // Close the first client so the single-slot backend stays on the direct splice path.
    drop(client);
    tokio::time::sleep(Duration::from_millis(10)).await;

    // 2. Client disconnects mid-splice on a 2 MiB article (slow/aborted read).
    let mut abort_client = connect_and_read_greeting(proxy_port).await?;
    let mut abort_reader = TestResponseReader::new();
    abort_client
        .write_all(b"ARTICLE <warmup-abort@test>\r\n")
        .await?;
    let warmup = abort_reader
        .read_response(&mut abort_client, RequestKind::Article)
        .await?;
    assert_eq!(parse_status_from_response(&warmup), StatusCode::new(220));

    let accepts_before_abort = backend.accepts.load(Ordering::SeqCst);
    abort_client
        .write_all(b"ARTICLE <huge-abort@test>\r\n")
        .await?;
    let mut partial = [0u8; 64];
    abort_client.read_exact(&mut partial).await?;
    drop(abort_client);

    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = backend.huge_second_chunk_gate.send(true);
    tokio::time::sleep(Duration::from_millis(25)).await;

    // 3. A new client using the single-slot backend must receive a clean connection and exact response.
    let mut healthy_client = connect_and_read_greeting(proxy_port).await?;
    let mut healthy_reader = TestResponseReader::new();
    healthy_client
        .write_all(b"ARTICLE <healthy-after-abort@test>\r\n")
        .await?;
    let healthy = healthy_reader
        .read_response(&mut healthy_client, RequestKind::Article)
        .await?;
    assert_eq!(parse_status_from_response(&healthy), StatusCode::new(220));
    let idx = b"<healthy-after-abort@test>"
        .iter()
        .copied()
        .fold(0u8, |acc, b| acc.wrapping_add(b));
    assert_eq!(
        healthy.as_bytes(),
        build_yenc_article("<healthy-after-abort@test>", 768 * 1024, idx).as_slice()
    );
    assert!(
        backend.accepts.load(Ordering::SeqCst) > accepts_before_abort,
        "aborted splice must retire the backend connection and open a fresh one"
    );

    Ok(())
}

#[tokio::test]
async fn splice_e2e_stateful_interleaved_local_authinfo_and_quit() -> Result<()> {
    let backend = spawn_splice_backend().await?;
    let proxy_port = spawn_splice_proxy(backend.port, 2, RoutingMode::Stateful).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();

    // Activate SpliceLargeBodies in stateful mode first.
    client
        .write_all(b"ARTICLE <stateful-warmup@test>\r\n")
        .await?;
    let warmup = reader
        .read_response(&mut client, RequestKind::Article)
        .await?;
    assert_eq!(parse_status_from_response(&warmup), StatusCode::new(220));

    // Pipeline a 768 KiB article with a deferred local AUTHINFO USER (502, auth disabled).
    client
        .write_all(b"ARTICLE <stateful-auth-1@test>\r\nAUTHINFO USER alice\r\n")
        .await?;
    let first_pair = reader
        .read_responses(&mut client, &[RequestKind::Article, RequestKind::AuthInfo])
        .await?;
    assert_eq!(
        parse_status_from_response(&first_pair[0]),
        StatusCode::new(220)
    );
    let seed1 = b"<stateful-auth-1@test>"
        .iter()
        .copied()
        .fold(0u8, |acc, b| acc.wrapping_add(b));
    assert_eq!(
        first_pair[0].as_bytes(),
        build_yenc_article("<stateful-auth-1@test>", 768 * 1024, seed1).as_slice()
    );
    assert_eq!(
        parse_status_from_response(&first_pair[1]),
        StatusCode::new(502)
    );

    // Pipeline 768 KiB article -> deferred 281 -> 1 MiB article -> deferred 205 QUIT.
    client
        .write_all(
            b"ARTICLE <stateful-auth-2@test>\r\nAUTHINFO PASS secret\r\nARTICLE <stateful-quit-1m@test>\r\nQUIT\r\n",
        )
        .await?;
    let mixed = reader
        .read_responses(
            &mut client,
            &[
                RequestKind::Article,
                RequestKind::AuthInfo,
                RequestKind::Article,
                RequestKind::Quit,
            ],
        )
        .await?;
    assert_eq!(parse_status_from_response(&mixed[0]), StatusCode::new(220));
    let seed2 = b"<stateful-auth-2@test>"
        .iter()
        .copied()
        .fold(0u8, |acc, b| acc.wrapping_add(b));
    assert_eq!(
        mixed[0].as_bytes(),
        build_yenc_article("<stateful-auth-2@test>", 768 * 1024, seed2).as_slice()
    );
    assert_eq!(parse_status_from_response(&mixed[1]), StatusCode::new(502));
    assert_eq!(parse_status_from_response(&mixed[2]), StatusCode::new(220));
    let seed3 = b"<stateful-quit-1m@test>"
        .iter()
        .copied()
        .fold(0u8, |acc, b| acc.wrapping_add(b));
    assert_eq!(
        mixed[2].as_bytes(),
        build_yenc_article("<stateful-quit-1m@test>", 1024 * 1024, seed3).as_slice()
    );
    assert_eq!(parse_status_from_response(&mixed[3]), StatusCode::new(205));

    let mut eof = [0u8; 16];
    let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut eof)).await??;
    assert_eq!(
        n, 0,
        "stateful session must close cleanly after deferred 205"
    );
    Ok(())
}

#[tokio::test]
async fn splice_e2e_stateful_4k_hysteresis_and_disconnect_retires_backend() -> Result<()> {
    let backend = spawn_splice_backend().await?;
    let proxy_port = spawn_splice_proxy(backend.port, 1, RoutingMode::Stateful).await?;
    wait_for_server(&format!("127.0.0.1:{proxy_port}"), 20).await?;

    let mut client = connect_and_read_greeting(proxy_port).await?;
    let mut reader = TestResponseReader::new();

    for msg_id in [
        "<st-first-4k@test>",
        "<st-grow-768k@test>",
        "<st-drop-4k@test>",
        "<st-again-4k@test>",
        "<st-regrow-768k@test>",
    ] {
        client
            .write_all(format!("ARTICLE {msg_id}\r\n").as_bytes())
            .await?;
        let resp = reader
            .read_response(&mut client, RequestKind::Article)
            .await?;
        assert_eq!(parse_status_from_response(&resp), StatusCode::new(220));
        let idx = msg_id.bytes().fold(0u8, |acc, b| acc.wrapping_add(b));
        let expected = if msg_id.contains("4k") {
            build_small_article(msg_id, 4096, b'a'.wrapping_add(idx % 20))
        } else {
            build_yenc_article(msg_id, 768 * 1024, idx)
        };
        assert_eq!(
            resp.as_bytes(),
            expected.as_slice(),
            "stateful mismatch for {msg_id}"
        );
    }

    client.write_all(b"QUIT\r\n").await?;
    let quit = reader.read_response(&mut client, RequestKind::Quit).await?;
    assert_eq!(parse_status_from_response(&quit), StatusCode::new(205));
    drop(client);

    // Client disconnects mid-splice on a 2 MiB article in stateful mode.
    let mut abort_client = connect_and_read_greeting(proxy_port).await?;
    let mut abort_reader = TestResponseReader::new();
    abort_client
        .write_all(b"ARTICLE <st-warmup-abort@test>\r\n")
        .await?;
    let warmup = abort_reader
        .read_response(&mut abort_client, RequestKind::Article)
        .await?;
    assert_eq!(parse_status_from_response(&warmup), StatusCode::new(220));

    let accepts_before_abort = backend.accepts.load(Ordering::SeqCst);
    abort_client
        .write_all(b"ARTICLE <st-huge-abort@test>\r\n")
        .await?;
    let mut partial = [0u8; 64];
    abort_client.read_exact(&mut partial).await?;
    drop(abort_client);

    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = backend.huge_second_chunk_gate.send(true);
    tokio::time::sleep(Duration::from_millis(25)).await;

    // A new stateful client on the single-slot backend must receive a clean connection and exact response.
    let mut healthy_client = connect_and_read_greeting(proxy_port).await?;
    let mut healthy_reader = TestResponseReader::new();
    healthy_client
        .write_all(b"ARTICLE <st-healthy-after-abort@test>\r\n")
        .await?;
    let healthy = tokio::time::timeout(
        Duration::from_secs(5),
        healthy_reader.read_response(&mut healthy_client, RequestKind::Article),
    )
    .await??;
    assert_eq!(parse_status_from_response(&healthy), StatusCode::new(220));
    let idx = b"<st-healthy-after-abort@test>"
        .iter()
        .copied()
        .fold(0u8, |acc, b| acc.wrapping_add(b));
    assert_eq!(
        healthy.as_bytes(),
        build_yenc_article("<st-healthy-after-abort@test>", 768 * 1024, idx).as_slice()
    );
    assert!(
        backend.accepts.load(Ordering::SeqCst) > accepts_before_abort,
        "aborted stateful splice must retire the backend connection and open a fresh one"
    );

    Ok(())
}
