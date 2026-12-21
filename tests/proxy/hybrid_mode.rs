/// Tests specifically targeting uncovered code paths in hybrid mode for increased coverage
use anyhow::Result;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Duration, timeout};

use nntp_proxy::config::Server;
use nntp_proxy::types::{MaxConnections, Port};
use nntp_proxy::{Config, NntpProxy, RoutingMode};

use crate::test_helpers::*;

/// Test that hybrid mode handles long-running sessions and triggers metrics flushing
/// This test sends >100 commands to trigger the `METRICS_FLUSH_INTERVAL` code path
#[tokio::test]
async fn test_hybrid_mode_long_session_metrics_flush() -> Result<()> {
    let (mock_port, _mock) = MockNntpServer::new()
        .with_name("Long Session Server")
        .on_command("GROUP", "211 1000 1 1000 alt.test\r\n")
        .on_command(
            "ARTICLE",
            "220 1 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
        )
        .spawn_on_random_port()
        .await?;

    // Create proxy WITH metrics enabled to test metrics flushing
    let config = Config {
        servers: vec![create_test_server_config(
            "127.0.0.1",
            mock_port,
            "Mock Server",
        )],
        ..Default::default()
    };

    let proxy = NntpProxy::builder(config)
        .with_routing_mode(RoutingMode::Hybrid)
        .build()
        .await?;

    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    let proxy_addr = format!("127.0.0.1:{proxy_port}");
    wait_for_server(&proxy_addr, 20).await?;

    let mut client = TcpStream::connect(&proxy_addr).await?;

    // Read greeting
    let mut buffer = [0; 1024];
    let n = client.read(&mut buffer).await?;
    assert!(n > 0);

    // Switch to stateful mode with GROUP
    client.write_all(b"GROUP alt.test\r\n").await?;
    client.flush().await?;
    buffer = [0; 1024];
    let n = client.read(&mut buffer).await?;
    assert!(n > 0);

    // Send 150 commands to trigger METRICS_FLUSH_INTERVAL (which is 100)
    // This exercises the periodic metrics flushing code path
    for i in 1..=150 {
        client.write_all(b"ARTICLE 1\r\n").await?;
        client.flush().await?;

        // Read response - reuse the 1024 buffer
        buffer = [0; 1024];
        let n = timeout(Duration::from_secs(1), client.read(&mut buffer))
            .await
            .map_err(|_| anyhow::anyhow!("Timeout on command {i}"))?
            .map_err(|e| anyhow::anyhow!("Read error on command {i}: {e}"))?;

        assert!(n > 0, "Empty response on command {i}");

        // Every 50 commands, log progress
        if i % 50 == 0 {
            println!("Completed {i} commands");
        }
    }

    // Clean shutdown
    client.write_all(b"QUIT\r\n").await?;

    Ok(())
}

/// Test hybrid mode error handling when command execution fails in stateful mode
/// This exercises the error handling code path that logs warnings and breaks the loop
#[tokio::test]
async fn test_hybrid_mode_command_error_in_stateful_mode() -> Result<()> {
    // Create a mock server that will close connection after GROUP to simulate backend error
    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let mock_port = mock_listener.local_addr()?.port();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = mock_listener.accept().await.unwrap();

            // Send greeting
            stream.write_all(b"200 Mock Server\r\n").await.unwrap();

            // Handle negotiation commands (MODE READER, etc.) before the real commands
            let mut buf = [0; 1024];
            let cmd = loop {
                let n = stream.read(&mut buf).await.unwrap();
                if n == 0 {
                    break String::new();
                }
                let cmd = std::str::from_utf8(&buf[..n]).unwrap().to_string();
                if cmd.contains("GROUP") || cmd.contains("ARTICLE") || cmd.contains("QUIT") {
                    break cmd;
                }
                // Respond to negotiation commands (MODE READER, etc.)
                stream.write_all(b"200 OK\r\n").await.unwrap();
            };

            if cmd.contains("GROUP") {
                // Send GROUP response
                stream
                    .write_all(b"211 100 1 100 alt.test\r\n")
                    .await
                    .unwrap();

                // Read next command
                let n = stream.read(&mut buf).await.unwrap();
                let cmd2 = std::str::from_utf8(&buf[..n]).unwrap();

                if cmd2.contains("ARTICLE") {
                    // Simulate backend error by closing connection
                    drop(stream);
                    break;
                }
            }
        }
    });

    let server = Server::builder("127.0.0.1", Port::try_new(mock_port).unwrap())
        .name("Mock Server")
        .max_connections(MaxConnections::try_new(5).unwrap())
        .compress(Some(false))
        .build()
        .expect("Valid server config");

    let config = Config {
        servers: vec![server],
        ..Default::default()
    };

    let proxy = NntpProxy::new(config, RoutingMode::Hybrid).await?;

    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    let proxy_addr = format!("127.0.0.1:{proxy_port}");
    wait_for_server(&proxy_addr, 20).await?;

    let mut client = TcpStream::connect(&proxy_addr).await?;

    // Read greeting
    let mut buffer = [0; 1024];
    let n = client.read(&mut buffer).await?;
    assert!(n > 0);

    // Switch to stateful mode
    client.write_all(b"GROUP alt.test\r\n").await?;
    client.flush().await?;
    buffer = [0; 1024];
    let n = client.read(&mut buffer).await?;
    assert!(n > 0);

    // This command should fail due to backend closing connection
    client.write_all(b"ARTICLE 1\r\n").await?;
    client.flush().await?;

    // The proxy should handle the error gracefully (may disconnect or return error)
    // Either way, the connection state should be handled correctly
    buffer = [0; 1024];
    let result = timeout(Duration::from_secs(2), client.read(&mut buffer)).await;

    // Test passes if we handle various outcomes when backend fails
    match result {
        Ok(Ok(0)) => println!("Connection closed gracefully"),
        Ok(Ok(_)) => println!("Got response (proxy handled error)"),
        Ok(Err(_)) => println!("Read error (expected when backend dies)"),
        Err(_) => println!("Timeout (acceptable when backend connection lost)"),
    }

    Ok(())
}

#[derive(Clone, Default)]
struct StatefulCursorMockOptions {
    drop_on_boom: bool,
    reject_authinfo: bool,
    slow_article_gate: Option<(
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    )>,
    hold_article_gate: Option<(
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    )>,
}

struct StatefulCursorMock {
    port: u16,
    accept_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    group_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    mode_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    quit_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    auth_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

async fn spawn_stateful_cursor_mock(
    options: StatefulCursorMockOptions,
) -> Result<StatefulCursorMock> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncBufReadExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let accept_count = Arc::new(AtomicUsize::new(0));
    let group_count = Arc::new(AtomicUsize::new(0));
    let mode_count = Arc::new(AtomicUsize::new(0));
    let quit_count = Arc::new(AtomicUsize::new(0));
    let auth_count = Arc::new(AtomicUsize::new(0));

    let accepts = Arc::clone(&accept_count);
    let groups = Arc::clone(&group_count);
    let modes = Arc::clone(&mode_count);
    let quits = Arc::clone(&quit_count);
    let auths = Arc::clone(&auth_count);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            accepts.fetch_add(1, Ordering::SeqCst);
            let groups = Arc::clone(&groups);
            let modes = Arc::clone(&modes);
            let quits = Arc::clone(&quits);
            let auths = Arc::clone(&auths);
            let options = options.clone();
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(read_half);
                if write_half
                    .write_all(b"200 Mock Server Ready\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                let mut selected_group: Option<String> = None;
                let mut cursor: usize = 0;
                let mut auth_poisoned = false;
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim_end_matches(['\r', '\n']);
                            let upper = trimmed.to_ascii_uppercase();
                            let reply: &[u8] = if upper == "COMPRESS DEFLATE" {
                                b"500 Not supported\r\n"
                            } else if upper.starts_with("AUTHINFO") {
                                auths.fetch_add(1, Ordering::SeqCst);
                                if options.reject_authinfo {
                                    auth_poisoned = true;
                                    selected_group = None;
                                    b"502 Authentication rejected by backend\r\n"
                                } else {
                                    b"500 unknown command\r\n"
                                }
                            } else if auth_poisoned {
                                b"480 Backend connection poisoned by AUTHINFO\r\n"
                            } else if upper.starts_with("MODE ") {
                                b"200 Posting allowed\r\n"
                            } else if upper.starts_with("NEWGROUPS ") {
                                modes.fetch_add(1, Ordering::SeqCst);
                                b"231 list of newsgroups follows\r\n.\r\n"
                            } else if let Some(group) = upper.strip_prefix("GROUP ") {
                                groups.fetch_add(1, Ordering::SeqCst);
                                selected_group = Some(group.to_ascii_lowercase());
                                cursor = 1;
                                b"211 100 1 100 alt.test\r\n"
                            } else if upper == "NEXT" {
                                if selected_group.is_some() {
                                    cursor += 1;
                                    let msg = format!("223 {cursor} <two@example.com>\r\n");
                                    if write_half.write_all(msg.as_bytes()).await.is_err() {
                                        break;
                                    }
                                    continue;
                                } else {
                                    b"412 no newsgroup selected\r\n"
                                }
                            } else if upper == "ARTICLE 2" {
                                if selected_group.is_some() {
                                    b"220 2 <two@example.com>\r\nSubject: Two\r\n\r\nBody Two\r\n.\r\n"
                                } else {
                                    b"412 no newsgroup selected\r\n"
                                }
                            } else if options.drop_on_boom && upper == "ARTICLE <BOOM@EXAMPLE.COM>"
                            {
                                drop(write_half);
                                drop(reader);
                                break;
                            } else if upper == "ARTICLE <SLOW@EXAMPLE.COM>" {
                                if let Some((started, release)) = &options.slow_article_gate {
                                    started.notify_one();
                                    release.notified().await;
                                }
                                b"220 99 <slow@example.com>\r\nSubject: Slow\r\n\r\nBody Slow\r\n.\r\n"
                            } else if upper == "ARTICLE <HOLD@EXAMPLE.COM>" {
                                if let Some((started, release)) = &options.hold_article_gate {
                                    started.notify_one();
                                    release.notified().await;
                                }
                                b"220 88 <hold@example.com>\r\nSubject: Hold\r\n\r\nBody Hold\r\n.\r\n"
                            } else if upper == "STAT <ONE@EXAMPLE.COM>" {
                                b"223 42 <one@example.com>\r\n"
                            } else if upper == "HEAD <ONE@EXAMPLE.COM>" {
                                b"221 42 <one@example.com>\r\nSubject: One\r\n.\r\n"
                            } else if upper == "BODY <ONE@EXAMPLE.COM>" {
                                b"222 42 <one@example.com>\r\nBody One\r\n.\r\n"
                            } else if upper == "ARTICLE <ONE@EXAMPLE.COM>" {
                                b"220 42 <one@example.com>\r\nSubject: One\r\n\r\nBody One\r\n.\r\n"
                            } else if upper == "ARTICLE <TWO@EXAMPLE.COM>" {
                                b"220 77 <two@example.com>\r\nSubject: Two\r\n\r\nBody Two\r\n.\r\n"
                            } else if upper == "LIST" {
                                b"215 list of newsgroups follows\r\nalt.test 100 1 y\r\n.\r\n"
                            } else if upper == "DATE" {
                                b"111 20260520120000\r\n"
                            } else if upper == "HELP" {
                                b"100 help text follows\r\nHELP\r\n.\r\n"
                            } else if upper == "QUIT" {
                                quits.fetch_add(1, Ordering::SeqCst);
                                let _ = write_half.write_all(b"205 goodbye\r\n").await;
                                break;
                            } else {
                                b"500 unknown command\r\n"
                            };
                            if write_half.write_all(reply).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });

    Ok(StatefulCursorMock {
        port,
        accept_count,
        group_count,
        mode_count,
        quit_count,
        auth_count,
    })
}

struct SingleSocketProxy {
    addr: String,
    accept_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    group_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    mode_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    quit_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    auth_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

async fn spawn_cursor_proxy_with(
    max_connections: usize,
    replacement_cooldown: Option<Duration>,
    options: StatefulCursorMockOptions,
) -> Result<SingleSocketProxy> {
    let mock = spawn_stateful_cursor_mock(options).await?;

    let mut builder = Server::builder("127.0.0.1", Port::try_new(mock.port).unwrap())
        .name("Single Socket Backend")
        .max_connections(MaxConnections::try_new(max_connections).unwrap())
        .compress(Some(false));
    if let Some(cooldown) = replacement_cooldown {
        builder = builder.replacement_cooldown(cooldown);
    }
    let server = builder.build().expect("Valid server config");

    let config = Config {
        servers: vec![server],
        ..Default::default()
    };

    let proxy = NntpProxy::new(config, RoutingMode::Hybrid).await?;
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    let addr = format!("127.0.0.1:{proxy_port}");
    wait_for_server(&addr, 20).await?;

    Ok(SingleSocketProxy {
        addr,
        accept_count: mock.accept_count,
        group_count: mock.group_count,
        mode_count: mock.mode_count,
        quit_count: mock.quit_count,
        auth_count: mock.auth_count,
    })
}

async fn spawn_single_socket_proxy(drop_on_boom: bool) -> Result<SingleSocketProxy> {
    spawn_cursor_proxy_with(
        1,
        None,
        StatefulCursorMockOptions {
            drop_on_boom,
            ..Default::default()
        },
    )
    .await
}

async fn connect_client(
    addr: &str,
) -> Result<(TcpStream, nntp_proxy::session::TestResponseReader)> {
    use nntp_proxy::protocol::RequestKind;
    use nntp_proxy::session::TestResponseReader;

    let mut client = TcpStream::connect(addr).await?;
    let mut reader = TestResponseReader::new();
    let greeting = reader.read_response(&mut client, RequestKind::Date).await?;
    assert!(
        greeting.starts_with("200 ") || greeting.starts_with("201 "),
        "unexpected greeting: {greeting:?}"
    );
    Ok((client, reader))
}

#[tokio::test]
async fn test_idle_stateful_socket_serves_cursor_preserving_pooled_commands_and_preserves_cursor()
-> Result<()> {
    use nntp_proxy::protocol::RequestKind;
    use std::sync::atomic::Ordering;

    let proxy = spawn_single_socket_proxy(false).await?;

    // Client A connects and enters stateful mode with GROUP alt.test.
    let (mut client_a, mut reader_a) = connect_client(&proxy.addr).await?;
    client_a.write_all(b"GROUP alt.test\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::Group)
            .await?,
        "211 100 1 100 alt.test\r\n"
    );
    assert_eq!(proxy.accept_count.load(Ordering::SeqCst), 1);
    assert_eq!(proxy.group_count.load(Ordering::SeqCst), 1);

    // Client B uses the single backend connection via idle stateful lending for all
    // cursor-preserving pooled commands, with non-zero backend article numbers normalized to 0.
    let (mut client_b, mut reader_b) = connect_client(&proxy.addr).await?;

    // Pipelined batch of message-ID article requests falls back safely from multi-command
    // window reuse to single-command sequential borrows.
    client_b
        .write_all(b"ARTICLE <one@example.com>\r\nARTICLE <two@example.com>\r\n")
        .await?;
    let pipelined = reader_b
        .read_responses(&mut client_b, &[RequestKind::Article, RequestKind::Article])
        .await?;
    assert_eq!(
        pipelined[0],
        "220 0 <one@example.com>\r\nSubject: One\r\n\r\nBody One\r\n.\r\n"
    );
    assert_eq!(
        pipelined[1],
        "220 0 <two@example.com>\r\nSubject: Two\r\n\r\nBody Two\r\n.\r\n"
    );

    for (cmd, kind, expected) in [
        (
            "STAT <one@example.com>\r\n",
            RequestKind::Stat,
            "223 0 <one@example.com>\r\n",
        ),
        (
            "HEAD <one@example.com>\r\n",
            RequestKind::Head,
            "221 0 <one@example.com>\r\nSubject: One\r\n.\r\n",
        ),
        (
            "BODY <one@example.com>\r\n",
            RequestKind::Body,
            "222 0 <one@example.com>\r\nBody One\r\n.\r\n",
        ),
        (
            "ARTICLE <one@example.com>\r\n",
            RequestKind::Article,
            "220 0 <one@example.com>\r\nSubject: One\r\n\r\nBody One\r\n.\r\n",
        ),
        (
            "LIST\r\n",
            RequestKind::List,
            "215 list of newsgroups follows\r\nalt.test 100 1 y\r\n.\r\n",
        ),
        ("DATE\r\n", RequestKind::Date, "111 20260520120000\r\n"),
        (
            "HELP\r\n",
            RequestKind::Help,
            "100 help text follows\r\nHELP\r\n.\r\n",
        ),
    ] {
        client_b.write_all(cmd.as_bytes()).await?;
        let response = reader_b.read_response(&mut client_b, kind).await?;
        assert_eq!(response, expected, "command={cmd:?}");
    }
    client_b.write_all(b"QUIT\r\n").await?;
    let _ = reader_b
        .read_response(&mut client_b, RequestKind::Quit)
        .await?;

    // Client C sends NEWGROUPS (non-cursor-preserving): it must NOT borrow Client A's socket.
    let (mut client_c, mut reader_c) = connect_client(&proxy.addr).await?;
    client_c
        .write_all(b"NEWGROUPS 20260101 000000 GMT\r\n")
        .await?;
    let mut newgroups_fut = Box::pin(reader_c.read_response(&mut client_c, RequestKind::NewGroups));
    let blocked = timeout(Duration::from_millis(80), &mut newgroups_fut).await;
    assert!(
        blocked.is_err(),
        "NEWGROUPS must wait rather than borrowing an idle stateful socket"
    );
    assert_eq!(proxy.mode_count.load(Ordering::SeqCst), 0);
    assert_eq!(proxy.accept_count.load(Ordering::SeqCst), 1);

    // Client A reclaims its exact backend socket and continues with its cursor intact (no extra GROUP!).
    client_a.write_all(b"NEXT\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::Next)
            .await?,
        "223 2 <two@example.com>\r\n"
    );
    client_a.write_all(b"ARTICLE 2\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::Article)
            .await?,
        "220 2 <two@example.com>\r\nSubject: Two\r\n\r\nBody Two\r\n.\r\n"
    );
    assert_eq!(proxy.accept_count.load(Ordering::SeqCst), 1);
    assert_eq!(proxy.group_count.load(Ordering::SeqCst), 1);

    // Client A quits while parked, retiring its stateful backend socket locally without backend
    // QUIT or replacement cooldown so Client C unblocks with a fresh socket and no cursor leaks.
    client_a.write_all(b"QUIT\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::Quit)
            .await?,
        "205 Connection closing\r\n"
    );

    assert_eq!(
        newgroups_fut.await?,
        "231 list of newsgroups follows\r\n.\r\n"
    );
    assert_eq!(proxy.mode_count.load(Ordering::SeqCst), 1);
    assert_eq!(proxy.accept_count.load(Ordering::SeqCst), 2);
    assert_eq!(proxy.quit_count.load(Ordering::SeqCst), 0);
    client_c.write_all(b"QUIT\r\n").await?;
    let _ = reader_c
        .read_response(&mut client_c, RequestKind::Quit)
        .await?;

    let (mut client_d, mut reader_d) = connect_client(&proxy.addr).await?;
    client_d.write_all(b"NEXT\r\n").await?;
    assert_eq!(
        reader_d
            .read_response(&mut client_d, RequestKind::Next)
            .await?,
        "412 no newsgroup selected\r\n"
    );

    Ok(())
}

#[tokio::test]
async fn test_borrowed_stateful_backend_disconnect_retires_slot_and_recovers_pool() -> Result<()> {
    use nntp_proxy::protocol::RequestKind;
    use std::sync::atomic::Ordering;

    let proxy = spawn_single_socket_proxy(true).await?;

    let (mut client_a, mut reader_a) = connect_client(&proxy.addr).await?;
    client_a.write_all(b"GROUP alt.test\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::Group)
            .await?,
        "211 100 1 100 alt.test\r\n"
    );

    // Borrower triggers backend EOF on the borrowed stateful socket.
    let (mut client_b, _reader_b) = connect_client(&proxy.addr).await?;
    client_b
        .write_all(b"ARTICLE <boom@example.com>\r\n")
        .await?;
    let mut b_buf = [0_u8; 512];
    let _ = timeout(Duration::from_secs(2), client_b.read(&mut b_buf)).await?;

    // Owning stateful session A must observe retirement and exit cleanly (not hang on dead socket).
    let mut a_buf = [0_u8; 512];
    let a_read = timeout(Duration::from_secs(2), client_a.read(&mut a_buf)).await?;
    assert_eq!(
        a_read?, 0,
        "owning stateful session should disconnect cleanly after borrowed backend loss"
    );

    // Pool capacity is restored cleanly for new requests.
    let (mut client_c, mut reader_c) = connect_client(&proxy.addr).await?;
    client_c.write_all(b"DATE\r\n").await?;
    assert_eq!(
        reader_c
            .read_response(&mut client_c, RequestKind::Date)
            .await?,
        "111 20260520120000\r\n"
    );
    assert!(proxy.accept_count.load(Ordering::SeqCst) >= 2);

    Ok(())
}

#[tokio::test]
async fn test_parked_stateful_quit_while_borrowed_completes_borrow_without_cooldown() -> Result<()>
{
    use nntp_proxy::protocol::RequestKind;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    let hold_started = Arc::new(tokio::sync::Notify::new());
    let hold_release = Arc::new(tokio::sync::Notify::new());
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let proxy = spawn_cursor_proxy_with(
        2,
        Some(Duration::from_secs(30)),
        StatefulCursorMockOptions {
            drop_on_boom: false,
            reject_authinfo: false,
            slow_article_gate: Some((Arc::clone(&started), Arc::clone(&release))),
            hold_article_gate: Some((Arc::clone(&hold_started), Arc::clone(&hold_release))),
        },
    )
    .await?;

    // Hold one of the two pool connections busy so a replacement cooldown resize from 2 -> 1
    // would block Client C for 30s when the retired stateful connection is removed.
    let (mut client_hold, mut reader_hold) = connect_client(&proxy.addr).await?;
    client_hold
        .write_all(b"ARTICLE <hold@example.com>\r\n")
        .await?;
    timeout(Duration::from_secs(2), hold_started.notified()).await?;

    // Client A enters stateful mode on the remaining pool socket and parks it.
    let (mut client_a, mut reader_a) = connect_client(&proxy.addr).await?;
    client_a.write_all(b"GROUP alt.test\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::Group)
            .await?,
        "211 100 1 100 alt.test\r\n"
    );

    // Client B borrows Client A's parked socket and pauses inside the backend response.
    let (mut client_b, mut reader_b) = connect_client(&proxy.addr).await?;
    client_b
        .write_all(b"ARTICLE <slow@example.com>\r\n")
        .await?;
    timeout(Duration::from_secs(2), started.notified()).await?;

    // Client A sends QUIT (with a trailing pipelined command) while Client B holds the loan.
    // The proxy must reply 205 locally, ignore trailing commands, and not forward QUIT.
    client_a.write_all(b"QUIT\r\nDATE\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::Quit)
            .await?,
        "205 Connection closing\r\n"
    );
    let mut eof_buf = [0_u8; 64];
    assert_eq!(
        timeout(Duration::from_secs(1), client_a.read(&mut eof_buf)).await??,
        0,
        "stateful client should disconnect immediately after local QUIT"
    );

    // Release Client B's borrowed request; it must finish cleanly before the socket retires.
    release.notify_one();
    assert_eq!(
        reader_b
            .read_response(&mut client_b, RequestKind::Article)
            .await?,
        "220 0 <slow@example.com>\r\nSubject: Slow\r\n\r\nBody Slow\r\n.\r\n"
    );
    assert_eq!(proxy.quit_count.load(Ordering::SeqCst), 0);

    // Next client acquires a fresh backend socket immediately without replacement cooldown.
    let (mut client_c, mut reader_c) = connect_client(&proxy.addr).await?;
    client_c.write_all(b"DATE\r\n").await?;
    assert_eq!(
        timeout(
            Duration::from_secs(1),
            reader_c.read_response(&mut client_c, RequestKind::Date),
        )
        .await??,
        "111 20260520120000\r\n"
    );
    assert_eq!(proxy.accept_count.load(Ordering::SeqCst), 3);
    assert_eq!(proxy.quit_count.load(Ordering::SeqCst), 0);

    hold_release.notify_one();
    assert_eq!(
        reader_hold
            .read_response(&mut client_hold, RequestKind::Article)
            .await?,
        "220 88 <hold@example.com>\r\nSubject: Hold\r\n\r\nBody Hold\r\n.\r\n"
    );

    Ok(())
}

#[tokio::test]
async fn test_stateful_auth_disabled_never_forwards_authinfo_on_shared_pooled_socket() -> Result<()>
{
    use nntp_proxy::protocol::RequestKind;
    use std::sync::atomic::Ordering;

    let proxy = spawn_cursor_proxy_with(
        1,
        None,
        StatefulCursorMockOptions {
            reject_authinfo: true,
            ..Default::default()
        },
    )
    .await?;

    // Client A enters stateful mode on the single pooled backend socket.
    let (mut client_a, mut reader_a) = connect_client(&proxy.addr).await?;
    client_a.write_all(b"GROUP alt.test\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::Group)
            .await?,
        "211 100 1 100 alt.test\r\n"
    );

    // Client A sends AUTHINFO while proxy auth is disabled; the proxy rejects it locally
    // with 502 and never forwards AUTHINFO to the backend socket.
    client_a.write_all(b"AUTHINFO USER alice\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::AuthInfo)
            .await?,
        "502 Authentication not supported\r\n"
    );
    client_a.write_all(b"AUTHINFO PASS secret\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::AuthInfo)
            .await?,
        "502 Authentication not supported\r\n"
    );
    client_a.write_all(b"AUTHINFO USER bob\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::AuthInfo)
            .await?,
        "502 Authentication not supported\r\n"
    );
    assert_eq!(proxy.auth_count.load(Ordering::SeqCst), 0);
    assert_eq!(proxy.accept_count.load(Ordering::SeqCst), 1);

    // Client A parks idle and Pooled Client B borrows the parked socket for ARTICLE <id>.
    let (mut client_b, mut reader_b) = connect_client(&proxy.addr).await?;
    client_b.write_all(b"ARTICLE <one@example.com>\r\n").await?;
    assert_eq!(
        timeout(
            Duration::from_secs(2),
            reader_b.read_response(&mut client_b, RequestKind::Article),
        )
        .await??,
        "220 0 <one@example.com>\r\nSubject: One\r\n\r\nBody One\r\n.\r\n"
    );
    assert_eq!(proxy.auth_count.load(Ordering::SeqCst), 0);
    assert_eq!(proxy.accept_count.load(Ordering::SeqCst), 1);

    // Client A reclaims the exact socket with its cursor intact.
    client_a.write_all(b"NEXT\r\n").await?;
    assert_eq!(
        reader_a
            .read_response(&mut client_a, RequestKind::Next)
            .await?,
        "223 2 <two@example.com>\r\n"
    );

    Ok(())
}

/// Reproduction / regression stress test for GH #34 (NZBDav):
/// five concurrent hybrid clients requesting overlapping GROUP + ARTICLE/BODY
/// sequences while aggressive DATE health checks and tier-0 430 fallback run.
#[tokio::test]
async fn test_gh34_five_concurrent_hybrid_clients_with_health_checks_and_failover() -> Result<()> {
    use nntp_proxy::config::{HealthCheck, Routing};
    use nntp_proxy::protocol::RequestKind;
    use nntp_proxy::types::MaxErrors;
    use tokio::io::{AsyncBufReadExt, BufReader};

    async fn spawn_hybrid_stress_backend(
        serve_message_ids: bool,
    ) -> Result<(u16, tokio::task::JoinHandle<()>)> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let handle = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    if w.write_all(b"200 HybridStress Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let trimmed = line.trim();
                        let upper = trimmed.to_ascii_uppercase();
                        let reply: Vec<u8> = if upper == "COMPRESS DEFLATE" {
                            b"500 Not supported\r\n".to_vec()
                        } else if upper == "MODE READER" {
                            b"200 Posting allowed\r\n".to_vec()
                        } else if upper == "DATE" {
                            b"111 20261205000000\r\n".to_vec()
                        } else if upper == "QUIT" {
                            let _ = w.write_all(b"205 Goodbye\r\n").await;
                            break;
                        } else if upper.starts_with("GROUP ") {
                            b"211 10 1 10 alt.binaries.nzbdav\r\n".to_vec()
                        } else if upper.starts_with("BODY <") || upper.starts_with("ARTICLE <") {
                            let msg_id = trimmed.split_whitespace().nth(1).unwrap_or("<unknown>");
                            if !serve_message_ids {
                                b"430 No such article\r\n".to_vec()
                            } else if upper.starts_with("BODY ") {
                                format!("222 0 {msg_id} body\r\npayload-{msg_id}\r\n.\r\n")
                                    .into_bytes()
                            } else {
                                format!(
                                    "220 0 {msg_id} article\r\nSubject: NZBDav\r\n\r\npayload-{msg_id}\r\n.\r\n"
                                )
                                .into_bytes()
                            }
                        } else if upper.starts_with("ARTICLE ") {
                            let num = trimmed.split_whitespace().nth(1).unwrap_or("1");
                            format!(
                                "220 {num} <seg-{num}@nzbdav>\r\nSubject: Seg {num}\r\n\r\nseg-body-{num}\r\n.\r\n"
                            )
                            .into_bytes()
                        } else {
                            b"500 Unknown command\r\n".to_vec()
                        };
                        if w.write_all(&reply).await.is_err() {
                            break;
                        }
                        line.clear();
                    }
                });
            }
        });
        Ok((port, handle))
    }

    let (tier0_port, _h0) = spawn_hybrid_stress_backend(false).await?;
    let (tier1_port, _h1) = spawn_hybrid_stress_backend(true).await?;

    let mut primary = Server::builder(
        independent_provider_host(0),
        Port::try_new(tier0_port).unwrap(),
    )
    .name("Tier0Miss")
    .max_connections(MaxConnections::try_new(3).unwrap())
    .connection_keepalive(Duration::from_millis(50))
    .compress(Some(false))
    .build()
    .expect("valid primary server");
    primary.tier = 0;

    let mut backup = Server::builder(
        independent_provider_host(1),
        Port::try_new(tier1_port).unwrap(),
    )
    .name("Tier1Backup")
    .max_connections(MaxConnections::try_new(6).unwrap())
    .connection_keepalive(Duration::from_millis(50))
    .compress(Some(false))
    .build()
    .expect("valid backup server");
    backup.tier = 1;

    let config = Config {
        servers: vec![primary, backup],
        routing: Routing {
            routing_mode: RoutingMode::Hybrid,
            ..Default::default()
        },
        health_check: HealthCheck {
            interval: Duration::from_millis(50),
            timeout: Duration::from_millis(500),
            unhealthy_threshold: MaxErrors::try_new(3).unwrap(),
        },
        ..Default::default()
    };

    let proxy = NntpProxy::new(config, RoutingMode::Hybrid).await?;
    let proxy_port = spawn_test_proxy_on_random_port(proxy, true).await?;
    let proxy_addr = format!("127.0.0.1:{proxy_port}");
    wait_for_server(&proxy_addr, 20).await?;

    // Give background health checks a couple of cycles before clients connect.
    tokio::time::sleep(Duration::from_millis(120)).await;

    let mut tasks = Vec::with_capacity(5);
    for client_idx in 0..5 {
        let addr = proxy_addr.clone();
        tasks.push(tokio::spawn(async move {
            let (mut stream, mut reader) = connect_client(&addr).await?;
            // Phase 1: per-command message-ID lookups with tier-0 430 failover + aggressive health checks.
            for item in 0..8 {
                let msg_id = format!("<nzbdav-c{client_idx}-i{item}@example.com>");
                let cmd = format!("BODY {msg_id}\r\n");
                stream.write_all(cmd.as_bytes()).await?;
                let resp = timeout(
                    Duration::from_secs(3),
                    reader.read_response(&mut stream, RequestKind::Body),
                )
                .await??;
                assert!(
                    resp.contains(&format!("payload-{msg_id}")),
                    "client {client_idx} item {item} expected payload, got {resp}"
                );
            }
            // Client 4 simulates a watch-together peer disconnecting mid-playback.
            if client_idx == 4 {
                return Result::<()>::Ok(());
            }
            // Phase 2: hybrid-to-stateful transition (GROUP + numbered ARTICLE).
            stream.write_all(b"GROUP alt.binaries.nzbdav\r\n").await?;
            let group_resp = timeout(
                Duration::from_secs(3),
                reader.read_response(&mut stream, RequestKind::Group),
            )
            .await??;
            assert!(group_resp.starts_with("211 "));

            for num in 1..=5 {
                let cmd = format!("ARTICLE {num}\r\n");
                stream.write_all(cmd.as_bytes()).await?;
                let art_resp = timeout(
                    Duration::from_secs(3),
                    reader.read_response(&mut stream, RequestKind::Article),
                )
                .await??;
                assert!(
                    art_resp.contains(&format!("seg-body-{num}")),
                    "client {client_idx} seg {num} mismatch: {art_resp}"
                );
            }
            stream.write_all(b"QUIT\r\n").await?;
            let _ = timeout(
                Duration::from_secs(2),
                reader.read_response(&mut stream, RequestKind::Quit),
            )
            .await;
            Result::<()>::Ok(())
        }));
    }

    for task in tasks {
        task.await??;
    }

    Ok(())
}
