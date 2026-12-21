//! Additional CAPABILITIES matrix tests (RFC 4643)
//!
//! Ensure CAPABILITIES injection/stripping is correct across routing modes.

use anyhow::Result;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::time::{Duration, timeout};

use crate::test_helpers::{
    MockNntpServer, RfcTestClient, connect_and_read_greeting, create_test_config_with_auth,
    send_command_read_line, spawn_proxy_with_config,
};
use nntp_proxy::RoutingMode;

const BACKEND_CAPS_VARIANT: &str =
    "101 Backend CAPABILITIES\r\nVERSION 2\r\nSTARTTLS\r\nSASL PLAIN\r\nCOMPRESS GZIP\r\n.\r\n";

const BACKEND_CAPS_WITH_OVER_HDR: &str =
    "101 Backend CAPABILITIES\r\nVERSION 2\r\nSTARTTLS\r\nOVER\r\nHDR\r\n.\r\n";

async fn spawn_caps_client_with_backend_caps(
    mode: RoutingMode,
    config_auth: bool,
    backend_caps: &'static str,
) -> Result<RfcTestClient> {
    if config_auth {
        RfcTestClient::spawn_with_auth(mode, "caps-backend", "alice", "wonderland", move |_port| {
            MockNntpServer::new()
                .with_name("CapsVariantBackend")
                .on_command("CAPABILITIES", backend_caps)
        })
        .await
    } else {
        RfcTestClient::spawn(mode, "caps-backend", move |_port| {
            MockNntpServer::new()
                .with_name("CapsVariantBackend")
                .on_command("CAPABILITIES", backend_caps)
        })
        .await
    }
}

async fn spawn_caps_client_with_mode_and_config(
    mode: RoutingMode,
    config_auth: bool,
) -> Result<RfcTestClient> {
    spawn_caps_client_with_backend_caps(mode, config_auth, BACKEND_CAPS_VARIANT).await
}

async fn spawn_authenticated_stateful_caps_client() -> Result<tokio::net::TcpStream> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                if stream
                    .write_all(b"200 StatefulCaps Ready\r\n")
                    .await
                    .is_err()
                {
                    return;
                }

                let mut pending = Vec::new();
                let mut buffer = [0u8; 1024];

                loop {
                    let n = match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    pending.extend_from_slice(&buffer[..n]);

                    while let Some(pos) = pending.windows(2).position(|w| w == b"\r\n") {
                        let line: Vec<u8> = pending.drain(..pos + 2).collect();
                        let cmd = String::from_utf8_lossy(&line).trim().to_uppercase();

                        let response: &[u8] = if cmd.starts_with("MODE READER") {
                            b"200 Reader mode on\r\n"
                        } else if cmd.starts_with("AUTHINFO USER") {
                            b"381 Password required\r\n"
                        } else if cmd.starts_with("AUTHINFO PASS") {
                            b"281 Authentication accepted\r\n"
                        } else if cmd.starts_with("DATE") {
                            b"111 20260505155900\r\n"
                        } else if cmd.starts_with("HELP") {
                            if stream
                                .write_all(b"100 Help follows\r\nThis is help text\r\n.\r\n")
                                .await
                                .is_err()
                            {
                                return;
                            }
                            continue;
                        } else if cmd.starts_with("QUIT") {
                            b"205 Goodbye\r\n"
                        } else {
                            b"500 What?\r\n"
                        };

                        if stream.write_all(response).await.is_err() {
                            return;
                        }

                        if cmd.starts_with("QUIT") {
                            return;
                        }
                    }
                }
            });
        }
    });

    let config = create_test_config_with_auth(vec![port], "alice", "wonderland");
    let proxy_port = spawn_proxy_with_config(config, RoutingMode::Stateful).await?;
    connect_and_read_greeting(proxy_port).await
}

async fn read_line_with_timeout(reader: &mut BufReader<tokio::net::TcpStream>) -> Result<String> {
    let mut line = String::new();
    let n = timeout(Duration::from_secs(2), reader.read_line(&mut line)).await??;
    anyhow::ensure!(n > 0, "connection closed before expected line");
    Ok(line)
}

#[tokio::test]
async fn test_capabilities_in_hybrid_before_auth_injects_authinfo() -> Result<()> {
    let mut client = spawn_caps_client_with_mode_and_config(RoutingMode::Hybrid, true).await?;

    let body = client
        .expect_multiline("CAPABILITIES", "101")
        .await?
        .concat();
    assert!(
        body.contains("AUTHINFO USER\r\n"),
        "Proxy should inject AUTHINFO USER when configured for client auth and before auth, got: {body:?}"
    );
    assert!(
        !body.contains("AUTHINFO USER PASS"),
        "PASS is not a valid RFC 4643 §3.4 capability variant: {body:?}"
    );
    assert!(
        !body.contains("STARTTLS"),
        "Proxy must not leak STARTTLS, got: {body:?}"
    );
    Ok(())
}

#[tokio::test]
async fn test_capabilities_in_per_command_after_auth_strips_authinfo() -> Result<()> {
    let mut client = spawn_caps_client_with_mode_and_config(RoutingMode::PerCommand, true).await?;

    client.authenticate("alice", "wonderland").await?;
    let body = client
        .expect_multiline("CAPABILITIES", "101")
        .await?
        .concat();
    assert!(
        !body.contains("AUTHINFO"),
        "Proxy must not advertise AUTHINFO after client auth, got: {body:?}"
    );
    Ok(())
}

#[tokio::test]
async fn test_capabilities_no_inject_when_proxy_no_auth() -> Result<()> {
    // When the proxy is not configured for client auth, it should not inject AUTHINFO
    let mut client = spawn_caps_client_with_mode_and_config(RoutingMode::PerCommand, false).await?;

    let body = client
        .expect_multiline("CAPABILITIES", "101")
        .await?
        .concat();
    assert!(
        !body.contains("AUTHINFO"),
        "Proxy must not inject AUTHINFO when not configured for client auth"
    );
    Ok(())
}

#[tokio::test]
async fn test_capabilities_filters_backend_only_features() -> Result<()> {
    // Ensure backend-only features like SASL/COMPRESS/STARTTLS are not forwarded to clients
    let mut client = spawn_caps_client_with_mode_and_config(RoutingMode::Hybrid, true).await?;

    let body = client
        .expect_multiline("CAPABILITIES", "101")
        .await?
        .concat();
    assert!(
        !body.contains("SASL"),
        "Proxy must filter SASL from CAPABILITIES"
    );
    assert!(
        !body.contains("COMPRESS"),
        "Proxy must filter COMPRESS from CAPABILITIES"
    );
    Ok(())
}

#[tokio::test]
async fn test_stateful_capabilities_reply_waits_for_prior_backend_multiline() -> Result<()> {
    let mut client = spawn_authenticated_stateful_caps_client().await?;

    let resp = send_command_read_line(&mut client, "AUTHINFO USER alice").await?;
    assert!(
        resp.starts_with("381"),
        "Expected 381 password required, got: {resp:?}"
    );
    let resp = send_command_read_line(&mut client, "AUTHINFO PASS wonderland").await?;
    assert!(
        resp.starts_with("281"),
        "Expected 281 auth accepted, got: {resp:?}"
    );

    client
        .write_all(b"DATE\r\nHELP\r\nCAPABILITIES\r\n")
        .await?;

    let mut reader = BufReader::new(client);
    let date = read_line_with_timeout(&mut reader).await?;
    assert!(
        date.starts_with("111"),
        "Expected DATE response first, got: {date:?}"
    );

    let help_status = read_line_with_timeout(&mut reader).await?;
    assert!(
        help_status.starts_with("100"),
        "Expected HELP status before local CAPABILITIES, got: {help_status:?}"
    );

    let help_body = read_line_with_timeout(&mut reader).await?;
    assert_eq!(
        help_body, "This is help text\r\n",
        "Expected HELP body before local CAPABILITIES"
    );

    let help_terminator = read_line_with_timeout(&mut reader).await?;
    assert_eq!(
        help_terminator, ".\r\n",
        "Expected HELP terminator before local CAPABILITIES"
    );

    let caps_status = read_line_with_timeout(&mut reader).await?;
    assert!(
        caps_status.starts_with("101"),
        "Expected deferred CAPABILITIES only after HELP completed, got: {caps_status:?}"
    );

    Ok(())
}

#[tokio::test]
async fn test_stateful_capabilities_stays_ordered_before_later_backend_reply() -> Result<()> {
    let mut client = spawn_authenticated_stateful_caps_client().await?;

    let resp = send_command_read_line(&mut client, "AUTHINFO USER alice").await?;
    assert!(
        resp.starts_with("381"),
        "Expected 381 password required, got: {resp:?}"
    );
    let resp = send_command_read_line(&mut client, "AUTHINFO PASS wonderland").await?;
    assert!(
        resp.starts_with("281"),
        "Expected 281 auth accepted, got: {resp:?}"
    );

    client
        .write_all(b"HELP\r\nCAPABILITIES\r\nDATE\r\n")
        .await?;

    let mut reader = BufReader::new(client);
    let help_status = read_line_with_timeout(&mut reader).await?;
    assert!(
        help_status.starts_with("100"),
        "Expected HELP status first, got: {help_status:?}"
    );

    let help_body = read_line_with_timeout(&mut reader).await?;
    assert_eq!(
        help_body, "This is help text\r\n",
        "Expected HELP body before local CAPABILITIES"
    );

    let help_terminator = read_line_with_timeout(&mut reader).await?;
    assert_eq!(
        help_terminator, ".\r\n",
        "Expected HELP terminator before local CAPABILITIES"
    );

    let caps_status = read_line_with_timeout(&mut reader).await?;
    assert!(
        caps_status.starts_with("101"),
        "Expected deferred CAPABILITIES before later DATE, got: {caps_status:?}"
    );

    let caps_version = read_line_with_timeout(&mut reader).await?;
    assert_eq!(caps_version, "VERSION 2\r\n");

    let caps_reader = read_line_with_timeout(&mut reader).await?;
    assert_eq!(caps_reader, "READER\r\n");

    assert_eq!(
        read_line_with_timeout(&mut reader).await?,
        "LIST ACTIVE NEWSGROUPS\r\n"
    );
    let caps_terminator = read_line_with_timeout(&mut reader).await?;
    assert_eq!(
        caps_terminator, ".\r\n",
        "Expected full CAPABILITIES response before DATE"
    );

    let date = read_line_with_timeout(&mut reader).await?;
    assert!(
        date.starts_with("111"),
        "Expected DATE only after deferred CAPABILITIES, got: {date:?}"
    );

    Ok(())
}

#[tokio::test]
async fn test_stateful_capabilities_stays_ordered_between_backend_replies() -> Result<()> {
    let mut client = spawn_authenticated_stateful_caps_client().await?;

    let resp = send_command_read_line(&mut client, "AUTHINFO USER alice").await?;
    assert!(
        resp.starts_with("381"),
        "Expected 381 password required, got: {resp:?}"
    );
    let resp = send_command_read_line(&mut client, "AUTHINFO PASS wonderland").await?;
    assert!(
        resp.starts_with("281"),
        "Expected 281 auth accepted, got: {resp:?}"
    );

    client
        .write_all(b"DATE\r\nCAPABILITIES\r\nDATE\r\n")
        .await?;

    let mut reader = BufReader::new(client);
    let first_date = read_line_with_timeout(&mut reader).await?;
    assert!(
        first_date.starts_with("111"),
        "Expected first DATE response before CAPABILITIES, got: {first_date:?}"
    );

    let caps_status = read_line_with_timeout(&mut reader).await?;
    assert!(
        caps_status.starts_with("101"),
        "Expected deferred CAPABILITIES between DATE responses, got: {caps_status:?}"
    );

    let caps_version = read_line_with_timeout(&mut reader).await?;
    assert_eq!(caps_version, "VERSION 2\r\n");

    let caps_reader = read_line_with_timeout(&mut reader).await?;
    assert_eq!(caps_reader, "READER\r\n");

    assert_eq!(
        read_line_with_timeout(&mut reader).await?,
        "LIST ACTIVE NEWSGROUPS\r\n"
    );
    let caps_terminator = read_line_with_timeout(&mut reader).await?;
    assert_eq!(
        caps_terminator, ".\r\n",
        "Expected full CAPABILITIES response before the second DATE"
    );

    let second_date = read_line_with_timeout(&mut reader).await?;
    assert!(
        second_date.starts_with("111"),
        "Expected second DATE only after deferred CAPABILITIES, got: {second_date:?}"
    );

    Ok(())
}

#[tokio::test]
async fn test_capabilities_in_per_command_omits_reader_over_and_hdr_with_and_without_auth()
-> Result<()> {
    // Without auth: VERSION 2 only (no READER/AUTHINFO/OVER/HDR).
    let mut no_auth =
        spawn_caps_client_with_mode_and_config(RoutingMode::PerCommand, false).await?;
    let lines = no_auth.expect_multiline("CAPABILITIES", "101").await?;
    assert!(lines.iter().any(|l| l.trim() == "VERSION 2"), "{lines:?}");
    assert!(!lines.iter().any(|l| l.trim() == "READER"), "{lines:?}");
    assert!(!lines.iter().any(|l| l.trim() == "OVER"), "{lines:?}");
    assert!(!lines.iter().any(|l| l.trim() == "HDR"), "{lines:?}");
    assert!(!lines.iter().any(|l| l.contains("AUTHINFO")), "{lines:?}");

    // With auth enabled: before auth includes AUTHINFO USER, still omits READER/OVER/HDR.
    let mut with_auth =
        spawn_caps_client_with_mode_and_config(RoutingMode::PerCommand, true).await?;
    let pre_auth = with_auth.expect_multiline("CAPABILITIES", "101").await?;
    assert!(
        !pre_auth.iter().any(|l| l.trim() == "READER"),
        "{pre_auth:?}"
    );
    assert!(
        pre_auth.iter().any(|l| l.trim() == "AUTHINFO USER"),
        "{pre_auth:?}"
    );
    assert!(!pre_auth.iter().any(|l| l.trim() == "OVER"), "{pre_auth:?}");
    assert!(!pre_auth.iter().any(|l| l.trim() == "HDR"), "{pre_auth:?}");

    // After auth: omits AUTHINFO, READER, OVER, and HDR.
    with_auth.authenticate("alice", "wonderland").await?;
    let post_auth = with_auth.expect_multiline("CAPABILITIES", "101").await?;
    assert!(
        !post_auth.iter().any(|l| l.trim() == "READER"),
        "{post_auth:?}"
    );
    assert!(
        !post_auth.iter().any(|l| l.contains("AUTHINFO")),
        "{post_auth:?}"
    );
    assert!(
        !post_auth.iter().any(|l| l.trim() == "OVER"),
        "{post_auth:?}"
    );
    assert!(
        !post_auth.iter().any(|l| l.trim() == "HDR"),
        "{post_auth:?}"
    );

    Ok(())
}

#[tokio::test]
async fn test_capabilities_in_hybrid_and_stateful_match_backend_over_and_hdr() -> Result<()> {
    for mode in [RoutingMode::Hybrid, RoutingMode::Stateful] {
        for auth in [false, true] {
            for (backend_caps, expect_over_hdr) in [
                (BACKEND_CAPS_VARIANT, false),
                (BACKEND_CAPS_WITH_OVER_HDR, true),
            ] {
                let mut client =
                    spawn_caps_client_with_backend_caps(mode, auth, backend_caps).await?;
                let pre = client.expect_multiline("CAPABILITIES", "101").await?;
                assert!(pre.iter().any(|l| l.trim() == "READER"), "{mode:?} {pre:?}");
                assert_eq!(
                    pre.iter().any(|l| l.trim() == "OVER"),
                    expect_over_hdr,
                    "{mode:?} {pre:?}"
                );
                assert_eq!(
                    pre.iter().any(|l| l.trim() == "HDR"),
                    expect_over_hdr,
                    "{mode:?} {pre:?}"
                );
                assert_eq!(
                    pre.iter().any(|l| l.trim() == "AUTHINFO USER"),
                    auth,
                    "{mode:?} auth={auth} {pre:?}"
                );

                if auth {
                    client.authenticate("alice", "wonderland").await?;
                    let post = client.expect_multiline("CAPABILITIES", "101").await?;
                    assert!(
                        post.iter().any(|l| l.trim() == "READER"),
                        "{mode:?} {post:?}"
                    );
                    assert_eq!(
                        post.iter().any(|l| l.trim() == "OVER"),
                        expect_over_hdr,
                        "{mode:?} {post:?}"
                    );
                    assert_eq!(
                        post.iter().any(|l| l.trim() == "HDR"),
                        expect_over_hdr,
                        "{mode:?} {post:?}"
                    );
                    assert!(
                        !post.iter().any(|l| l.contains("AUTHINFO")),
                        "{mode:?} {post:?}"
                    );
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn test_capabilities_in_hybrid_intersects_multiple_backends() -> Result<()> {
    let (port_a, _backend_a) = MockNntpServer::new()
        .with_name("BackendAll")
        .on_command(
            "CAPABILITIES",
            "101 Capability list:\r\nVERSION 2\r\nOVER\r\nHDR\r\n.\r\n",
        )
        .spawn_on_random_port()
        .await?;
    let (port_b, _backend_b) = MockNntpServer::new()
        .with_name("BackendOverOnly")
        .on_command(
            "CAPABILITIES",
            "101 Capability list:\r\nVERSION 2\r\nOVER\r\n.\r\n",
        )
        .spawn_on_random_port()
        .await?;

    let config =
        crate::test_helpers::create_test_config(vec![(port_a, "backend-a"), (port_b, "backend-b")]);
    let proxy_port = spawn_proxy_with_config(config, RoutingMode::Hybrid).await?;
    let mut client = connect_and_read_greeting(proxy_port).await?;

    client.write_all(b"CAPABILITIES\r\n").await?;
    let mut reader = BufReader::new(client);
    let mut lines = Vec::new();
    loop {
        let line = read_line_with_timeout(&mut reader).await?;
        let is_end = line == ".\r\n";
        lines.push(line);
        if is_end {
            break;
        }
    }

    assert!(lines.iter().any(|l| l.trim() == "READER"), "{lines:?}");
    assert!(lines.iter().any(|l| l.trim() == "OVER"), "{lines:?}");
    assert!(!lines.iter().any(|l| l.trim() == "HDR"), "{lines:?}");
    Ok(())
}
