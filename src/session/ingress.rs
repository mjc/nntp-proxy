//! Consume the client socket at session entry. Routing handlers receive only
//! framed commands and output capabilities.
use super::{ClientSession, SessionError};
use crate::constants::buffer::READER_CAPACITY;
use crate::protocol::single_line::CommandReader;
use crate::types::TransferMetrics;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tracing::{debug, error};

impl ClientSession {
    /// Handle stateful session - acquire backend and proxy bidirectionally
    ///
    /// # Errors
    /// Returns an error if the proxy cannot acquire a backend connection, send an
    /// initial backend-unavailable response, or proxy bytes in either direction.
    pub async fn handle_stateful_session(
        &self,
        mut client_stream: TcpStream,
        backend_id: crate::types::BackendId,
        provider: &crate::pool::DeadpoolConnectionProvider,
        server_name: &str,
    ) -> Result<TransferMetrics, crate::session::SessionError> {
        use crate::protocol::BACKEND_UNAVAILABLE;

        // Acquire backend connection
        let conn_guard = match provider.checkout_connection_guard().await {
            Ok(conn_guard) => {
                debug!(server = server_name, "Got pooled connection");
                conn_guard.activate()
            }
            Err(e) => {
                error!(server = server_name, client = %self.client_addr, error = %e, "Failed to get pooled connection");
                client_stream
                    .write_all(BACKEND_UNAVAILABLE)
                    .await
                    .map_err(crate::session::SessionError::from_client_io)?;
                return Err(crate::session::SessionError::Backend(anyhow::anyhow!(
                    "Failed to get pooled connection for '{server_name}': {e}"
                )));
            }
        };

        self.handle_stateful_session_with_guard(client_stream, backend_id, conn_guard)
            .await
    }

    /// Handle stateful session using an already checked-out backend connection.
    ///
    /// # Errors
    /// Returns an error if sending the proxy greeting or proxying bytes in
    /// either direction fails.
    pub async fn handle_stateful_session_with_guard(
        &self,
        mut client_stream: TcpStream,
        backend_id: crate::types::BackendId,
        conn_guard: crate::pool::ConnectionGuard,
    ) -> Result<TransferMetrics, crate::session::SessionError> {
        crate::protocol::send_proxy_greeting(&mut client_stream, self.client_addr)
            .await
            .map_err(crate::session::SessionError::from_client_error)?;
        let (client_read, client_write) = client_stream.split();
        let client_reader =
            CommandReader::new(BufReader::with_capacity(READER_CAPACITY, client_read));
        let state = crate::session::state::SessionLoopState::new(self.auth_handler.is_enabled());

        self.run_stateful_proxy_loop_with_guard(
            client_reader,
            super::shared_client_writer::ClientOutput::borrowed(client_write),
            conn_guard,
            state,
            backend_id,
        )
        .await
        .map_err(|err| err.into_session_error())
    }

    /// Handle a client connection with per-command routing.
    ///
    /// Each command is routed independently to potentially different backends.
    ///
    /// # Errors
    /// Returns an error if the router is unavailable, a client write fails, or
    /// switching into stateful mode fails.
    pub async fn handle_per_command_routing(
        &mut self,
        client_stream: TcpStream,
    ) -> Result<TransferMetrics, SessionError> {
        let Some(router) = self.router.clone() else {
            return Err(SessionError::Backend(anyhow::anyhow!(
                "Per-command routing mode requires a router"
            )));
        };

        let (client_read, client_write) = client_stream.into_split();
        self.run_per_command_loop(
            &router,
            CommandReader::new(BufReader::with_capacity(READER_CAPACITY, client_read)),
            crate::session::ClientWriter::new(client_write),
        )
        .await
    }
}
