//! RFC 3977 discovery command tests (`NEWGROUPS`, `NEWNEWS`).
//!
//! These commands are stateless and return multiline responses that should work
//! without switching the client into stateful reader mode.

use anyhow::Result;

use crate::test_helpers::{MockNntpServer, RfcTestClient};
use nntp_proxy::RoutingMode;

fn discovery_backend(_port: u16) -> MockNntpServer {
    MockNntpServer::new()
        .with_name("DiscoveryBackend")
        .on_command("MODE READER", "200 Reader mode acknowledged\r\n")
        .on_command(
            "NEWGROUPS",
            "231 List of new newsgroups follows\r\nalt.new 0000000002 0000000001 y\r\n.\r\n",
        )
        .on_command(
            "NEWNEWS",
            "230 List of new articles follows\r\n<new-1@example.com>\r\n.\r\n",
        )
        .on_command("DATE", "111 20260505161700\r\n")
}

#[tokio::test]
async fn test_newgroups_returns_multiline_and_session_continues_in_per_command() -> Result<()> {
    let mut client = RfcTestClient::spawn(
        RoutingMode::PerCommand,
        "discovery-backend",
        discovery_backend,
    )
    .await?;

    let lines = client
        .expect_multiline("NEWGROUPS 20260505 000000 GMT", "231")
        .await?;
    assert_eq!(
        lines,
        vec!["alt.new 0000000002 0000000001 y\r\n".to_string()]
    );

    client.expect_status("DATE", "111").await?;

    Ok(())
}

#[tokio::test]
async fn test_newnews_returns_multiline_in_hybrid_without_stateful_switch() -> Result<()> {
    let mut client =
        RfcTestClient::spawn(RoutingMode::Hybrid, "discovery-backend", discovery_backend).await?;

    let lines = client
        .expect_multiline("NEWNEWS * 20260505 000000 GMT", "230")
        .await?;
    assert_eq!(lines, vec!["<new-1@example.com>\r\n".to_string()]);

    client.expect_status("DATE", "111").await?;

    Ok(())
}

#[tokio::test]
async fn mode_reader_closes_when_reader_service_is_unavailable() -> Result<()> {
    let mut client = RfcTestClient::spawn(
        RoutingMode::PerCommand,
        "discovery-backend",
        discovery_backend,
    )
    .await?;
    client.expect_status("MODE READER", "502").await?;
    expect_eof(&mut client).await
}

async fn expect_eof(client: &mut RfcTestClient) -> Result<()> {
    use tokio::io::AsyncReadExt;
    let received = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.stream_mut().read(&mut [0; 1]),
    )
    .await??;
    assert_eq!(received, 0);
    Ok(())
}

#[tokio::test]
async fn reader_mode_is_local_before_authentication_and_terminal_afterwards() -> Result<()> {
    for mode in [RoutingMode::Hybrid, RoutingMode::Stateful] {
        let mut client =
            RfcTestClient::spawn_with_auth(mode, "reader", "alice", "secret", discovery_backend)
                .await?;
        client.expect_status("MODE READER", "201").await?;
        client.expect_status("AUTHINFO USER alice", "381").await?;
        client.expect_status("AUTHINFO PASS secret", "281").await?;
        client.expect_status("MODE READER", "502").await?;
        expect_eof(&mut client).await?;
    }
    Ok(())
}

#[tokio::test]
async fn stateless_commands_do_not_inherit_a_cached_article_miss() -> Result<()> {
    for mode in [RoutingMode::PerCommand, RoutingMode::Hybrid] {
        let mut client = RfcTestClient::spawn(mode, "reader-backend", |_| {
            MockNntpServer::new()
                .on_command("ARTICLE", "430 No such article\r\n")
                .on_command("DATE", "501 DATE takes no arguments\r\n")
                .on_command("LIST", "501 Invalid list keyword\r\n")
                .on_command("HELP", "501 HELP takes no arguments\r\n")
        })
        .await?;
        client
            .expect_status("ARTICLE <missing@test>", "430")
            .await?;
        for verb in ["DATE", "LIST", "HELP"] {
            client
                .expect_status(&format!("{verb} <missing@test>"), "501")
                .await?;
        }
    }
    Ok(())
}
