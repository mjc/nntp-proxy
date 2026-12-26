//! Hybrid mode switching handler
//!
//! This module implements the transition from per-command routing to stateful
//! routing when a stateful command is encountered in hybrid mode.
//!
//! # Flow
//!
//! ```text
//! Per-Command Mode ──[stateful command]──> switch_to_stateful_mode()
//!                                                    │
//!                                          ┌─────────▼─────────┐
//!                                          │ 1. Acquire backend │
//!                                          │ 2. Send command    │
//!                                          │ 3. Hand off loop   │
//!                                          └─────────┬─────────┘
//!                                                    │
//!                                          run_stateful_proxy_loop()
//! ```

use crate::session::ClientSession;
use crate::types::TransferMetrics;
use anyhow::{Context, Result};
use tokio::io::AsyncWriteExt;
use tracing::info;

/// Error context for hybrid mode operations
mod error {
    pub const ROUTER_REQUIRED: &str = "Hybrid mode requires a router";
    pub const BACKEND_NOT_FOUND: &str = "Backend not found";
}

/// The dedicated backend resources held from hybrid handoff through loop exit.
///
/// Keeping the connection, selected backend, and pending-command accounting
/// together prevents a partial handoff from accidentally returning only part
/// of its resources to the pool.
struct StatefulBackendLease {
    connection: crate::pool::ConnectionGuard,
    backend_id: crate::types::BackendId,
    _pending_command: crate::router::CommandGuard,
}

impl StatefulBackendLease {
    const fn new(
        connection: crate::pool::ConnectionGuard,
        backend_id: crate::types::BackendId,
        pending_command: crate::router::CommandGuard,
    ) -> Self {
        Self {
            connection,
            backend_id,
            _pending_command: pending_command,
        }
    }

    fn connection_mut(&mut self) -> &mut crate::pool::ConnectionGuard {
        &mut self.connection
    }

    const fn backend_id(&self) -> crate::types::BackendId {
        self.backend_id
    }

    fn into_parts(
        self,
    ) -> (
        crate::pool::ConnectionGuard,
        crate::types::BackendId,
        crate::router::CommandGuard,
    ) {
        (self.connection, self.backend_id, self._pending_command)
    }
}

/// RAII guard for stateful session metrics
///
/// Automatically calls `stateful_session_ended()` on drop.
/// Follows the same pattern as `CommandGuard` from `src/router/mod.rs`.
struct StatefulSessionGuard<'a> {
    metrics: &'a crate::metrics::MetricsCollector,
}

impl<'a> StatefulSessionGuard<'a> {
    /// Start a stateful session (calls `stateful_session_started`)
    fn start(metrics: &'a crate::metrics::MetricsCollector) -> Self {
        metrics.stateful_session_started();
        Self { metrics }
    }
}

impl Drop for StatefulSessionGuard<'_> {
    fn drop(&mut self) {
        self.metrics.stateful_session_ended();
    }
}

impl ClientSession {
    /// Switch from per-command routing to stateful mode
    ///
    /// This is a one-way transition that:
    /// 1. Acquires a dedicated backend connection
    /// 2. Forwards the initial stateful command
    /// 3. Delegates to the stateful proxy loop for the remainder of the session
    ///
    /// # Arguments
    /// * `client_reader` - Buffered reader for client commands
    /// * `client_write` - Write half for sending responses to client
    /// * `initial_request` - The typed stateful request that triggered the switch
    /// * `client_to_backend_bytes` - Bytes already transferred client→backend
    /// * `backend_to_client_bytes` - Bytes already transferred backend→client
    ///
    /// # Errors
    /// Returns error if router unavailable, backend unreachable, or connection fails
    pub(super) async fn switch_to_stateful_mode<R, W>(
        &mut self,
        client_reader: crate::protocol::single_line::CommandReader<R>,
        mut client_write: W,
        initial_request: crate::command::StatefulHandoff,
        client_to_backend_bytes: u64,
        backend_to_client_bytes: u64,
    ) -> Result<TransferMetrics, crate::session::SessionError>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: super::stateful::StatefulClientWrite,
    {
        let mut backend = match self.acquire_stateful_backend().await {
            Ok(backend) => backend,
            Err(error) => {
                client_write
                    .write_all(crate::protocol::BACKEND_UNAVAILABLE)
                    .await
                    .map_err(crate::session::SessionError::from_client_io)?;
                client_write
                    .flush()
                    .await
                    .map_err(crate::session::SessionError::from_client_io)?;
                return Err(crate::session::SessionError::Backend(
                    error.context("Failed to acquire backend for stateful mode"),
                ));
            }
        };

        // Start stateful session metrics tracking
        let _session_guard = StatefulSessionGuard::start(&self.metrics);

        info!(
            client = %self.client_addr,
            backend = ?backend.backend_id(),
            "Switched to stateful mode"
        );

        // Forward the triggering request (response handled by proxy loop)
        let sent = initial_request
            .request()
            .send_to(&mut backend.connection_mut().writer())
            .await
            .context("Failed to send initial request to backend");
        if let Err(error) = sent {
            backend.connection.fail_backend();
            client_write
                .write_all(crate::protocol::BACKEND_UNAVAILABLE)
                .await
                .map_err(crate::session::SessionError::from_client_io)?;
            client_write
                .flush()
                .await
                .map_err(crate::session::SessionError::from_client_io)?;
            return Err(crate::session::SessionError::Backend(error));
        }

        // Carry forward already-accounted pre-handoff totals without masking
        // the newly sent handoff request from the stateful delta watermarks.
        let mut state = crate::session::state::SessionLoopState::from_initial_bytes(
            client_to_backend_bytes,
            backend_to_client_bytes,
            self.auth_handler.is_enabled(),
        );
        state.add_client_to_backend(initial_request.request().request_wire_len().get());
        state.mark_backend_request_sent(initial_request.request().kind());

        match self.mode_state.switch_to_stateful() {
            crate::session::ModeTransition::Switched => {}
            transition => {
                state.flush_byte_deltas_for_session(self, backend.backend_id());
                backend.connection.fail_client();
                return Err(crate::session::SessionError::Backend(anyhow::anyhow!(
                    "stateful handoff entered from invalid mode: {transition:?}"
                )));
            }
        }

        let (conn_guard, backend_id, _pending_command) = backend.into_parts();
        self.metrics.record_command(backend_id);
        self.record_user_command();

        // Delegate to stateful loop (handles all remaining commands + responses)
        self.run_stateful_proxy_loop_with_guard(
            client_reader,
            client_write,
            conn_guard,
            state,
            backend_id,
        )
        .await
        .map_err(super::stateful::StatefulLoopError::into_session_error)
    }

    /// Acquire a dedicated backend connection for stateful mode
    ///
    /// Routes the client across eligible backends (respecting tier order) until
    /// a pooled connection checkout succeeds or no eligible backend remains.
    /// Returns a lease owning the connection, backend ID, and `CommandGuard`
    /// that decrements `pending_count` on drop. Creating the guard immediately after
    /// routing ensures the count is decremented even if checkout fails.
    async fn acquire_stateful_backend(&self) -> Result<StatefulBackendLease> {
        let router = self
            .router
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!(error::ROUTER_REQUIRED))?;

        let mut unavailable = crate::router::SuppressedBackends::empty();
        let mut last_error = None;
        loop {
            let backend_id = match router.route(
                crate::router::RouteRequest::new(self.client_id).suppressing_backends(unavailable),
            ) {
                Ok(id) => id,
                Err(route_err) => return Err(last_error.unwrap_or(route_err)),
            };

            // Guard pending_count immediately — if checkout fails,
            // the guard drops and decrements automatically.
            let pending_guard = crate::router::BackendSelector::guard_for_routed_backend(
                router.clone(),
                backend_id,
            );

            let Some(provider) = router.backend_provider(backend_id) else {
                unavailable.suppress(backend_id);
                last_error = Some(anyhow::anyhow!(
                    "{}: {:?}",
                    error::BACKEND_NOT_FOUND,
                    backend_id
                ));
                continue;
            };

            let provider = provider.clone();
            match provider.checkout_connection_guard().await {
                Ok(conn_guard) => {
                    return Ok(StatefulBackendLease::new(
                        conn_guard.activate(),
                        backend_id,
                        pending_guard,
                    ));
                }
                Err(err) => {
                    tracing::warn!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        error = %err,
                        "Failed to get pooled connection for stateful handoff; trying next eligible backend"
                    );
                    unavailable.suppress(backend_id);
                    last_error = Some(err.into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::auth::AuthHandler;
    use crate::command::{AuthenticationAccess, CommandHandler};
    use crate::config::RoutingMode;
    use crate::metrics::MetricsCollector;
    use crate::pool::{BufferPool, DeadpoolConnectionProvider};
    use crate::protocol::RequestContext;
    use crate::router::BackendSelector;
    use crate::session::{ClientSession, SessionMode};
    use crate::types::{BufferSize, ClientAddress, ServerName};
    use proptest::prelude::*;
    use std::sync::Arc;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    fn handoff_fixture(
        case: usize,
        body_len: usize,
    ) -> (Vec<u8>, Vec<u8>, crate::command::StatefulHandoff) {
        let (request, response) =
            crate::session::multiline_framing::framing_pipeline_fixture(case, body_len);
        let parsed = RequestContext::parse(&request).expect("valid fixture request");
        let handoff = CommandHandler::prepare_stateful_handoff(
            parsed,
            AuthenticationAccess::Unrestricted,
            RoutingMode::Hybrid,
        )
        .expect("fixture request should trigger hybrid handoff");
        (request, response, handoff)
    }

    fn test_router(port: u16, max_connections: usize) -> Arc<BackendSelector> {
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(max_connections)
            .build()
            .unwrap();
        let mut router = BackendSelector::new();
        router.add_backend(
            ServerName::try_new("test-backend".to_owned()).unwrap(),
            provider,
            0,
        );
        Arc::new(router)
    }

    fn test_hybrid_session(router: Arc<BackendSelector>) -> ClientSession {
        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        ClientSession::new_with_router(
            ClientAddress::from(addr),
            BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
            router,
            RoutingMode::Hybrid,
            Arc::new(AuthHandler::new(None, None).unwrap()),
            MetricsCollector::new(1),
        )
    }

    #[test]
    fn test_error_messages_are_descriptive() {
        use super::error::*;
        assert!(ROUTER_REQUIRED.contains("router"));
        assert!(BACKEND_NOT_FOUND.contains("Backend"));
    }

    #[tokio::test]
    async fn hybrid_handoff_counts_triggering_command_once_in_session_backend_and_user_metrics() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend_listener.local_addr().unwrap().port();
        let backend = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = backend_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (read, mut write) = tokio::io::split(stream);
                    if write
                        .write_all(b"200 test backend ready\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let mut reader = BufReader::new(read);
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let reply: &[u8] = match line.as_slice() {
                                    b"MODE READER\r\n" => b"200 reader mode\r\n",
                                    b"COMPRESS DEFLATE\r\n" => b"500 compression unavailable\r\n",
                                    b"DATE\r\n" => b"111 20260520120000\r\n",
                                    b"GROUP alt.test\r\n" => b"211 10 1 10 alt.test\r\n",
                                    _ => b"500 unexpected\r\n",
                                };
                                if write.write_all(reply).await.is_err() {
                                    break;
                                }
                                let _ = write.flush().await;
                            }
                        }
                    }
                });
            }
        });

        let router = test_router(backend_port, 2);
        let mut session = test_hybrid_session(router);
        let client_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let client_connect = tokio::net::TcpStream::connect(client_addr);
        let server_accept = client_listener.accept();
        let (client_res, accept_res) = tokio::join!(client_connect, server_accept);
        let mut client_stream = client_res.unwrap();
        let (proxy_stream, _) = accept_res.unwrap();

        let metrics_collector = session.metrics.clone();
        let proxy_task =
            tokio::spawn(async move { session.handle_per_command_routing(proxy_stream).await });

        client_stream.write_all(b"DATE\r\n").await.unwrap();
        client_stream.flush().await.unwrap();
        let mut client_reader = BufReader::new(client_stream);
        let mut date_reply = String::new();
        client_reader.read_line(&mut date_reply).await.unwrap();
        assert_eq!(date_reply, "111 20260520120000\r\n");

        client_reader
            .get_mut()
            .write_all(b"GROUP alt.test\r\n")
            .await
            .unwrap();
        client_reader.get_mut().flush().await.unwrap();
        let mut group_reply = String::new();
        client_reader.read_line(&mut group_reply).await.unwrap();
        assert_eq!(group_reply, "211 10 1 10 alt.test\r\n");

        client_reader
            .get_mut()
            .write_all(b"QUIT\r\n")
            .await
            .unwrap();
        client_reader.get_mut().flush().await.unwrap();
        let mut quit_reply = Vec::new();
        client_reader
            .read_until(b'\n', &mut quit_reply)
            .await
            .unwrap();
        assert_eq!(quit_reply, crate::protocol::CONNECTION_CLOSING);
        let mut eof = [0u8; 1];
        assert_eq!(client_reader.read(&mut eof).await.unwrap(), 0);
        drop(client_reader);

        let transfer = proxy_task.await.unwrap().unwrap();
        backend.abort();

        let date_req_len = b"DATE\r\n".len() as u64;
        let group_req_len = b"GROUP alt.test\r\n".len() as u64;
        let quit_req_len = b"QUIT\r\n".len() as u64;
        let date_resp_len = b"111 20260520120000\r\n".len() as u64;
        let group_resp_len = b"211 10 1 10 alt.test\r\n".len() as u64;
        let quit_resp_len = crate::protocol::CONNECTION_CLOSING.len() as u64;

        assert_eq!(
            transfer.client_to_backend.as_u64(),
            date_req_len + group_req_len
        );
        assert_eq!(
            transfer.backend_to_client.as_u64(),
            date_resp_len + group_resp_len
        );

        let snapshot = metrics_collector.snapshot(None);
        assert_eq!(snapshot.backend_stats[0].total_commands.get(), 2);
        assert_eq!(
            snapshot.backend_stats[0].bytes_sent.as_u64(),
            date_req_len + group_req_len
        );
        assert_eq!(
            snapshot.backend_stats[0].bytes_received.as_u64(),
            date_resp_len + group_resp_len
        );

        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        assert_eq!(anon.total_commands.get(), 2);
        assert_eq!(
            anon.bytes_sent.as_u64(),
            date_req_len + group_req_len + quit_req_len
        );
        assert_eq!(
            anon.bytes_received.as_u64(),
            date_resp_len + group_resp_len + quit_resp_len
        );
    }

    #[tokio::test]
    async fn failed_hybrid_handoff_does_not_commit_stateful_mode() {
        let addr: std::net::SocketAddr = "127.0.0.1:119".parse().expect("valid client address");
        let mut session = ClientSession::new_with_router(
            ClientAddress::from(addr),
            BufferPool::new(BufferSize::try_new(1024).expect("valid buffer size"), 1),
            Arc::new(BackendSelector::new()),
            RoutingMode::Hybrid,
            Arc::new(AuthHandler::new(None, None).expect("valid auth handler")),
            MetricsCollector::new(1),
        );
        let request = RequestContext::parse(b"GROUP alt.test\r\n").expect("valid request");
        let stateful_request = CommandHandler::prepare_stateful_handoff(
            request,
            crate::command::AuthenticationAccess::Unrestricted,
            RoutingMode::Hybrid,
        )
        .expect("GROUP starts a hybrid stateful handoff");
        let (client_write, client_read) = tokio::io::duplex(64);

        let result = session
            .switch_to_stateful_mode(
                crate::protocol::single_line::CommandReader::new(BufReader::new(client_read)),
                client_write,
                stateful_request,
                0,
                0,
            )
            .await;

        assert!(result.is_err());
        assert_eq!(session.mode(), SessionMode::PerCommand);
    }

    proptest::proptest! {
        #![proptest_config(proptest::test_runner::Config::with_cases(32))]
        #[test]
        fn prop_hybrid_handoff_preserves_backpressured_multiline_and_local_order(
            first_body_len in 128usize..4096,
            second_case in 3usize..5,
            second_body_len in 0usize..2048,
            reader_capacity in prop_oneof![1usize..40, proptest::prelude::Just(511), proptest::prelude::Just(512)],
        ) {
            let (first_request, first_response, handoff) = handoff_fixture(4, first_body_len);
            let (second_request, second_response, _) = handoff_fixture(second_case, second_body_len);
            let backend_second_request = second_request.clone();
            let expected = [
                first_response.as_slice(),
                crate::protocol::COMMAND_SYNTAX_ERROR_RESPONSE,
                second_response.as_slice(),
            ].concat();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let port = listener.local_addr().unwrap().port();
                    let router = test_router(port, 1);
                    let mut session = test_hybrid_session(router);
                    let backend = tokio::spawn(async move {
                        let (stream, _) = listener.accept().await.unwrap();
                        let (read, mut write) = tokio::io::split(stream);
                        write.write_all(b"200 test backend ready\r\n").await.unwrap();
                        let mut reader = BufReader::new(read);
                        let mut command = Vec::new();
                        reader.read_until(b'\n', &mut command).await.unwrap();
                        assert_eq!(command, b"MODE READER\r\n");
                        write.write_all(b"200 reader mode\r\n").await.unwrap();
                        command.clear();
                        reader.read_until(b'\n', &mut command).await.unwrap();
                        assert_eq!(command, b"COMPRESS DEFLATE\r\n");
                        write.write_all(b"500 compression unavailable\r\n").await.unwrap();
                        command.clear();
                        reader.read_until(b'\n', &mut command).await.unwrap();
                        assert_eq!(command, first_request);
                        write.write_all(&first_response).await.unwrap();
                        write.flush().await.unwrap();
                        command.clear();
                        reader.read_until(b'\n', &mut command).await.unwrap();
                        assert_eq!(command, backend_second_request);
                        write.write_all(&second_response).await.unwrap();
                        write.flush().await.unwrap();
                    });

                    let (mut client, proxy_client) = tokio::io::duplex(64);
                    let (proxy_read, proxy_write) = tokio::io::split(proxy_client);
                    let proxy = tokio::spawn(async move {
                        session.switch_to_stateful_mode(
                            crate::protocol::single_line::CommandReader::new(BufReader::with_capacity(reader_capacity, proxy_read)),
                            proxy_write,
                            handoff,
                            0,
                            0,
                        ).await
                    });

                    let mut actual = vec![0; 8];
                    client.read_exact(&mut actual).await.unwrap();
                    client.write_all(b"\r\n").await.unwrap();
                    client.write_all(&second_request).await.unwrap();

                    let mut remainder = vec![0; expected.len() - actual.len()];
                    client.read_exact(&mut remainder).await.unwrap();
                    actual.extend_from_slice(&remainder);
                    assert_eq!(actual, expected);

                    drop(client);
                    proxy.await.unwrap().unwrap();
                    backend.await.unwrap();
                }).await.expect("hybrid handoff backpressure case stalled");
            });
        }
    }

    #[tokio::test]
    async fn delayed_reply_after_client_disconnect_does_not_reuse_one_slot_backend() {
        let (old_request, old_response, old_handoff) = handoff_fixture(4, 128);
        let (new_request, new_response, new_handoff) = handoff_fixture(4, 192);
        let expected_second_response = new_response.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted_by_server = Arc::clone(&accepted);
        let (first_seen_tx, first_seen_rx) = tokio::sync::oneshot::channel();
        let (release_old_tx, release_old_rx) = tokio::sync::oneshot::channel();
        let (old_attempted_tx, old_attempted_rx) = tokio::sync::oneshot::channel();
        let backend = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            accepted_by_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (first_read, mut first_write) = tokio::io::split(first);
            first_write
                .write_all(b"200 test backend ready\r\n")
                .await
                .unwrap();
            let mut first_reader = BufReader::new(first_read);
            let mut command = Vec::new();
            first_reader.read_until(b'\n', &mut command).await.unwrap();
            assert_eq!(command, b"MODE READER\r\n");
            first_write.write_all(b"200 reader mode\r\n").await.unwrap();
            command.clear();
            first_reader.read_until(b'\n', &mut command).await.unwrap();
            assert_eq!(command, b"COMPRESS DEFLATE\r\n");
            first_write
                .write_all(b"500 compression unavailable\r\n")
                .await
                .unwrap();
            command.clear();
            first_reader.read_until(b'\n', &mut command).await.unwrap();
            assert_eq!(command, old_request);
            let _ = first_seen_tx.send(());

            let _ = release_old_rx.await;
            let _ = first_write.write_all(&old_response).await;
            let _ = first_write.flush().await;
            let _ = old_attempted_tx.send(());

            command.clear();
            let count = match first_reader.read_until(b'\n', &mut command).await {
                Ok(count) => count,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    0
                }
                Err(error) => panic!("unexpected first backend read error: {error}"),
            };
            if count > 0 {
                first_write.write_all(&new_response).await.unwrap();
                first_write.flush().await.unwrap();
            } else {
                let (second, _) = listener.accept().await.unwrap();
                accepted_by_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (second_read, mut second_write) = tokio::io::split(second);
                second_write
                    .write_all(b"200 test backend ready\r\n")
                    .await
                    .unwrap();
                let mut second_reader = BufReader::new(second_read);
                command.clear();
                second_reader.read_until(b'\n', &mut command).await.unwrap();
                assert_eq!(command, b"MODE READER\r\n");
                second_write
                    .write_all(b"200 reader mode\r\n")
                    .await
                    .unwrap();
                command.clear();
                second_reader.read_until(b'\n', &mut command).await.unwrap();
                if command == b"COMPRESS DEFLATE\r\n" {
                    second_write
                        .write_all(b"500 compression unavailable\r\n")
                        .await
                        .unwrap();
                    command.clear();
                    second_reader.read_until(b'\n', &mut command).await.unwrap();
                }
                assert_eq!(command, new_request);
                second_write.write_all(&new_response).await.unwrap();
                second_write.flush().await.unwrap();
            }
        });

        let router = test_router(port, 1);
        let mut first_session = test_hybrid_session(Arc::clone(&router));
        let (client, proxy_client) = tokio::io::duplex(64);
        drop(client);
        let (proxy_read, proxy_write) = tokio::io::split(proxy_client);
        let first = tokio::spawn(async move {
            first_session
                .switch_to_stateful_mode(
                    crate::protocol::single_line::CommandReader::new(BufReader::new(proxy_read)),
                    proxy_write,
                    old_handoff,
                    0,
                    0,
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), first_seen_rx)
            .await
            .expect("first backend request was not received")
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), first)
            .await
            .expect("disconnected hybrid session did not retire")
            .unwrap()
            .unwrap();
        release_old_tx.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), old_attempted_rx)
            .await
            .expect("delayed old response was not attempted")
            .unwrap();

        let mut second_session = test_hybrid_session(router);
        let (mut client, proxy_client) = tokio::io::duplex(4096);
        let (proxy_read, proxy_write) = tokio::io::split(proxy_client);
        let second = tokio::spawn(async move {
            second_session
                .switch_to_stateful_mode(
                    crate::protocol::single_line::CommandReader::new(BufReader::new(proxy_read)),
                    proxy_write,
                    new_handoff,
                    0,
                    0,
                )
                .await
        });
        let mut actual = vec![0; expected_second_response.len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_exact(&mut actual),
        )
        .await
        .expect("second hybrid reply did not arrive")
        .unwrap();
        assert_eq!(actual, expected_second_response);
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 2);
        drop(client);
        tokio::time::timeout(std::time::Duration::from_secs(5), second)
            .await
            .expect("second hybrid session did not stop")
            .unwrap()
            .unwrap();
        backend.await.unwrap();
    }

    #[tokio::test]
    async fn pinned_hybrid_session_classifies_stateful_article_430_4xx_and_5xx_metrics() {
        let article_reply = b"220 1 <hybrid-art@example>\r\nSubject: h\r\n\r\nbody\r\n.\r\n";
        let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend_listener.local_addr().unwrap().port();
        let backend = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = backend_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (read, mut write) = tokio::io::split(stream);
                    if write
                        .write_all(b"200 test backend ready\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let mut reader = BufReader::new(read);
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let reply: &[u8] = match line.as_slice() {
                                    b"MODE READER\r\n" => b"200 reader mode\r\n",
                                    b"COMPRESS DEFLATE\r\n" => b"500 compression unavailable\r\n",
                                    b"DATE\r\n" => b"111 20260520120000\r\n",
                                    b"GROUP alt.test\r\n" => b"211 10 1 10 alt.test\r\n",
                                    b"ARTICLE 1\r\n" => article_reply,
                                    b"BODY <missing@example>\r\n" => b"430 no such article\r\n",
                                    b"GROUP alt.missing\r\n" => b"411 no such newsgroup\r\n",
                                    b"ARTICLE 999\r\n" => b"423 no such article number\r\n",
                                    b"BODY <boom@example>\r\n" => b"502 service unavailable\r\n",
                                    _ => b"500 unexpected\r\n",
                                };
                                if write.write_all(reply).await.is_err() {
                                    break;
                                }
                                let _ = write.flush().await;
                            }
                        }
                    }
                });
            }
        });

        let router = test_router(backend_port, 2);
        let mut session = test_hybrid_session(router);
        let metrics_collector = session.metrics.clone();

        let client_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let (client_res, accept_res) = tokio::join!(
            tokio::net::TcpStream::connect(client_addr),
            client_listener.accept()
        );
        let mut client_stream = client_res.unwrap();
        let (proxy_stream, _) = accept_res.unwrap();

        let proxy_task =
            tokio::spawn(async move { session.handle_per_command_routing(proxy_stream).await });

        let mut reader = crate::session::multiline_framing::TestResponseReader::new();
        let commands = [
            (&b"DATE\r\n"[..], crate::protocol::RequestKind::Date),
            (
                &b"GROUP alt.test\r\n"[..],
                crate::protocol::RequestKind::Group,
            ),
            (&b"ARTICLE 1\r\n"[..], crate::protocol::RequestKind::Article),
            (
                &b"BODY <missing@example>\r\n"[..],
                crate::protocol::RequestKind::Body,
            ),
            (
                &b"GROUP alt.missing\r\n"[..],
                crate::protocol::RequestKind::Group,
            ),
            (
                &b"ARTICLE 999\r\n"[..],
                crate::protocol::RequestKind::Article,
            ),
            (
                &b"BODY <boom@example>\r\n"[..],
                crate::protocol::RequestKind::Body,
            ),
            (&b"QUIT\r\n"[..], crate::protocol::RequestKind::Quit),
        ];
        for (cmd, kind) in commands {
            client_stream.write_all(cmd).await.unwrap();
            client_stream.flush().await.unwrap();
            let _ = reader
                .read_response(&mut client_stream, kind)
                .await
                .unwrap();
        }
        drop(client_stream);

        let _transfer = proxy_task.await.unwrap().unwrap();
        backend.abort();

        let stats = &metrics_collector.snapshot(None).backend_stats[0];
        assert_eq!(
            stats.total_commands.get(),
            7,
            "DATE + 6 forwarded stateful commands"
        );
        assert_eq!(stats.article_count.get(), 1, "ARTICLE 1 counted");
        assert_eq!(stats.article_bytes_total.get(), article_reply.len() as u64);
        assert_eq!(stats.errors_4xx.get(), 2, "430 + 411 counted; 423 excluded");
        assert_eq!(stats.errors_5xx.get(), 1, "502 counted");
        assert_eq!(stats.errors.get(), 3, "430 + 411 + 502 total errors");
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(24))]

        #[test]
        fn prop_hybrid_handoff_preserves_over_xover_hdr_and_listgroup_wire_bytes(
            cmds in proptest::collection::vec(
                (
                    0u8..4u8,
                    proptest::collection::vec(
                        prop_oneof![
                            Just("1\tSubject\tuser@example.com\tDate\t<m1@e>\t\t120\t4"),
                            Just("..2\t..DotSubject\tuser@example.com\tDate\t<m2@e>\t\t240\t8"),
                            Just("3\t\t\t\t<m3@e>\t\t0\t0"),
                            Just(".."),
                        ],
                        0..=5,
                    ),
                ),
                1..=5,
            ),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let mut scripted_requests: Vec<(Vec<u8>, crate::protocol::RequestKind, Vec<u8>)> =
                    Vec::with_capacity(cmds.len());
                for (idx, (op, rows)) in cmds.into_iter().enumerate() {
                    let (cmd_bytes, kind, status_line): (Vec<u8>, crate::protocol::RequestKind, &[u8]) =
                        match op {
                            0 => (
                                format!("OVER {}-{}\r\n", idx + 1, idx + 5).into_bytes(),
                                crate::protocol::RequestKind::Over,
                                b"224 Overview information follows\r\n",
                            ),
                            1 => (
                                format!("XOVER {}-{}\r\n", idx + 1, idx + 5).into_bytes(),
                                crate::protocol::RequestKind::Xover,
                                b"224 Overview information follows\r\n",
                            ),
                            2 => (
                                format!("HDR Subject {}-{}\r\n", idx + 1, idx + 5).into_bytes(),
                                crate::protocol::RequestKind::Hdr,
                                b"225 Headers follow\r\n",
                            ),
                            _ => (
                                format!("LISTGROUP alt.test.{idx}\r\n").into_bytes(),
                                crate::protocol::RequestKind::ListGroup,
                                b"211 3 1 3 alt.test list follows\r\n",
                            ),
                        };
                    let mut reply = Vec::from(status_line);
                    for row in rows {
                        reply.extend_from_slice(row.as_bytes());
                        reply.extend_from_slice(b"\r\n");
                    }
                    reply.extend_from_slice(b".\r\n");
                    scripted_requests.push((cmd_bytes, kind, reply));
                }

                let server_script: Arc<Vec<(Vec<u8>, Vec<u8>)>> = Arc::new(
                    scripted_requests
                        .iter()
                        .map(|(cmd, _, reply)| (cmd.clone(), reply.clone()))
                        .collect(),
                );
                let server_script_clone = Arc::clone(&server_script);

                let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let backend_port = backend_listener.local_addr().unwrap().port();
                let backend = tokio::spawn(async move {
                    loop {
                        let Ok((stream, _)) = backend_listener.accept().await else {
                            break;
                        };
                        let script = Arc::clone(&server_script_clone);
                        tokio::spawn(async move {
                            let (read, mut write) = tokio::io::split(stream);
                            if write
                                .write_all(b"200 test backend ready\r\n")
                                .await
                                .is_err()
                            {
                                return;
                            }
                            let mut reader = BufReader::new(read);
                            let mut line = Vec::new();
                            loop {
                                line.clear();
                                match reader.read_until(b'\n', &mut line).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {
                                        let reply: &[u8] = match line.as_slice() {
                                            b"MODE READER\r\n" => b"200 reader mode\r\n",
                                            b"COMPRESS DEFLATE\r\n" => {
                                                b"500 compression unavailable\r\n"
                                            }
                                            b"GROUP alt.test\r\n" => b"211 10 1 10 alt.test\r\n",
                                            other => script
                                                .iter()
                                                .find(|(cmd, _)| cmd.as_slice() == other)
                                                .map_or(&b"500 unexpected\r\n"[..], |(_, rep)| {
                                                    rep.as_slice()
                                                }),
                                        };
                                        if write.write_all(reply).await.is_err() {
                                            break;
                                        }
                                        let _ = write.flush().await;
                                    }
                                }
                            }
                        });
                    }
                });

                let router = test_router(backend_port, 2);
                let mut session = test_hybrid_session(router);
                let metrics_collector = session.metrics.clone();

                let client_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let client_addr = client_listener.local_addr().unwrap();
                let (client_res, accept_res) = tokio::join!(
                    tokio::net::TcpStream::connect(client_addr),
                    client_listener.accept()
                );
                let mut client_stream = client_res.unwrap();
                let (proxy_stream, _) = accept_res.unwrap();

                let proxy_task = tokio::spawn(async move {
                    session.handle_per_command_routing(proxy_stream).await
                });

                let mut reader = crate::session::multiline_framing::TestResponseReader::new();
                let group_cmd = b"GROUP alt.test\r\n";
                let group_expected = b"211 10 1 10 alt.test\r\n";
                client_stream.write_all(group_cmd).await.unwrap();
                client_stream.flush().await.unwrap();
                let group_got = reader
                    .read_response(&mut client_stream, crate::protocol::RequestKind::Group)
                    .await
                    .unwrap();
                assert_eq!(group_got.as_bytes(), group_expected);

                let mut expected_c2b = group_cmd.len() as u64;
                let mut expected_b2c = group_expected.len() as u64;
                for (cmd, kind, expected_reply) in &scripted_requests {
                    client_stream.write_all(cmd).await.unwrap();
                    client_stream.flush().await.unwrap();
                    let got = reader
                        .read_response(&mut client_stream, *kind)
                        .await
                        .unwrap();
                    assert_eq!(got.as_bytes(), expected_reply.as_slice());
                    expected_c2b += cmd.len() as u64;
                    expected_b2c += expected_reply.len() as u64;
                }

                client_stream.write_all(b"QUIT\r\n").await.unwrap();
                client_stream.flush().await.unwrap();
                let _ = reader
                    .read_response(&mut client_stream, crate::protocol::RequestKind::Quit)
                    .await
                    .unwrap();
                drop(client_stream);

                let transfer = proxy_task.await.unwrap().unwrap();
                backend.abort();

                assert_eq!(transfer.client_to_backend.as_u64(), expected_c2b);
                assert_eq!(transfer.backend_to_client.as_u64(), expected_b2c);
                let stats = &metrics_collector.snapshot(None).backend_stats[0];
                assert_eq!(
                    stats.total_commands.get(),
                    1 + scripted_requests.len() as u64
                );
                assert_eq!(
                    stats.article_count.get(),
                    0,
                    "GROUP/OVER/XOVER/HDR/LISTGROUP must never be counted as articles"
                );
                assert_eq!(stats.article_bytes_total.get(), 0);
                assert_eq!(stats.errors.get(), 0);
            });
        }

        #[test]
        fn prop_failed_hybrid_handoff_preserves_per_command_mode_and_accounting(
            cmd_idx in 0usize..5usize,
            pre_c2b in 0u64..100_000u64,
            pre_b2c in 0u64..100_000u64,
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                // Allocate an unused local port so backend connection acquisition fails cleanly.
                let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let closed_port = closed_listener.local_addr().unwrap().port();
                drop(closed_listener);

                let trigger_cmd: &[u8] = match cmd_idx {
                    0 => b"GROUP alt.test\r\n",
                    1 => b"LISTGROUP alt.test\r\n",
                    2 => b"OVER 1-10\r\n",
                    3 => b"XOVER 1-10\r\n",
                    _ => b"HDR Subject 1-10\r\n",
                };
                let parsed = RequestContext::parse(trigger_cmd).expect("valid stateful request");
                let handoff = CommandHandler::prepare_stateful_handoff(
                    parsed,
                    AuthenticationAccess::Unrestricted,
                    RoutingMode::Hybrid,
                )
                .expect("stateful command must prepare hybrid handoff");

                let router = test_router(closed_port, 1);
                let mut session = test_hybrid_session(Arc::clone(&router));
                let metrics_collector = session.metrics.clone();

                let (mut client, proxy_client) = tokio::io::duplex(1024);
                let (proxy_read, proxy_write) = tokio::io::split(proxy_client);
                let res = session
                    .switch_to_stateful_mode(
                        crate::protocol::single_line::CommandReader::new(BufReader::new(proxy_read)),
                        proxy_write,
                        handoff,
                        pre_c2b,
                        pre_b2c,
                    )
                    .await;

                assert!(
                    res.is_err(),
                    "unreachable backend must fail hybrid handoff"
                );
                assert_eq!(
                    session.mode_state.mode(),
                    SessionMode::PerCommand,
                    "failed hybrid handoff must not transition session mode to Stateful"
                );
                assert_eq!(session.mode_state.routing_mode(), RoutingMode::Hybrid);
                let mut received = [0; crate::protocol::BACKEND_UNAVAILABLE.len()];
                client.read_exact(&mut received).await.unwrap();
                assert_eq!(&received, crate::protocol::BACKEND_UNAVAILABLE);
                assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);

                let snap = metrics_collector.snapshot(None);
                assert_eq!(
                    snap.stateful_sessions,
                    crate::metrics::StatefulSessions::ZERO,
                    "failed handoff must not leak active stateful session count"
                );
                assert_eq!(
                    snap.backend_stats[0].total_commands.get(),
                    0,
                    "failed handoff must not charge a command to the backend"
                );
            });
        }
    }

    #[tokio::test]
    async fn acquire_stateful_backend_retries_next_eligible_backend_on_checkout_failure() {
        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead_listener.local_addr().unwrap().port();
        drop(dead_listener);

        let live_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_port = live_listener.local_addr().unwrap().port();
        let live_task = tokio::spawn(async move {
            let (mut stream, _) = live_listener.accept().await.unwrap();
            stream.write_all(b"200 live ready\r\n").await.unwrap();
            let mut buf = [0u8; 256];
            while let Ok(n) = stream.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if stream.write_all(b"200 OK\r\n").await.is_err() {
                    break;
                }
            }
        });

        let dead_provider = DeadpoolConnectionProvider::builder("127.0.0.1", dead_port)
            .max_connections(1)
            .build()
            .unwrap();
        let live_provider = DeadpoolConnectionProvider::builder("127.0.0.1", live_port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut router = BackendSelector::new();
        router.add_backend(
            ServerName::try_new("dead-tier0".to_owned()).unwrap(),
            dead_provider,
            0,
        );
        router.add_backend(
            ServerName::try_new("live-tier1".to_owned()).unwrap(),
            live_provider,
            1,
        );
        let session = test_hybrid_session(Arc::new(router));

        let lease = session
            .acquire_stateful_backend()
            .await
            .expect("should fall back to healthy tier-1 backend after tier-0 checkout fails");
        assert_eq!(lease.backend_id(), crate::types::BackendId::from_index(1));
        lease.connection.fail_client();
        live_task.abort();
    }
}
