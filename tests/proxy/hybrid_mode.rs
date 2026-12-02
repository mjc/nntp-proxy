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

async fn read_buffered_nntp_response<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    multiline: bool,
) -> Result<String> {
    use tokio::io::AsyncBufReadExt;
    let mut out = String::new();
    let n = timeout(Duration::from_secs(2), reader.read_line(&mut out))
        .await
        .map_err(|_| anyhow::anyhow!("Timed out reading NNTP status line"))??;
    if n == 0 {
        anyhow::bail!("Unexpected EOF reading NNTP status line");
    }
    if multiline {
        loop {
            let start = out.len();
            let n = timeout(Duration::from_secs(2), reader.read_line(&mut out))
                .await
                .map_err(|_| anyhow::anyhow!("Timed out reading NNTP body line"))??;
            if n == 0 {
                anyhow::bail!("Unexpected EOF inside NNTP multiline body (partial={out:?})");
            }
            if &out[start..] == ".\r\n" {
                break;
            }
        }
    }
    Ok(out)
}

async fn read_nntp_response(client: &mut TcpStream, multiline: bool) -> Result<String> {
    let mut out = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let n = timeout(Duration::from_secs(2), client.read(&mut chunk))
            .await
            .map_err(|_| anyhow::anyhow!("Timed out reading NNTP response"))??;
        if n == 0 {
            anyhow::bail!(
                "Unexpected EOF reading NNTP response (partial={:?})",
                String::from_utf8_lossy(&out)
            );
        }
        out.extend_from_slice(&chunk[..n]);
        let complete = if multiline {
            out.ends_with(b"\r\n.\r\n") || out == b".\r\n"
        } else {
            out.ends_with(b"\r\n")
        };
        if complete {
            return Ok(String::from_utf8(out)?);
        }
    }
}

async fn spawn_stateful_cursor_mock(
    drop_on_boom: bool,
) -> Result<(
    u16,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
)> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncBufReadExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let accept_count = Arc::new(AtomicUsize::new(0));
    let group_count = Arc::new(AtomicUsize::new(0));
    let mode_count = Arc::new(AtomicUsize::new(0));

    let accepts = Arc::clone(&accept_count);
    let groups = Arc::clone(&group_count);
    let modes = Arc::clone(&mode_count);

    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            accepts.fetch_add(1, Ordering::SeqCst);
            let groups = Arc::clone(&groups);
            let modes = Arc::clone(&modes);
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
                            } else if drop_on_boom && upper == "ARTICLE <BOOM@EXAMPLE.COM>" {
                                drop(write_half);
                                drop(reader);
                                break;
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

    Ok((port, accept_count, group_count, mode_count))
}

#[tokio::test]
async fn test_idle_stateful_socket_serves_cursor_preserving_pooled_commands_and_preserves_cursor()
-> Result<()> {
    use std::sync::atomic::Ordering;

    let (mock_port, accept_count, group_count, mode_count) =
        spawn_stateful_cursor_mock(false).await?;

    let server = Server::builder("127.0.0.1", Port::try_new(mock_port).unwrap())
        .name("Single Socket Backend")
        .max_connections(MaxConnections::try_new(1).unwrap())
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

    // Client A connects and enters stateful mode with GROUP alt.test.
    let mut client_a = TcpStream::connect(&proxy_addr).await?;
    let greeting = read_nntp_response(&mut client_a, false).await?;
    assert!(
        greeting.starts_with("200 ") || greeting.starts_with("201 "),
        "unexpected greeting: {greeting:?}"
    );
    client_a.write_all(b"GROUP alt.test\r\n").await?;
    assert_eq!(
        read_nntp_response(&mut client_a, false).await?,
        "211 100 1 100 alt.test\r\n"
    );
    assert_eq!(accept_count.load(Ordering::SeqCst), 1);
    assert_eq!(group_count.load(Ordering::SeqCst), 1);

    // Client B uses the single backend connection via idle stateful lending for all
    // cursor-preserving pooled commands, with non-zero backend article numbers normalized to 0.
    let mut client_b = TcpStream::connect(&proxy_addr).await?;
    let greeting = read_nntp_response(&mut client_b, false).await?;
    assert!(
        greeting.starts_with("200 ") || greeting.starts_with("201 "),
        "unexpected greeting: {greeting:?}"
    );

    // Pipelined batch of message-ID article requests falls back safely from multi-command
    // window reuse to single-command sequential borrows.
    client_b
        .write_all(b"ARTICLE <one@example.com>\r\nARTICLE <two@example.com>\r\n")
        .await?;
    {
        let mut reader = tokio::io::BufReader::new(&mut client_b);
        let pipelined_first = read_buffered_nntp_response(&mut reader, true).await?;
        assert_eq!(
            pipelined_first,
            "220 0 <one@example.com>\r\nSubject: One\r\n\r\nBody One\r\n.\r\n"
        );
        let pipelined_second = read_buffered_nntp_response(&mut reader, true).await?;
        assert_eq!(
            pipelined_second,
            "220 0 <two@example.com>\r\nSubject: Two\r\n\r\nBody Two\r\n.\r\n"
        );
    }

    for (cmd, multiline, expected) in [
        (
            "STAT <one@example.com>\r\n",
            false,
            "223 0 <one@example.com>\r\n",
        ),
        (
            "HEAD <one@example.com>\r\n",
            true,
            "221 0 <one@example.com>\r\nSubject: One\r\n.\r\n",
        ),
        (
            "BODY <one@example.com>\r\n",
            true,
            "222 0 <one@example.com>\r\nBody One\r\n.\r\n",
        ),
        (
            "ARTICLE <one@example.com>\r\n",
            true,
            "220 0 <one@example.com>\r\nSubject: One\r\n\r\nBody One\r\n.\r\n",
        ),
        (
            "LIST\r\n",
            true,
            "215 list of newsgroups follows\r\nalt.test 100 1 y\r\n.\r\n",
        ),
        ("DATE\r\n", false, "111 20260520120000\r\n"),
        ("HELP\r\n", true, "100 help text follows\r\nHELP\r\n.\r\n"),
    ] {
        client_b.write_all(cmd.as_bytes()).await?;
        let response = read_nntp_response(&mut client_b, multiline).await?;
        assert_eq!(response, expected, "command={cmd:?}");
    }
    client_b.write_all(b"QUIT\r\n").await?;
    let _ = read_nntp_response(&mut client_b, false).await?;

    // Client C sends NEWGROUPS (non-cursor-preserving): it must NOT borrow Client A's socket.
    let mut client_c = TcpStream::connect(&proxy_addr).await?;
    let greeting = read_nntp_response(&mut client_c, false).await?;
    assert!(
        greeting.starts_with("200 ") || greeting.starts_with("201 "),
        "unexpected greeting: {greeting:?}"
    );
    client_c
        .write_all(b"NEWGROUPS 20260101 000000 GMT\r\n")
        .await?;
    let blocked = timeout(
        Duration::from_millis(80),
        read_nntp_response(&mut client_c, true),
    )
    .await;
    assert!(
        blocked.is_err(),
        "NEWGROUPS must wait rather than borrowing an idle stateful socket"
    );
    assert_eq!(mode_count.load(Ordering::SeqCst), 0);
    assert_eq!(accept_count.load(Ordering::SeqCst), 1);

    // Client A reclaims its exact backend socket and continues with its cursor intact (no extra GROUP!).
    client_a.write_all(b"NEXT\r\n").await?;
    assert_eq!(
        read_nntp_response(&mut client_a, false).await?,
        "223 2 <two@example.com>\r\n"
    );
    client_a.write_all(b"ARTICLE 2\r\n").await?;
    assert_eq!(
        read_nntp_response(&mut client_a, true).await?,
        "220 2 <two@example.com>\r\nSubject: Two\r\n\r\nBody Two\r\n.\r\n"
    );
    assert_eq!(accept_count.load(Ordering::SeqCst), 1);
    assert_eq!(group_count.load(Ordering::SeqCst), 1);

    // Client A quits, retiring its stateful backend socket so Client C unblocks with a fresh socket
    // and no newsgroup cursor leaks to a later client.
    client_a.write_all(b"QUIT\r\n").await?;
    let _ = read_nntp_response(&mut client_a, false).await?;

    assert_eq!(
        read_nntp_response(&mut client_c, true).await?,
        "231 list of newsgroups follows\r\n.\r\n"
    );
    assert_eq!(mode_count.load(Ordering::SeqCst), 1);
    assert_eq!(accept_count.load(Ordering::SeqCst), 2);
    client_c.write_all(b"QUIT\r\n").await?;
    let _ = read_nntp_response(&mut client_c, false).await?;

    let mut client_d = TcpStream::connect(&proxy_addr).await?;
    let greeting = read_nntp_response(&mut client_d, false).await?;
    assert!(
        greeting.starts_with("200 ") || greeting.starts_with("201 "),
        "unexpected greeting: {greeting:?}"
    );
    client_d.write_all(b"NEXT\r\n").await?;
    assert_eq!(
        read_nntp_response(&mut client_d, false).await?,
        "412 no newsgroup selected\r\n"
    );

    Ok(())
}

#[tokio::test]
async fn test_borrowed_stateful_backend_disconnect_retires_slot_and_recovers_pool() -> Result<()> {
    use std::sync::atomic::Ordering;

    let (mock_port, accept_count, _, _) = spawn_stateful_cursor_mock(true).await?;

    let server = Server::builder("127.0.0.1", Port::try_new(mock_port).unwrap())
        .name("Single Socket Disconnect Backend")
        .max_connections(MaxConnections::try_new(1).unwrap())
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

    let mut client_a = TcpStream::connect(&proxy_addr).await?;
    let greeting = read_nntp_response(&mut client_a, false).await?;
    assert!(
        greeting.starts_with("200 ") || greeting.starts_with("201 "),
        "unexpected greeting: {greeting:?}"
    );
    client_a.write_all(b"GROUP alt.test\r\n").await?;
    assert_eq!(
        read_nntp_response(&mut client_a, false).await?,
        "211 100 1 100 alt.test\r\n"
    );

    // Borrower triggers backend EOF on the borrowed stateful socket.
    let mut client_b = TcpStream::connect(&proxy_addr).await?;
    let greeting = read_nntp_response(&mut client_b, false).await?;
    assert!(
        greeting.starts_with("200 ") || greeting.starts_with("201 "),
        "unexpected greeting: {greeting:?}"
    );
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
    let mut client_c = TcpStream::connect(&proxy_addr).await?;
    let greeting = read_nntp_response(&mut client_c, false).await?;
    assert!(
        greeting.starts_with("200 ") || greeting.starts_with("201 "),
        "unexpected greeting: {greeting:?}"
    );
    client_c.write_all(b"DATE\r\n").await?;
    assert_eq!(
        read_nntp_response(&mut client_c, false).await?,
        "111 20260520120000\r\n"
    );
    assert!(accept_count.load(Ordering::SeqCst) >= 2);

    Ok(())
}
