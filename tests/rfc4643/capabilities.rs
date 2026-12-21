//! RFC 4643 CAPABILITIES compliance tests.
//!
//! These tests exercise the proxy's synthetic CAPABILITIES response rather than
//! just command classification. The proxy must expose AUTHINFO before client
//! authentication and suppress it afterward, while hiding backend-only features
//! that do not reflect the proxy's public behavior.

use anyhow::Result;

use crate::test_helpers::{MockNntpServer, RfcTestClient};
use nntp_proxy::RoutingMode;

const BACKEND_CAPABILITIES: &str =
    "101 Backend capability list:\r\nVERSION 2\r\nSTARTTLS\r\nCOMPRESS GZIP\r\nSASL PLAIN\r\n.\r\n";

fn capabilities_body(lines: &[String]) -> String {
    lines.concat()
}

fn assert_proxy_capabilities_are_synthetic(
    body: &str,
    routing_mode: RoutingMode,
    expect_authinfo: bool,
    expect_over_hdr: bool,
) {
    assert_eq!(
        body.contains("AUTHINFO USER\r\n"),
        expect_authinfo,
        "Unexpected AUTHINFO advertisement in CAPABILITIES body: {body:?}"
    );
    assert!(
        !body.contains("AUTHINFO USER PASS"),
        "PASS is not a valid RFC 4643 §3.4 capability variant: {body:?}"
    );
    assert!(
        !body.contains("STARTTLS\r\n")
            && !body.contains("COMPRESS GZIP\r\n")
            && !body.contains("SASL PLAIN\r\n"),
        "Proxy CAPABILITIES should not leak backend-only extensions, got: {body:?}"
    );
    assert!(body.contains("VERSION 2\r\n"));
    let expect_reader = !matches!(routing_mode, RoutingMode::PerCommand);
    assert_eq!(body.contains("READER\r\n"), expect_reader, "{body:?}");
    assert_eq!(body.contains("OVER\r\n"), expect_over_hdr, "{body:?}");
    assert_eq!(body.contains("HDR\r\n"), expect_over_hdr, "{body:?}");
}

#[tokio::test]
async fn test_capabilities_before_auth_advertises_authinfo_not_backend_extensions() -> Result<()> {
    let mut client = RfcTestClient::spawn_with_auth(
        RoutingMode::PerCommand,
        "caps-backend",
        "alice",
        "wonderland",
        |_port| {
            MockNntpServer::new()
                .with_name("CapsBackend")
                .on_command("CAPABILITIES", BACKEND_CAPABILITIES)
        },
    )
    .await?;

    let body = capabilities_body(&client.expect_multiline("CAPABILITIES", "101").await?);
    assert_proxy_capabilities_are_synthetic(&body, RoutingMode::PerCommand, true, false);

    Ok(())
}

#[tokio::test]
async fn test_capabilities_after_auth_omits_authinfo() -> Result<()> {
    let mut client = RfcTestClient::spawn_with_auth(
        RoutingMode::Stateful,
        "caps-backend",
        "alice",
        "wonderland",
        |_port| {
            MockNntpServer::new()
                .with_name("CapsBackend")
                .on_command("CAPABILITIES", BACKEND_CAPABILITIES)
        },
    )
    .await?;

    client.authenticate("alice", "wonderland").await?;

    let body = capabilities_body(&client.expect_multiline("CAPABILITIES", "101").await?);
    assert_proxy_capabilities_are_synthetic(&body, RoutingMode::Stateful, false, false);

    Ok(())
}

#[tokio::test]
async fn test_capabilities_in_stateful_advertises_over_and_hdr_when_backend_supports_them()
-> Result<()> {
    const BACKEND_WITH_OVER_HDR: &str =
        "101 Backend capability list:\r\nVERSION 2\r\nSTARTTLS\r\nOVER\r\nHDR\r\n.\r\n";

    let mut client = RfcTestClient::spawn_with_auth(
        RoutingMode::Stateful,
        "caps-backend",
        "alice",
        "wonderland",
        |_port| {
            MockNntpServer::new()
                .with_name("CapsBackendWithOverHdr")
                .on_command("CAPABILITIES", BACKEND_WITH_OVER_HDR)
        },
    )
    .await?;

    let pre_body = capabilities_body(&client.expect_multiline("CAPABILITIES", "101").await?);
    assert_proxy_capabilities_are_synthetic(&pre_body, RoutingMode::Stateful, true, true);

    client.authenticate("alice", "wonderland").await?;

    let post_body = capabilities_body(&client.expect_multiline("CAPABILITIES", "101").await?);
    assert_proxy_capabilities_are_synthetic(&post_body, RoutingMode::Stateful, false, true);

    Ok(())
}
