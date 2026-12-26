//! Stateful 1:1 routing mode handler
//!
//! Bidirectional proxy: each client gets a dedicated backend connection.

use crate::command::{AuthenticationAccess, CommandHandler, CommandPlan, RejectResponse};
#[cfg(test)]
use crate::io_util::write_all_vectored;
use crate::pool::StatefulExitDisposition;
use crate::protocol::{RequestContext, RequestKind, RequestRouteClass};
use crate::session::state::StatefulReadMode;
use crate::session::{ClientSession, common};
use crate::types::TransferMetrics;
use anyhow::Result;
use smallvec::SmallVec;
use std::collections::VecDeque;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tracing::{debug, error, warn};

use crate::constants::buffer::READER_CAPACITY;

const MAX_UPSTREAM_PIPELINE_DEPTH: usize = 16;

pub(in crate::session) trait StatefulClientWrite:
    tokio::io::AsyncWrite + Unpin
{
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&TcpStream> {
        None
    }
}

impl StatefulClientWrite for tokio::net::tcp::WriteHalf<'_> {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&TcpStream> {
        Some(self.as_ref())
    }
}

impl StatefulClientWrite for tokio::net::tcp::OwnedWriteHalf {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&TcpStream> {
        Some(self.as_ref())
    }
}

impl StatefulClientWrite for TcpStream {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&TcpStream> {
        Some(self)
    }
}

impl<T: tokio::io::AsyncWrite> StatefulClientWrite for tokio::io::WriteHalf<T> {}
impl StatefulClientWrite for tokio::io::DuplexStream {}
impl StatefulClientWrite for Vec<u8> {}

trait StatefulBackendRead: tokio::io::AsyncRead + Unpin {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&TcpStream> {
        None
    }
}

impl StatefulBackendRead for tokio::net::tcp::ReadHalf<'_> {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&TcpStream> {
        Some(self.as_ref())
    }
}

impl StatefulBackendRead for tokio::net::tcp::OwnedReadHalf {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&TcpStream> {
        Some(self.as_ref())
    }
}

impl StatefulBackendRead for TcpStream {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<&TcpStream> {
        Some(self)
    }
}

impl<T: tokio::io::AsyncRead> StatefulBackendRead for tokio::io::ReadHalf<T> {}

enum BackendSelectReady {
    #[cfg(target_os = "linux")]
    Spliced(std::io::Result<()>),
    Buffered(Result<Option<(crate::pool::PooledBuffer, usize)>>),
}

#[derive(Debug)]
pub(in crate::session) struct StatefulLoopError {
    source: anyhow::Error,
    disposition: StatefulExitDisposition,
}

impl StatefulLoopError {
    fn client(source: anyhow::Error) -> Self {
        Self {
            source,
            disposition: StatefulExitDisposition::RetireClient,
        }
    }

    fn backend(source: anyhow::Error) -> Self {
        Self {
            source,
            disposition: StatefulExitDisposition::RetireBackend,
        }
    }

    pub(in crate::session) const fn disposition(&self) -> StatefulExitDisposition {
        self.disposition
    }

    pub(in crate::session) fn into_session_error(self) -> crate::session::SessionError {
        match self.disposition {
            StatefulExitDisposition::RetireClient => {
                crate::session::SessionError::from_client_error(self.source)
            }
            StatefulExitDisposition::RetireBackend => {
                crate::session::SessionError::from_backend_error(self.source)
            }
        }
    }
}

impl std::fmt::Display for StatefulLoopError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.source.fmt(formatter)
    }
}

impl std::error::Error for StatefulLoopError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.source()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitState {
    Active,
    Requested,
}

/// Remaining backend status-line wait budget for the front in-flight stateful reply.
///
/// Only time spent awaiting backend bytes counts against this budget; idle
/// sessions, multiline body transfers, and downstream client write backpressure
/// never consume it.
#[derive(Debug, Default)]
struct StatefulStatusBudget {
    active: Option<(u64, std::time::Duration)>,
}

impl StatefulStatusBudget {
    fn sync_after_progress(&mut self, awaiting_reply_id: Option<u64>) {
        match (self.active, awaiting_reply_id) {
            (Some((active_id, _)), Some(current_id)) if active_id == current_id => {}
            _ => self.active = None,
        }
    }

    fn deadline_for(
        &mut self,
        awaiting_reply_id: Option<u64>,
    ) -> Option<(u64, tokio::time::Instant, std::time::Duration)> {
        let reply_id = awaiting_reply_id?;
        let remaining = match self.active {
            Some((active_id, rem)) if active_id == reply_id => rem,
            _ => {
                let full = crate::constants::timeout::BACKEND_READ;
                self.active = Some((reply_id, full));
                full
            }
        };
        Some((reply_id, tokio::time::Instant::now() + remaining, remaining))
    }

    fn record_wait_elapsed(&mut self, reply_id: u64, elapsed: std::time::Duration) {
        if let Some((active_id, remaining)) = &mut self.active
            && *active_id == reply_id
        {
            *remaining = remaining.saturating_sub(elapsed);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatefulSessionExit {
    ClientDisconnected,
    ClientReadError,
    ClientRequestedQuit,
    BackendDisconnected,
    BackendReadError,
}

impl StatefulSessionExit {
    const fn disposition(self) -> StatefulExitDisposition {
        match self {
            Self::ClientDisconnected | Self::ClientReadError | Self::ClientRequestedQuit => {
                StatefulExitDisposition::RetireClient
            }
            Self::BackendDisconnected | Self::BackendReadError => {
                StatefulExitDisposition::RetireBackend
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineAccumulation {
    Buffering { len: usize },
    DrainingOversized { len: usize },
}

#[allow(clippy::large_enum_variant)] // Avoid boxing RequestContext on the per-command path.
enum StatefulClientLine {
    Eof,
    Oversized { wire_len: usize },
    Invalid { wire_len: usize },
    Ready(RequestContext),
}

/// Client read buffer paired with any pipelined bytes drained while waiting on reclaim.
struct BufferedClientStream<R> {
    reader: BufReader<R>,
    reclaim_readahead: VecDeque<u8>,
}

impl<R: tokio::io::AsyncRead> BufferedClientStream<R> {
    const fn new(reader: BufReader<R>) -> Self {
        Self {
            reader,
            reclaim_readahead: VecDeque::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.reclaim_readahead.is_empty() && self.reader.buffer().is_empty()
    }

    fn has_buffered_newline(&self) -> bool {
        (!self.reclaim_readahead.is_empty() && self.reclaim_readahead.contains(&b'\n'))
            || memchr::memchr(b'\n', self.reader.buffer()).is_some()
    }
}

impl<R: tokio::io::AsyncRead + Unpin> BufferedClientStream<R> {
    fn flush_reader_into_readahead(&mut self) {
        let buffered = self.reader.buffer();
        if !buffered.is_empty() {
            self.reclaim_readahead.extend(buffered);
            let consumed = buffered.len();
            self.reader.consume(consumed);
        }
    }
}

#[derive(Debug)]
struct StatefulCommandReader {
    line_buf: [u8; crate::protocol::MAX_COMMAND_LINE_OCTETS],
    accumulation: LineAccumulation,
}

impl StatefulCommandReader {
    const fn new() -> Self {
        Self {
            line_buf: [0; crate::protocol::MAX_COMMAND_LINE_OCTETS],
            accumulation: LineAccumulation::Buffering { len: 0 },
        }
    }

    const fn has_pending_input(&self) -> bool {
        !matches!(self.accumulation, LineAccumulation::Buffering { len: 0 })
    }

    fn parse_buffered_line(&mut self, len: usize) -> StatefulClientLine {
        self.accumulation = LineAccumulation::Buffering { len: 0 };
        match RequestContext::parse_wire(&self.line_buf[..len]) {
            Some(request) => StatefulClientLine::Ready(request),
            None => StatefulClientLine::Invalid { wire_len: len },
        }
    }

    fn consume_chunk(&mut self, available: &[u8]) -> (usize, Option<StatefulClientLine>) {
        let newline = memchr::memchr(b'\n', available);
        let take = newline.map_or(available.len(), |pos| pos + 1);

        match &mut self.accumulation {
            LineAccumulation::DrainingOversized { len } => {
                let wire_len = len.saturating_add(take);
                if newline.is_some() {
                    self.accumulation = LineAccumulation::Buffering { len: 0 };
                    (take, Some(StatefulClientLine::Oversized { wire_len }))
                } else {
                    *len = wire_len;
                    (take, None)
                }
            }
            LineAccumulation::Buffering { len } => {
                let total_len = *len + take;
                if total_len > crate::protocol::MAX_COMMAND_LINE_OCTETS {
                    if newline.is_some() {
                        self.accumulation = LineAccumulation::Buffering { len: 0 };
                        (
                            take,
                            Some(StatefulClientLine::Oversized {
                                wire_len: total_len,
                            }),
                        )
                    } else {
                        self.accumulation = LineAccumulation::DrainingOversized { len: total_len };
                        (take, None)
                    }
                } else {
                    self.line_buf[*len..total_len].copy_from_slice(&available[..take]);
                    *len = total_len;
                    if newline.is_some() {
                        let line_len = *len;
                        (take, Some(self.parse_buffered_line(line_len)))
                    } else {
                        (take, None)
                    }
                }
            }
        }
    }

    async fn read_next<R>(
        &mut self,
        stream: &mut BufferedClientStream<R>,
    ) -> std::io::Result<StatefulClientLine>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        loop {
            if !stream.reclaim_readahead.is_empty() {
                let (first, second) = stream.reclaim_readahead.as_slices();
                let available = if first.is_empty() { second } else { first };
                let (consumed, line) = self.consume_chunk(available);
                stream.reclaim_readahead.drain(..consumed);
                if let Some(line) = line {
                    return Ok(line);
                }
                continue;
            }

            let available = stream.reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(match self.accumulation {
                    LineAccumulation::DrainingOversized { len } => {
                        self.accumulation = LineAccumulation::Buffering { len: 0 };
                        StatefulClientLine::Oversized { wire_len: len }
                    }
                    LineAccumulation::Buffering { .. } => {
                        self.accumulation = LineAccumulation::Buffering { len: 0 };
                        StatefulClientLine::Eof
                    }
                });
            }

            let (consumed, line) = self.consume_chunk(available);
            stream.reader.consume(consumed);
            if let Some(line) = line {
                return Ok(line);
            }
        }
    }
}

enum AuthenticatedStatefulAction<'a> {
    Forward,
    InterceptAuth(crate::command::AuthAction<'a>),
    Local(LocalStatefulAction),
    Quit,
}

enum LocalStatefulAction {
    InterceptCapabilities,
    Reject(RejectResponse),
}

impl LocalStatefulAction {
    fn response_bytes(self) -> &'static [u8] {
        match self {
            Self::InterceptCapabilities => {
                crate::session::backend::capabilities_without_authinfo_response()
            }
            Self::Reject(response) => response.as_bytes(),
        }
    }
}

fn classify_authenticated_stateful_action(
    request: &RequestContext,
    auth_access: AuthenticationAccess,
) -> AuthenticatedStatefulAction<'_> {
    if request.kind() == RequestKind::Quit && request.args().is_empty() {
        return AuthenticatedStatefulAction::Quit;
    }
    match CommandHandler::classify_request(
        request,
        auth_access,
        crate::config::RoutingMode::Stateful,
    ) {
        CommandPlan::InterceptAuth(auth_action) => {
            AuthenticatedStatefulAction::InterceptAuth(auth_action)
        }
        CommandPlan::InterceptCapabilities => {
            AuthenticatedStatefulAction::Local(LocalStatefulAction::InterceptCapabilities)
        }
        CommandPlan::Reject(response)
            if matches!(
                request.kind(),
                RequestKind::Mode | RequestKind::Quit | RequestKind::Capabilities
            ) || request.route_class() == RequestRouteClass::Reject =>
        {
            AuthenticatedStatefulAction::Local(LocalStatefulAction::Reject(response))
        }
        _ => AuthenticatedStatefulAction::Forward,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalReplyDelivery {
    WrittenAndFlushed,
    Deferred,
}

#[allow(clippy::large_enum_variant)]
enum NextStatefulCommand {
    Forward(RequestContext),
    ProbeCapabilities {
        auth_enabled: bool,
        request_wire_len: u64,
    },
    Handled,
    Quit,
    Exit(StatefulSessionExit),
}

#[allow(clippy::large_enum_variant)]
enum ParkedWaitOutcome {
    Forward(RequestContext),
    Exit(StatefulSessionExit),
}

enum ActiveBurstExit {
    Idle,
    SessionExit(StatefulSessionExit),
}

enum IdleParking<'a> {
    Disabled,
    Enabled {
        loans: &'a crate::pool::StatefulLoanRegistry,
        provider: &'a crate::pool::DeadpoolConnectionProvider,
    },
}

struct StatefulLoopContext<R, W> {
    client_stream: BufferedClientStream<R>,
    client_write: W,
    command_reader: StatefulCommandReader,
    backend_write_buf: Vec<u8>,
    state: crate::session::state::SessionLoopState,
    backend_id: crate::types::BackendId,
    quit_state: QuitState,
    transfer_mode: super::PassthroughTransferMode,
    current_reply_bytes: u64,
}

impl<R: tokio::io::AsyncRead, W> StatefulLoopContext<R, W> {
    fn is_idle_for_parking(&self) -> bool {
        self.quit_state == QuitState::Active
            && self.backend_write_buf.is_empty()
            && !self.state.has_pending_backend_replies()
            && !self.state.has_deferred_replies()
            && !self.state.has_malformed_backend_replies()
            && self.client_stream.is_empty()
            && !self.command_reader.has_pending_input()
    }

    fn has_buffered_newline(&self) -> bool {
        self.client_stream.has_buffered_newline()
    }

    fn is_quit_drained(&self) -> bool {
        self.quit_state == QuitState::Requested
            && !self.state.has_pending_backend_replies()
            && !self.state.has_deferred_replies()
    }
}

impl ClientSession {
    fn maybe_flush_stateful_metrics(
        &self,
        state: &mut crate::session::state::SessionLoopState,
        backend_id: crate::types::BackendId,
    ) {
        if state.check_and_maybe_flush_metrics() {
            state.flush_byte_deltas_for_session(self, backend_id);
        }
    }

    async fn handle_stateful_capabilities_request<W>(
        &self,
        request: &RequestContext,
        auth_enabled: bool,
        client_write: &mut W,
        state: &mut crate::session::state::SessionLoopState,
        provider: Option<&crate::pool::DeadpoolConnectionProvider>,
        can_probe_backend: bool,
    ) -> std::result::Result<NextStatefulCommand, StatefulLoopError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        let request_wire_len = request.request_wire_len().as_u64();
        if let Some(caps) =
            provider.and_then(crate::pool::DeadpoolConnectionProvider::cached_extension_caps)
        {
            self.record_user_bytes_transferred(request_wire_len, 0);
            let reply = crate::session::backend::capabilities_response_for_extensions(
                self.mode_state.routing_mode(),
                auth_enabled,
                caps,
            );
            let _ = self
                .deliver_local_stateful_reply(reply, client_write, state)
                .await?;
            return Ok(NextStatefulCommand::Handled);
        }
        if can_probe_backend
            && provider
                .is_some_and(crate::pool::DeadpoolConnectionProvider::should_probe_extension_caps)
        {
            return Ok(NextStatefulCommand::ProbeCapabilities {
                auth_enabled,
                request_wire_len,
            });
        }
        self.record_user_bytes_transferred(request_wire_len, 0);
        let reply = crate::session::backend::capabilities_response_for_extensions(
            self.mode_state.routing_mode(),
            auth_enabled,
            crate::session::backend::ExtensionCaps::NONE,
        );
        let _ = self
            .deliver_local_stateful_reply(reply, client_write, state)
            .await?;
        Ok(NextStatefulCommand::Handled)
    }

    async fn dispatch_stateful_client_line<W>(
        &self,
        line_result: std::io::Result<StatefulClientLine>,
        client_write: &mut W,
        state: &mut crate::session::state::SessionLoopState,
        quit_state: &mut QuitState,
        provider: Option<&crate::pool::DeadpoolConnectionProvider>,
        can_probe_backend: bool,
    ) -> std::result::Result<NextStatefulCommand, StatefulLoopError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        match line_result {
            Ok(StatefulClientLine::Eof) => Ok(NextStatefulCommand::Exit(
                StatefulSessionExit::ClientDisconnected,
            )),
            Ok(
                ref line @ (StatefulClientLine::Oversized { wire_len }
                | StatefulClientLine::Invalid { wire_len }),
            ) => {
                let reply = match line {
                    StatefulClientLine::Oversized { .. } => crate::protocol::COMMAND_TOO_LONG,
                    _ => crate::protocol::COMMAND_SYNTAX_ERROR_RESPONSE,
                };
                self.record_user_bytes_transferred(wire_len as u64, 0);
                let _ = self
                    .deliver_local_stateful_reply(reply, client_write, state)
                    .await?;
                Ok(NextStatefulCommand::Handled)
            }
            Ok(StatefulClientLine::Ready(request)) => {
                state.auth_access = self.authentication_access(state.auth_access);
                if state.auth_access.can_access_backend() {
                    match classify_authenticated_stateful_action(&request, state.auth_access) {
                        AuthenticatedStatefulAction::Forward => {
                            Ok(NextStatefulCommand::Forward(request))
                        }
                        AuthenticatedStatefulAction::InterceptAuth(auth_action) => {
                            self.record_user_bytes_transferred(
                                request.request_wire_len().as_u64(),
                                0,
                            );
                            self.handle_stateful_auth_command(auth_action, client_write, state)
                                .await?;
                            Ok(NextStatefulCommand::Handled)
                        }
                        AuthenticatedStatefulAction::Local(
                            LocalStatefulAction::InterceptCapabilities,
                        ) => {
                            self.handle_stateful_capabilities_request(
                                &request,
                                false,
                                client_write,
                                state,
                                provider,
                                can_probe_backend,
                            )
                            .await
                        }
                        AuthenticatedStatefulAction::Local(
                            action @ LocalStatefulAction::Reject(response),
                        ) => {
                            self.record_user_bytes_transferred(
                                request.request_wire_len().as_u64(),
                                0,
                            );
                            let _ = self
                                .deliver_local_stateful_reply(
                                    action.response_bytes(),
                                    client_write,
                                    state,
                                )
                                .await?;
                            if super::closes_after_local_reply(request.kind(), response.status()) {
                                *quit_state = QuitState::Requested;
                                return Ok(NextStatefulCommand::Quit);
                            }
                            Ok(NextStatefulCommand::Handled)
                        }
                        AuthenticatedStatefulAction::Quit => {
                            self.record_user_bytes_transferred(
                                request.request_wire_len().as_u64(),
                                0,
                            );
                            let _ = self
                                .deliver_local_stateful_reply(
                                    crate::protocol::CONNECTION_CLOSING,
                                    client_write,
                                    state,
                                )
                                .await?;
                            *quit_state = QuitState::Requested;
                            Ok(NextStatefulCommand::Quit)
                        }
                    }
                } else if request.kind() == RequestKind::Quit && request.args().is_empty() {
                    self.record_user_bytes_transferred(request.request_wire_len().as_u64(), 0);
                    let _ = self
                        .deliver_local_stateful_reply(
                            crate::protocol::CONNECTION_CLOSING,
                            client_write,
                            state,
                        )
                        .await?;
                    *quit_state = QuitState::Requested;
                    Ok(NextStatefulCommand::Quit)
                } else if request.kind() == RequestKind::Capabilities
                    && matches!(
                        CommandHandler::classify_request(
                            &request,
                            AuthenticationAccess::Required,
                            self.mode_state.routing_mode(),
                        ),
                        CommandPlan::InterceptCapabilities
                    )
                {
                    self.handle_stateful_capabilities_request(
                        &request,
                        true,
                        client_write,
                        state,
                        provider,
                        can_probe_backend,
                    )
                    .await
                } else {
                    self.handle_unauthenticated_stateful_request(&request, client_write, state)
                        .await?;
                    if request.kind() == RequestKind::TakeThis {
                        *quit_state = QuitState::Requested;
                        return Ok(NextStatefulCommand::Quit);
                    }
                    Ok(NextStatefulCommand::Handled)
                }
            }
            Err(e) => {
                warn!(client = %self.client_addr, error = %e, "Client read error");
                Ok(NextStatefulCommand::Exit(
                    StatefulSessionExit::ClientReadError,
                ))
            }
        }
    }

    async fn write_and_flush_local_stateful_reply<W>(
        &self,
        reply: &'static [u8],
        client_write: &mut W,
    ) -> std::result::Result<(), StatefulLoopError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        client_write
            .write_all(reply)
            .await
            .map_err(|error| StatefulLoopError::client(error.into()))?;
        client_write
            .flush()
            .await
            .map_err(|error| StatefulLoopError::client(error.into()))?;
        // Proxy-generated replies belong to user/client accounting, never upstream backend bytes.
        self.record_user_bytes_transferred(0, reply.len() as u64);
        Ok(())
    }

    async fn deliver_local_stateful_reply<W>(
        &self,
        reply: &'static [u8],
        client_write: &mut W,
        state: &mut crate::session::state::SessionLoopState,
    ) -> std::result::Result<LocalReplyDelivery, StatefulLoopError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        if state.has_pending_backend_replies() {
            state.push_deferred_reply(reply);
            Ok(LocalReplyDelivery::Deferred)
        } else {
            self.write_and_flush_local_stateful_reply(reply, client_write)
                .await?;
            Ok(LocalReplyDelivery::WrittenAndFlushed)
        }
    }

    fn forward_stateful_request<R, W>(
        request: &RequestContext,
        ctx: &mut StatefulLoopContext<R, W>,
    ) {
        let wire_len = request.request_wire_len().get();
        let start = ctx.backend_write_buf.len();
        ctx.backend_write_buf.resize(start + wire_len, 0);
        let written = request.write_wire_into(&mut ctx.backend_write_buf[start..]);
        debug_assert_eq!(written, wire_len);
        ctx.state.mark_backend_request_sent(request.kind());
    }

    async fn flush_pending_backend_writes<R, W, BW>(
        &self,
        ctx: &mut StatefulLoopContext<R, W>,
        backend_write: &mut BW,
        pending_backend_writes: &mut usize,
    ) -> std::result::Result<(), StatefulLoopError>
    where
        BW: tokio::io::AsyncWrite + Unpin,
    {
        if !ctx.backend_write_buf.is_empty() {
            match crate::session::response_transfer::write_all_counting(
                backend_write,
                &ctx.backend_write_buf,
            )
            .await
            {
                Ok(written) => {
                    ctx.state.add_client_to_backend(written);
                    ctx.backend_write_buf.clear();
                    if let Err(error) = backend_write.flush().await {
                        return Err(StatefulLoopError::backend(error.into()));
                    }
                    let flushed_commands = *pending_backend_writes as u64;
                    if flushed_commands > 0 {
                        self.metrics
                            .record_commands(ctx.backend_id, flushed_commands);
                        self.record_user_commands(flushed_commands);
                    }
                }
                Err((written, error)) => {
                    if written > 0 {
                        ctx.state.add_client_to_backend(written);
                    }
                    return Err(StatefulLoopError::backend(error.into()));
                }
            }
        }
        *pending_backend_writes = 0;
        Ok(())
    }

    fn commit_auth_decision(
        &self,
        state: &mut crate::session::state::SessionLoopState,
        next_state: Option<crate::session::ClientAuthState>,
        authenticated: bool,
    ) {
        if let Some(next_state) = next_state {
            state.auth_username = next_state;
        }
        if authenticated {
            self.publish_stateful_auth_success(
                state,
                state.auth_username.username().map(str::to_owned),
            );
        }
    }

    fn commit_pending_auth_publications(
        &self,
        state: &mut crate::session::state::SessionLoopState,
        flushed_local_replies: usize,
    ) {
        for _ in 0..flushed_local_replies {
            match state.take_pending_auth_publication() {
                crate::session::state::PendingAuthPublication::None => {}
                crate::session::state::PendingAuthPublication::StateTransition { next_state } => {
                    state.auth_username = next_state;
                }
                crate::session::state::PendingAuthPublication::Authenticated {
                    next_state,
                    username,
                } => {
                    if let Some(next_state) = next_state {
                        state.auth_username = next_state;
                    }
                    self.publish_stateful_auth_success(state, username);
                }
            }
        }
    }

    fn publish_stateful_auth_success(
        &self,
        state: &mut crate::session::state::SessionLoopState,
        username: Option<String>,
    ) {
        common::on_authentication_success(
            self.client_id(),
            self.client_addr,
            username,
            self.mode_state.routing_mode(),
            self.connection_stats(),
            |username| self.set_username(username),
        );
        state.mark_authenticated();
    }

    async fn handle_stateful_auth_command<W>(
        &self,
        auth_action: crate::command::AuthAction<'_>,
        client_write: &mut W,
        state: &mut crate::session::state::SessionLoopState,
    ) -> std::result::Result<(), StatefulLoopError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        let decision = common::decide_auth_command_with_status(
            &self.auth_handler,
            auth_action,
            state.effective_auth_state(),
            self.auth_state.is_authenticated() || state.effective_is_authenticated(),
        )
        .map_err(StatefulLoopError::client)?;

        if state.has_pending_backend_replies() {
            state.push_deferred_auth_reply(
                decision.response,
                decision.next_state,
                decision.authenticated,
            );
        } else {
            self.write_and_flush_local_stateful_reply(decision.response, client_write)
                .await?;
            self.commit_auth_decision(state, decision.next_state, decision.authenticated);
        }

        Ok(())
    }

    async fn handle_unauthenticated_stateful_request<W>(
        &self,
        request: &RequestContext,
        client_write: &mut W,
        state: &mut crate::session::state::SessionLoopState,
    ) -> std::result::Result<(), StatefulLoopError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        let routing_mode = self.mode_state.routing_mode();
        let auth_result = common::handle_stateful_auth_check(
            request,
            client_write,
            &mut state.auth_username,
            &common::AuthCheckContext {
                client_id: self.client_id(),
                auth_handler: &self.auth_handler,
                auth_state: &self.auth_state,
                routing_mode: &routing_mode,
                connection_stats: self.connection_stats(),
            },
            self.client_addr,
            |username| self.set_username(username),
        )
        .await
        .map_err(StatefulLoopError::client)?;
        let reply_bytes = state.apply_auth_result(&auth_result);
        self.record_user_bytes_transferred(request.request_wire_len().as_u64(), reply_bytes);
        Ok(())
    }

    fn stateful_status_timeout_io_error(timeout: std::time::Duration) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            crate::session::multiline_framing::StatusLineTimeout {
                buffered_bytes: 0,
                timeout,
            },
        )
    }

    async fn read_stateful_backend_bytes<BR>(
        &self,
        backend_read: &mut BR,
    ) -> Result<Option<(crate::pool::PooledBuffer, usize)>>
    where
        BR: tokio::io::AsyncRead + Unpin,
    {
        let mut buffer = self.buffer_pool.acquire();
        match buffer.read_from(backend_read).await {
            Ok(0) => Ok(None),
            Ok(n) => Ok(Some((buffer, n))),
            Err(e) => Err(e.into()),
        }
    }

    async fn write_stateful_backend_bytes<R, W>(
        &self,
        ctx: &mut StatefulLoopContext<R, W>,
        buffer: &crate::pool::PooledBuffer,
        len: usize,
    ) -> std::result::Result<(), StatefulLoopError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        let writes = ctx.state.client_writes_for_backend_read(&buffer[..len]);
        // Match reply-tally advancement synchronously (excluding unsolicited
        // bytes dropped by BackendResponseOrder) so failed client writes never
        // commit article counts with zero backend bytes received.
        let backend_bytes_read = writes.iter().fold(0u64, |acc, write| match write {
            crate::session::multiline_framing::OrderedClientWrite::Backend { bytes, .. } => {
                acc.saturating_add(bytes.len() as u64)
            }
            crate::session::multiline_framing::OrderedClientWrite::Local(_) => acc,
        });
        ctx.state
            .add_backend_bytes_read(crate::session::response_transfer::BackendBytesRead::new(
                backend_bytes_read,
            ));
        let mut io_slices: SmallVec<[std::io::IoSlice<'_>; 32]> = writes
            .iter()
            .map(|write| std::io::IoSlice::new(write.as_ref()))
            .collect();
        let write_result =
            crate::io_util::write_all_vectored_counting(&mut ctx.client_write, &mut io_slices)
                .await;
        drop(io_slices);
        match write_result {
            Ok(_) => {
                for write in writes.iter() {
                    match write {
                        crate::session::multiline_framing::OrderedClientWrite::Local(_) => {}
                        crate::session::multiline_framing::OrderedClientWrite::Backend {
                            bytes,
                            completed,
                        } => {
                            ctx.state.add_client_backend_bytes(
                                crate::session::response_transfer::ClientBytesWritten::new(
                                    bytes.len() as u64,
                                ),
                            );
                            ctx.transfer_mode.observe_streaming_chunk(
                                &mut ctx.current_reply_bytes,
                                bytes.len() as u64,
                                *completed,
                            );
                        }
                    }
                }
                ctx.client_write
                    .flush()
                    .await
                    .map_err(|error| StatefulLoopError::client(error.into()))?;
                let mut flushed_local_replies = 0usize;
                for write in writes {
                    if let crate::session::multiline_framing::OrderedClientWrite::Local(bytes) =
                        write
                    {
                        self.record_user_bytes_transferred(0, bytes.len() as u64);
                        flushed_local_replies += 1;
                    }
                }
                self.commit_pending_auth_publications(&mut ctx.state, flushed_local_replies);
                Ok(())
            }
            Err((mut remaining, error)) => {
                for write in writes {
                    if remaining == 0 {
                        break;
                    }
                    match write {
                        crate::session::multiline_framing::OrderedClientWrite::Local(bytes) => {
                            let taken = remaining.min(bytes.len());
                            self.record_user_bytes_transferred(0, taken as u64);
                            remaining -= taken;
                        }
                        crate::session::multiline_framing::OrderedClientWrite::Backend {
                            bytes,
                            ..
                        } => {
                            let taken = remaining.min(bytes.len());
                            ctx.state.add_client_backend_bytes(
                                crate::session::response_transfer::ClientBytesWritten::new(
                                    taken as u64,
                                ),
                            );
                            remaining -= taken;
                        }
                    }
                }
                Err(StatefulLoopError::client(error.into()))
            }
        }
    }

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
        let client_reader = BufReader::with_capacity(READER_CAPACITY, client_read);
        let state = crate::session::state::SessionLoopState::new(self.auth_handler.is_enabled());

        self.run_stateful_proxy_loop_with_guard(
            client_reader,
            client_write,
            conn_guard,
            state,
            backend_id,
        )
        .await
        .map_err(StatefulLoopError::into_session_error)
    }

    async fn wait_for_client_disconnect_during_reclaim<R>(
        &self,
        client_stream: &mut BufferedClientStream<R>,
    ) -> StatefulSessionExit
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        // Drain pipelined bytes into bounded readahead so EOF is still observed
        // immediately while reclaim() is blocked on a borrower.
        client_stream.flush_reader_into_readahead();
        while client_stream.reclaim_readahead.len() < READER_CAPACITY {
            let mut tmp = [0u8; 4096];
            let max_read = (READER_CAPACITY - client_stream.reclaim_readahead.len()).min(tmp.len());
            match client_stream
                .reader
                .get_mut()
                .read(&mut tmp[..max_read])
                .await
            {
                Ok(0) => return StatefulSessionExit::ClientDisconnected,
                Ok(n) => client_stream.reclaim_readahead.extend(&tmp[..n]),
                Err(e) => {
                    warn!(client = %self.client_addr, error = %e, "Client read error");
                    return StatefulSessionExit::ClientReadError;
                }
            }
        }
        std::future::pending::<StatefulSessionExit>().await
    }

    async fn run_parked_wait<R, W>(
        &self,
        session_conn: &mut crate::pool::StatefulConnectionSession,
        ctx: &mut StatefulLoopContext<R, W>,
        provider: &crate::pool::DeadpoolConnectionProvider,
    ) -> std::result::Result<ParkedWaitOutcome, StatefulLoopError>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        session_conn.park();
        let action = loop {
            self.maybe_flush_stateful_metrics(&mut ctx.state, ctx.backend_id);
            tokio::select! {
                result = ctx.command_reader.read_next(&mut ctx.client_stream) => {
                    match self
                        .dispatch_stateful_client_line(
                            result,
                            &mut ctx.client_write,
                            &mut ctx.state,
                            &mut ctx.quit_state,
                            Some(provider),
                            false,
                        )
                        .await?
                    {
                        NextStatefulCommand::Forward(request) => {
                            break ParkedWaitOutcome::Forward(request);
                        }
                        NextStatefulCommand::ProbeCapabilities { .. } => {
                            unreachable!("parked stateful wait disables backend CAPABILITIES probe")
                        }
                        NextStatefulCommand::Handled => continue,
                        NextStatefulCommand::Quit => {
                            return Ok(ParkedWaitOutcome::Exit(
                                StatefulSessionExit::ClientRequestedQuit,
                            ));
                        }
                        NextStatefulCommand::Exit(exit) => {
                            return Ok(ParkedWaitOutcome::Exit(exit));
                        }
                    }
                }
                () = session_conn.wait_for_retirement() => {
                    return Ok(ParkedWaitOutcome::Exit(
                        StatefulSessionExit::BackendDisconnected,
                    ));
                }
            }
        };

        match action {
            ParkedWaitOutcome::Forward(request) => {
                tokio::select! {
                    result = session_conn.reclaim() => match result {
                        Ok(()) => Ok(ParkedWaitOutcome::Forward(request)),
                        Err(crate::pool::ReclaimError::Retired) => Ok(ParkedWaitOutcome::Exit(
                            StatefulSessionExit::BackendDisconnected,
                        )),
                    },
                    exit = self.wait_for_client_disconnect_during_reclaim(&mut ctx.client_stream) => {
                        Ok(ParkedWaitOutcome::Exit(exit))
                    }
                }
            }
            ParkedWaitOutcome::Exit(exit) => Ok(ParkedWaitOutcome::Exit(exit)),
        }
    }

    async fn handle_stateful_backend_read<R, W>(
        &self,
        read_result: Result<Option<(crate::pool::PooledBuffer, usize)>>,
        ctx: &mut StatefulLoopContext<R, W>,
    ) -> std::result::Result<Option<StatefulSessionExit>, StatefulLoopError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        match read_result {
            Ok(Some((buffer, len))) => {
                // Complete output after select! returns so client readiness cannot
                // cancel a partially completed write.
                self.write_stateful_backend_bytes(ctx, &buffer, len).await?;
                Ok(ctx
                    .state
                    .backend_requires_close()
                    .then_some(StatefulSessionExit::BackendDisconnected))
            }
            Ok(None) => Ok(Some(StatefulSessionExit::BackendDisconnected)),
            Err(e) => {
                warn!(client = %self.client_addr, error = %e, "Backend read error");
                Ok(Some(StatefulSessionExit::BackendReadError))
            }
        }
    }

    async fn read_and_handle_buffered_stateful_backend<R, W, BR>(
        &self,
        backend_read: &mut BR,
        ctx: &mut StatefulLoopContext<R, W>,
        status_deadline: Option<(u64, tokio::time::Instant, std::time::Duration)>,
        status_budget: &mut StatefulStatusBudget,
    ) -> std::result::Result<Option<StatefulSessionExit>, StatefulLoopError>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: StatefulClientWrite,
        BR: StatefulBackendRead,
    {
        let wait_started = status_deadline.map(|_| tokio::time::Instant::now());
        let read_result = match status_deadline {
            Some((_, deadline, timeout)) => {
                match tokio::time::timeout_at(
                    deadline,
                    self.read_stateful_backend_bytes(backend_read),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => Err(Self::stateful_status_timeout_io_error(timeout).into()),
                }
            }
            None => self.read_stateful_backend_bytes(backend_read).await,
        };
        if let (Some((reply_id, _, _)), Some(started)) = (status_deadline, wait_started) {
            status_budget.record_wait_elapsed(reply_id, started.elapsed());
        }
        self.handle_stateful_backend_read(read_result, ctx).await
    }

    #[cfg(target_os = "linux")]
    async fn write_and_discard_spliced_slice<W: StatefulClientWrite>(
        client_write: &mut W,
        pipe: &mut crate::stream::SplicePipePair,
        slice: &[u8],
    ) -> std::result::Result<(), (usize, StatefulLoopError)> {
        if let Err((written, error)) =
            crate::session::response_transfer::write_all_counting(client_write, slice).await
        {
            return Err((written, StatefulLoopError::client(error.into())));
        }
        if let Err(error) = pipe.discard_from_p1(slice.len()) {
            return Err((slice.len(), StatefulLoopError::client(error.into())));
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    async fn handle_spliced_stateful_backend_readable<R, W, BR>(
        &self,
        backend_read: &mut BR,
        ctx: &mut StatefulLoopContext<R, W>,
        readable_res: std::io::Result<()>,
    ) -> std::result::Result<Option<StatefulSessionExit>, StatefulLoopError>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: StatefulClientWrite,
        BR: StatefulBackendRead,
    {
        use crate::session::multiline_framing::OrderedClientWrite;

        if let Err(e) = readable_res {
            warn!(client = %self.client_addr, error = %e, "Backend read error");
            return Ok(Some(StatefulSessionExit::BackendReadError));
        }

        let Some(mut pipe) = self.buffer_pool.acquire_splice_pipe() else {
            ctx.transfer_mode = super::PassthroughTransferMode::Buffered;
            return Ok(None);
        };

        let mut scan_buf = self.buffer_pool.acquire();
        let splice_res = {
            let backend_tcp = backend_read
                .as_plain_tcp()
                .expect("spliced stateful path requires plain TCP backend stream");
            pipe.try_splice_from_tcp(backend_tcp, scan_buf.read_limit())
        };
        let spliced = match splice_res {
            Ok(0) => {
                self.buffer_pool.release_splice_pipe(pipe);
                return Ok(Some(StatefulSessionExit::BackendDisconnected));
            }
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                self.buffer_pool.release_splice_pipe(pipe);
                return Ok(None);
            }
            Err(err) if crate::stream::is_splice_syscall_unsupported(&err) => {
                self.buffer_pool.mark_splice_unsupported();
                self.buffer_pool.release_splice_pipe(pipe);
                return Ok(None);
            }
            Err(err) => {
                self.buffer_pool.release_splice_pipe(pipe);
                warn!(client = %self.client_addr, error = %err, "Backend read error");
                return Ok(Some(StatefulSessionExit::BackendReadError));
            }
        };

        let mut accounted_from_pipe = 0usize;
        let mut client_splice_denied = false;
        let mut wrote_userspace = false;
        let mut local_reply_bytes = 0u64;
        let mut flushed_local_replies = 0usize;
        while !pipe.is_empty() {
            let teed = match scan_buf.tee_from_pipe(&mut pipe) {
                Ok(0) => {
                    ctx.state.add_backend_bytes_read(
                        crate::session::response_transfer::BackendBytesRead::new(
                            spliced.saturating_sub(accounted_from_pipe) as u64,
                        ),
                    );
                    warn!(
                        client = %self.client_addr,
                        "Backend splice tee returned 0 bytes on non-empty pipe"
                    );
                    return Ok(Some(StatefulSessionExit::BackendReadError));
                }
                Ok(t) => t,
                Err(err) if crate::stream::is_splice_syscall_unsupported(&err) => {
                    self.buffer_pool.mark_splice_unsupported();
                    if wrote_userspace {
                        let flush_res = ctx.client_write.flush().await;
                        self.record_user_bytes_transferred(0, local_reply_bytes);
                        flush_res.map_err(|error| StatefulLoopError::client(error.into()))?;
                    }
                    self.commit_pending_auth_publications(&mut ctx.state, flushed_local_replies);
                    while !pipe.is_empty() {
                        match scan_buf.read_from_splice_pipe(&mut pipe) {
                            Ok(0) => {
                                ctx.state.add_backend_bytes_read(
                                    crate::session::response_transfer::BackendBytesRead::new(
                                        spliced.saturating_sub(accounted_from_pipe) as u64,
                                    ),
                                );
                                warn!(
                                    client = %self.client_addr,
                                    "Backend splice drain returned 0 bytes on non-empty pipe"
                                );
                                return Ok(Some(StatefulSessionExit::BackendReadError));
                            }
                            Ok(got) => {
                                accounted_from_pipe = accounted_from_pipe.saturating_add(got);
                                self.write_stateful_backend_bytes(ctx, &scan_buf, got)
                                    .await?;
                                if ctx.state.backend_requires_close() {
                                    ctx.state.add_backend_bytes_read(
                                        crate::session::response_transfer::BackendBytesRead::new(
                                            spliced.saturating_sub(accounted_from_pipe) as u64,
                                        ),
                                    );
                                    return Ok(Some(StatefulSessionExit::BackendDisconnected));
                                }
                            }
                            Err(read_err) => {
                                ctx.state.add_backend_bytes_read(
                                    crate::session::response_transfer::BackendBytesRead::new(
                                        spliced.saturating_sub(accounted_from_pipe) as u64,
                                    ),
                                );
                                warn!(client = %self.client_addr, error = %read_err, "Backend read error");
                                return Ok(Some(StatefulSessionExit::BackendReadError));
                            }
                        }
                    }
                    self.buffer_pool.release_splice_pipe(pipe);
                    return Ok(None);
                }
                Err(err) => {
                    ctx.state.add_backend_bytes_read(
                        crate::session::response_transfer::BackendBytesRead::new(
                            spliced.saturating_sub(accounted_from_pipe) as u64,
                        ),
                    );
                    warn!(client = %self.client_addr, error = %err, "Backend read error");
                    return Ok(Some(StatefulSessionExit::BackendReadError));
                }
            };

            let writes = ctx.state.client_writes_for_backend_read(&scan_buf[..teed]);
            ctx.state.add_backend_bytes_read(
                crate::session::response_transfer::BackendBytesRead::new(teed as u64),
            );
            accounted_from_pipe = accounted_from_pipe.saturating_add(teed);
            for write in writes {
                match write {
                    OrderedClientWrite::Local(bytes) => {
                        wrote_userspace = true;
                        match crate::session::response_transfer::write_all_counting(
                            &mut ctx.client_write,
                            bytes,
                        )
                        .await
                        {
                            Ok(written) => {
                                local_reply_bytes =
                                    local_reply_bytes.saturating_add(written as u64);
                                flushed_local_replies += 1;
                            }
                            Err((written, error)) => {
                                self.record_user_bytes_transferred(
                                    0,
                                    local_reply_bytes.saturating_add(written as u64),
                                );
                                return Err(StatefulLoopError::client(error.into()));
                            }
                        }
                    }
                    OrderedClientWrite::Backend {
                        bytes: slice,
                        completed,
                    } => {
                        let unsent_slice = if client_splice_denied {
                            Some(slice)
                        } else {
                            let before = pipe.buffered();
                            let client_tcp = ctx
                                .client_write
                                .as_plain_tcp()
                                .expect("spliced stateful path requires plain TCP client stream");
                            match pipe.splice_to_tcp(client_tcp, slice.len()).await {
                                Ok(_) => None,
                                Err(err) if crate::stream::is_splice_syscall_unsupported(&err) => {
                                    let sent =
                                        before.saturating_sub(pipe.buffered()).min(slice.len());
                                    ctx.state.add_client_backend_bytes(
                                        crate::session::response_transfer::ClientBytesWritten::new(
                                            sent as u64,
                                        ),
                                    );
                                    self.buffer_pool.mark_splice_unsupported();
                                    client_splice_denied = true;
                                    Some(&slice[sent..])
                                }
                                Err(err) => {
                                    let sent =
                                        before.saturating_sub(pipe.buffered()).min(slice.len());
                                    ctx.state.add_client_backend_bytes(
                                        crate::session::response_transfer::ClientBytesWritten::new(
                                            sent as u64,
                                        ),
                                    );
                                    ctx.state.add_backend_bytes_read(
                                        crate::session::response_transfer::BackendBytesRead::new(
                                            spliced.saturating_sub(accounted_from_pipe) as u64,
                                        ),
                                    );
                                    if local_reply_bytes > 0 {
                                        self.record_user_bytes_transferred(0, local_reply_bytes);
                                    }
                                    return Err(StatefulLoopError::client(err.into()));
                                }
                            }
                        };
                        if let Some(remaining) = unsent_slice {
                            wrote_userspace = true;
                            if let Err((written, err)) = Self::write_and_discard_spliced_slice(
                                &mut ctx.client_write,
                                &mut pipe,
                                remaining,
                            )
                            .await
                            {
                                ctx.state.add_client_backend_bytes(
                                    crate::session::response_transfer::ClientBytesWritten::new(
                                        written as u64,
                                    ),
                                );
                                ctx.state.add_backend_bytes_read(
                                    crate::session::response_transfer::BackendBytesRead::new(
                                        spliced.saturating_sub(accounted_from_pipe) as u64,
                                    ),
                                );
                                if local_reply_bytes > 0 {
                                    self.record_user_bytes_transferred(0, local_reply_bytes);
                                }
                                return Err(err);
                            }
                            ctx.state.add_client_backend_bytes(
                                crate::session::response_transfer::ClientBytesWritten::new(
                                    remaining.len() as u64,
                                ),
                            );
                        } else {
                            ctx.state.add_client_backend_bytes(
                                crate::session::response_transfer::ClientBytesWritten::new(
                                    slice.len() as u64,
                                ),
                            );
                        }
                        ctx.transfer_mode.observe_streaming_chunk(
                            &mut ctx.current_reply_bytes,
                            slice.len() as u64,
                            completed,
                        );
                    }
                }
            }
            if ctx.state.backend_requires_close() {
                break;
            }
        }

        if wrote_userspace {
            let flush_res = ctx.client_write.flush().await;
            self.record_user_bytes_transferred(0, local_reply_bytes);
            flush_res.map_err(|error| StatefulLoopError::client(error.into()))?;
        }
        self.commit_pending_auth_publications(&mut ctx.state, flushed_local_replies);
        if ctx.state.backend_requires_close() {
            // Count bytes still left in the pipe (unseen by client_writes_for_backend_read)
            // before dropping them along with the retired backend.
            ctx.state.add_backend_bytes_read(
                crate::session::response_transfer::BackendBytesRead::new(
                    spliced.saturating_sub(accounted_from_pipe) as u64,
                ),
            );
            return Ok(Some(StatefulSessionExit::BackendDisconnected));
        }
        self.buffer_pool.release_splice_pipe(pipe);
        Ok(None)
    }

    /// Core bidirectional proxy loop for a lendable pooled backend guard.
    pub(in crate::session) async fn run_stateful_proxy_loop_with_guard<R, W>(
        &self,
        client_reader: BufReader<R>,
        client_write: W,
        conn_guard: crate::pool::ConnectionGuard,
        state: crate::session::state::SessionLoopState,
        backend_id: crate::types::BackendId,
    ) -> std::result::Result<TransferMetrics, StatefulLoopError>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: StatefulClientWrite,
    {
        let mut session_conn = crate::pool::StatefulConnectionSession::new(conn_guard);
        let loan_registry = session_conn.clone_loan_registry();
        let provider = session_conn.provider().clone();
        struct StatefulMetricsFlushGuard<'a, R, W> {
            session: &'a ClientSession,
            ctx: Option<StatefulLoopContext<R, W>>,
        }
        impl<R, W> StatefulMetricsFlushGuard<'_, R, W> {
            fn take_ctx(mut self) -> StatefulLoopContext<R, W> {
                self.ctx.take().expect("stateful context still held")
            }
        }
        impl<R, W> std::ops::Deref for StatefulMetricsFlushGuard<'_, R, W> {
            type Target = StatefulLoopContext<R, W>;
            fn deref(&self) -> &Self::Target {
                self.ctx.as_ref().expect("stateful context still held")
            }
        }
        impl<R, W> std::ops::DerefMut for StatefulMetricsFlushGuard<'_, R, W> {
            fn deref_mut(&mut self) -> &mut Self::Target {
                self.ctx.as_mut().expect("stateful context still held")
            }
        }
        impl<R, W> Drop for StatefulMetricsFlushGuard<'_, R, W> {
            fn drop(&mut self) {
                if let Some(ctx) = self.ctx.as_mut() {
                    ctx.state
                        .flush_byte_deltas_for_session(self.session, ctx.backend_id);
                }
            }
        }

        let mut ctx = StatefulMetricsFlushGuard {
            session: self,
            ctx: Some(StatefulLoopContext {
                client_stream: BufferedClientStream::new(client_reader),
                client_write,
                command_reader: StatefulCommandReader::new(),
                backend_write_buf: Vec::with_capacity(4096),
                state,
                backend_id,
                quit_state: QuitState::Active,
                transfer_mode: super::PassthroughTransferMode::Buffered,
                current_reply_bytes: 0,
            }),
        };

        let loop_result: std::result::Result<StatefulSessionExit, StatefulLoopError> = loop {
            let initial_forward = if session_conn.can_park()
                && ctx.is_idle_for_parking()
                && session_conn.has_waiting_borrowers()
                && provider.can_borrow_parked_stateful()
            {
                match self
                    .run_parked_wait(&mut session_conn, &mut ctx, &provider)
                    .await
                {
                    Ok(ParkedWaitOutcome::Forward(request)) => Some(request),
                    Ok(ParkedWaitOutcome::Exit(exit)) => break Ok(exit),
                    Err(error) => break Err(error),
                }
            } else {
                None
            };

            let parking = if session_conn.can_park() {
                IdleParking::Enabled {
                    loans: &loan_registry,
                    provider: &provider,
                }
            } else {
                IdleParking::Disabled
            };
            let has_pending_bytes = session_conn.stream_mut().has_pending_bytes();
            let burst_result = if !has_pending_bytes
                && let Some(tcp) = session_conn.stream_mut().as_tcp_stream_mut()
            {
                let (mut backend_read, mut backend_write) = tcp.split();
                self.run_active_burst(
                    &mut ctx,
                    parking,
                    Some(&provider),
                    &mut backend_read,
                    &mut backend_write,
                    initial_forward,
                )
                .await
            } else {
                let (mut backend_read, mut backend_write) =
                    tokio::io::split(session_conn.stream_mut());
                self.run_active_burst(
                    &mut ctx,
                    parking,
                    Some(&provider),
                    &mut backend_read,
                    &mut backend_write,
                    initial_forward,
                )
                .await
            };
            match burst_result {
                Ok(ActiveBurstExit::Idle) => continue,
                Ok(ActiveBurstExit::SessionExit(exit)) => break Ok(exit),
                Err(error) => break Err(error),
            }
        };

        let mut ctx = ctx.take_ctx();
        ctx.state
            .flush_byte_deltas_for_session(self, ctx.backend_id);

        match loop_result {
            Ok(exit) => {
                session_conn.finish(exit.disposition());
                Ok(ctx.state.into_metrics())
            }
            Err(error) => {
                session_conn.finish(error.disposition());
                Err(error)
            }
        }
    }

    async fn run_active_burst<R, W, BR, BW>(
        &self,
        ctx: &mut StatefulLoopContext<R, W>,
        parking: IdleParking<'_>,
        provider: Option<&crate::pool::DeadpoolConnectionProvider>,
        backend_read: &mut BR,
        backend_write: &mut BW,
        initial_forward: Option<RequestContext>,
    ) -> std::result::Result<ActiveBurstExit, StatefulLoopError>
    where
        R: tokio::io::AsyncRead + Unpin,
        W: StatefulClientWrite,
        BR: StatefulBackendRead,
        BW: tokio::io::AsyncWrite + Unpin,
    {
        // Keep a small upstream window open while the client is producing
        // commands. Replies are still consumed and ordered by the framer below;
        // this counter only controls when buffered request bytes are flushed.
        let mut pending_backend_writes = if let Some(request) = initial_forward {
            Self::forward_stateful_request(&request, ctx);
            1usize
        } else {
            0usize
        };
        let mut status_budget = StatefulStatusBudget::default();

        loop {
            // Periodic metrics flush
            self.maybe_flush_stateful_metrics(&mut ctx.state, ctx.backend_id);

            let replies = ctx.state.take_ready_deferred_replies();
            if replies.is_empty() && ctx.is_quit_drained() {
                return Ok(ActiveBurstExit::SessionExit(
                    StatefulSessionExit::ClientRequestedQuit,
                ));
            }
            if !replies.is_empty() {
                let flushed_local_replies = replies.len();
                let mut deferred_reply_bytes = 0u64;
                for reply in replies {
                    ctx.client_write
                        .write_all(reply)
                        .await
                        .map_err(|error| StatefulLoopError::client(error.into()))?;
                    deferred_reply_bytes = deferred_reply_bytes.saturating_add(reply.len() as u64);
                }
                ctx.client_write
                    .flush()
                    .await
                    .map_err(|error| StatefulLoopError::client(error.into()))?;
                self.record_user_bytes_transferred(0, deferred_reply_bytes);
                self.commit_pending_auth_publications(&mut ctx.state, flushed_local_replies);
                if ctx.is_quit_drained() {
                    return Ok(ActiveBurstExit::SessionExit(
                        StatefulSessionExit::ClientRequestedQuit,
                    ));
                }
                continue;
            }

            #[cfg(target_os = "linux")]
            let can_splice = backend_read.as_plain_tcp().is_some()
                && ctx.client_write.as_plain_tcp().is_some()
                && ctx.transfer_mode == super::PassthroughTransferMode::SpliceLargeBodies
                && !self.buffer_pool.is_splice_unsupported();

            if let StatefulReadMode::DrainBackendReplies = ctx.state.read_mode() {
                if pending_backend_writes != 0 {
                    self.flush_pending_backend_writes(
                        ctx,
                        backend_write,
                        &mut pending_backend_writes,
                    )
                    .await?;
                }
                let awaiting_reply_id = ctx
                    .state
                    .awaiting_flushed_status_reply_id(pending_backend_writes);
                status_budget.sync_after_progress(awaiting_reply_id);
                let status_deadline = status_budget.deadline_for(awaiting_reply_id);
                #[cfg(target_os = "linux")]
                if can_splice {
                    let wait_started = status_deadline.map(|_| tokio::time::Instant::now());
                    let readable_res = {
                        let backend_tcp = backend_read
                            .as_plain_tcp()
                            .expect("can_splice implies plain TCP backend stream");
                        match status_deadline {
                            Some((_, deadline, timeout)) => {
                                match tokio::time::timeout_at(deadline, backend_tcp.readable())
                                    .await
                                {
                                    Ok(res) => res,
                                    Err(_) => Err(Self::stateful_status_timeout_io_error(timeout)),
                                }
                            }
                            None => backend_tcp.readable().await,
                        }
                    };
                    if let (Some((reply_id, _, _)), Some(started)) = (status_deadline, wait_started)
                    {
                        status_budget.record_wait_elapsed(reply_id, started.elapsed());
                    }
                    if let Some(exit) = Box::pin(self.handle_spliced_stateful_backend_readable(
                        backend_read,
                        ctx,
                        readable_res,
                    ))
                    .await?
                    {
                        return Ok(ActiveBurstExit::SessionExit(exit));
                    }
                    continue;
                }
                if let Some(exit) = self
                    .read_and_handle_buffered_stateful_backend(
                        backend_read,
                        ctx,
                        status_deadline,
                        &mut status_budget,
                    )
                    .await?
                {
                    return Ok(ActiveBurstExit::SessionExit(exit));
                }
                continue;
            }

            // Flush the buffered window before waiting for more client bytes.
            // A partial next command must not hold already complete requests.
            if pending_backend_writes != 0 && !ctx.has_buffered_newline() {
                self.flush_pending_backend_writes(ctx, backend_write, &mut pending_backend_writes)
                    .await?;
            }

            let loan_target = match parking {
                IdleParking::Enabled { loans, provider }
                    if pending_backend_writes == 0 && ctx.is_idle_for_parking() =>
                {
                    Some((loans, provider))
                }
                IdleParking::Enabled { .. } | IdleParking::Disabled => None,
            };
            let awaiting_reply_id = ctx
                .state
                .awaiting_flushed_status_reply_id(pending_backend_writes);
            status_budget.sync_after_progress(awaiting_reply_id);
            let status_deadline = if loan_target.is_none() {
                status_budget.deadline_for(awaiting_reply_id)
            } else {
                None
            };
            let wait_started = status_deadline.map(|_| tokio::time::Instant::now());
            let borrower_arrived = async {
                if let Some((registry, provider)) = loan_target {
                    let notified = registry.borrower_arrived_notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if registry.has_waiting_borrowers() && provider.can_borrow_parked_stateful() {
                        return;
                    }
                    notified.await;
                } else {
                    std::future::pending::<()>().await;
                }
            };
            let backend_ready = async {
                #[cfg(target_os = "linux")]
                if can_splice {
                    let backend_tcp = backend_read
                        .as_plain_tcp()
                        .expect("can_splice implies plain TCP backend stream");
                    let readable_res = match status_deadline {
                        Some((_, deadline, timeout)) => {
                            match tokio::time::timeout_at(deadline, backend_tcp.readable()).await {
                                Ok(res) => res,
                                Err(_) => Err(Self::stateful_status_timeout_io_error(timeout)),
                            }
                        }
                        None => backend_tcp.readable().await,
                    };
                    return BackendSelectReady::Spliced(readable_res);
                }
                let read_res = match status_deadline {
                    Some((_, deadline, timeout)) => {
                        match tokio::time::timeout_at(
                            deadline,
                            self.read_stateful_backend_bytes(backend_read),
                        )
                        .await
                        {
                            Ok(res) => res,
                            Err(_) => Err(Self::stateful_status_timeout_io_error(timeout).into()),
                        }
                    }
                    None => self.read_stateful_backend_bytes(backend_read).await,
                };
                BackendSelectReady::Buffered(read_res)
            };

            let can_read_client =
                ctx.state.pending_backend_reply_count() < MAX_UPSTREAM_PIPELINE_DEPTH;
            if !can_read_client && !ctx.backend_write_buf.is_empty() {
                self.flush_pending_backend_writes(ctx, backend_write, &mut pending_backend_writes)
                    .await?;
            }

            tokio::select! {
                () = borrower_arrived, if loan_target.is_some() => {
                    debug_assert!(ctx.backend_write_buf.is_empty());
                    return Ok(ActiveBurstExit::Idle);
                }

                // Client → Backend
                result = ctx.command_reader.read_next(&mut ctx.client_stream), if can_read_client => {
                    if let (Some((reply_id, _, _)), Some(started)) = (status_deadline, wait_started) {
                        status_budget.record_wait_elapsed(reply_id, started.elapsed());
                    }
                    let can_probe_backend = !ctx.state.has_pending_backend_replies()
                        && ctx.backend_write_buf.is_empty()
                        && provider.is_some();
                    match self
                        .dispatch_stateful_client_line(
                            result,
                            &mut ctx.client_write,
                            &mut ctx.state,
                            &mut ctx.quit_state,
                            provider,
                            can_probe_backend,
                        )
                        .await?
                    {
                        NextStatefulCommand::Forward(request) => {
                            Self::forward_stateful_request(&request, ctx);
                            pending_backend_writes = pending_backend_writes.saturating_add(1);
                            if pending_backend_writes >= MAX_UPSTREAM_PIPELINE_DEPTH {
                                self.flush_pending_backend_writes(
                                    ctx,
                                    backend_write,
                                    &mut pending_backend_writes,
                                )
                                .await?;
                            }
                        }
                        NextStatefulCommand::ProbeCapabilities {
                            auth_enabled,
                            request_wire_len,
                        } => {
                            self.record_user_bytes_transferred(request_wire_len, 0);
                            let caps =
                                crate::session::backend::probe_backend_extension_caps_on_stream_with_metrics(
                                    backend_read,
                                    backend_write,
                                    &self.buffer_pool,
                                    provider,
                                    Some((&self.metrics, ctx.backend_id)),
                                )
                                .await
                                .map_err(StatefulLoopError::backend)?;
                            let reply =
                                crate::session::backend::capabilities_response_for_extensions(
                                    self.mode_state.routing_mode(),
                                    auth_enabled,
                                    caps,
                                );
                            self.write_and_flush_local_stateful_reply(
                                reply,
                                &mut ctx.client_write,
                            )
                            .await?;
                        }
                        NextStatefulCommand::Handled | NextStatefulCommand::Quit => {}
                        NextStatefulCommand::Exit(exit) => {
                            return Ok(ActiveBurstExit::SessionExit(exit));
                        }
                    }
                }

                // Backend → Client
                result = backend_ready, if loan_target.is_none() => {
                    if let (Some((reply_id, _, _)), Some(started)) = (status_deadline, wait_started) {
                        status_budget.record_wait_elapsed(reply_id, started.elapsed());
                    }
                    match result {
                        #[cfg(target_os = "linux")]
                        BackendSelectReady::Spliced(readable_res) => {
                            if let Some(exit) = Box::pin(
                                self.handle_spliced_stateful_backend_readable(
                                    backend_read,
                                    ctx,
                                    readable_res,
                                ),
                            )
                            .await?
                            {
                                return Ok(ActiveBurstExit::SessionExit(exit));
                            }
                        }
                        BackendSelectReady::Buffered(read_result) => {
                            if let Some(exit) =
                                self.handle_stateful_backend_read(read_result, ctx).await?
                            {
                                return Ok(ActiveBurstExit::SessionExit(exit));
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::task::{Context, Poll, Waker};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
    use tokio::sync::Notify;

    use crate::auth::AuthHandler;
    use crate::metrics::MetricsCollector;
    use crate::pool::{BufferPool, StatefulExitDisposition};
    use crate::session::ClientSession;
    use crate::session::state::SessionLoopState;
    use crate::types::{BackendId, BufferSize, ClientAddress, TransferMetrics};

    #[must_use]
    struct StatefulLoopResult {
        metrics: TransferMetrics,
        disposition: StatefulExitDisposition,
    }

    impl StatefulLoopResult {
        fn new(metrics: TransferMetrics, disposition: StatefulExitDisposition) -> Self {
            Self {
                metrics,
                disposition,
            }
        }

        const fn disposition(&self) -> StatefulExitDisposition {
            self.disposition
        }
    }

    impl std::ops::Deref for StatefulLoopResult {
        type Target = TransferMetrics;

        fn deref(&self) -> &Self::Target {
            &self.metrics
        }
    }

    impl ClientSession {
        /// Core bidirectional proxy loop used directly by unit tests with unlendable split streams.
        async fn run_stateful_proxy_loop<R, W, BR, BW>(
            &self,
            client_reader: BufReader<R>,
            client_write: W,
            mut backend_read: BR,
            mut backend_write: BW,
            state: SessionLoopState,
            backend_id: BackendId,
        ) -> std::result::Result<StatefulLoopResult, super::StatefulLoopError>
        where
            R: tokio::io::AsyncRead + Unpin,
            W: super::StatefulClientWrite,
            BR: super::StatefulBackendRead,
            BW: tokio::io::AsyncWrite + Unpin,
        {
            let mut ctx = super::StatefulLoopContext {
                client_stream: super::BufferedClientStream::new(client_reader),
                client_write,
                command_reader: super::StatefulCommandReader::new(),
                backend_write_buf: Vec::with_capacity(4096),
                state,
                backend_id,
                quit_state: super::QuitState::Active,
                transfer_mode: super::super::PassthroughTransferMode::Buffered,
                current_reply_bytes: 0,
            };

            let burst_result = self
                .run_active_burst(
                    &mut ctx,
                    super::IdleParking::Disabled,
                    None,
                    &mut backend_read,
                    &mut backend_write,
                    None,
                )
                .await;

            ctx.state
                .flush_byte_deltas_for_session(self, ctx.backend_id);

            let exit = match burst_result? {
                super::ActiveBurstExit::SessionExit(exit) => exit,
                super::ActiveBurstExit::Idle => {
                    unreachable!("unlendable stateful loop cannot park")
                }
            };

            let disposition = exit.disposition();
            Ok(StatefulLoopResult::new(
                ctx.state.into_metrics(),
                disposition,
            ))
        }
    }

    fn test_session() -> ClientSession {
        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(AuthHandler::new(None, None).unwrap());
        let metrics = MetricsCollector::new(1);
        ClientSession::builder(
            ClientAddress::from(addr),
            buffer_pool,
            auth_handler,
            metrics,
        )
        .build()
    }

    #[derive(Clone, Debug)]
    enum PipelineCommand {
        Date,
        SyntaxError,
        Oversized,
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn prop_compressed_stateful_pipeline_orders_mixed_local_errors(
            extra in prop::collection::vec(prop_oneof![
                Just(PipelineCommand::Date), Just(PipelineCommand::SyntaxError), Just(PipelineCommand::Oversized),
            ], 0..8),
            oversized_len in 511usize..800,
            reader_capacity in prop_oneof![1usize..32, Just(511), Just(512)],
        ) {
            let mut commands = vec![PipelineCommand::Date, PipelineCommand::SyntaxError, PipelineCommand::Oversized];
            commands.extend(extra);
            commands.push(PipelineCommand::Date);
            let mut wire = Vec::new();
            let mut expected = Vec::new();
            let mut backend_count = 0;
            for command in commands {
                match command {
                    PipelineCommand::Date => {
                        wire.extend_from_slice(b"DATE\r\n");
                        expected.extend_from_slice(format!("111 {backend_count:014}\r\n").as_bytes());
                        backend_count += 1;
                    }
                    PipelineCommand::SyntaxError => {
                        wire.extend_from_slice(b"\r\n");
                        expected.extend_from_slice(crate::protocol::COMMAND_SYNTAX_ERROR_RESPONSE);
                    }
                    PipelineCommand::Oversized => {
                        wire.extend(std::iter::repeat_n(b'X', oversized_len));
                        wire.extend_from_slice(b"\r\n");
                        expected.extend_from_slice(crate::protocol::COMMAND_TOO_LONG);
                    }
                }
            }
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let actual = runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    use tokio::io::AsyncReadExt;
                    let session = test_session();
                    let (mut client, proxy_client) = tokio::io::duplex(16_384);
                    let (backend, proxy_backend) = tokio::io::duplex(16_384);
                    let mut backend = crate::compression::DecompressStream::new(backend);
                    let proxy_backend = crate::compression::DecompressStream::new(proxy_backend);
                    let (client_read, client_write) = tokio::io::split(proxy_client);
                    let (backend_read, backend_write) = tokio::io::split(proxy_backend);
                    let proxy = tokio::spawn(async move {
                        session.run_stateful_proxy_loop(
                            BufReader::with_capacity(reader_capacity, client_read), client_write,
                            backend_read, backend_write, SessionLoopState::new(false), BackendId::from_index(0),
                        ).await
                    });
                    let client_exchange = async {
                        client.write_all(&wire).await.unwrap();
                        let mut actual = vec![0; expected.len()];
                        client.read_exact(&mut actual).await.unwrap();
                        drop(client);
                        actual
                    };
                    let backend_exchange = async {
                        for index in 0..backend_count {
                            let mut command = [0; 6];
                            backend.read_exact(&mut command).await.unwrap();
                            assert_eq!(&command, b"DATE\r\n");
                            backend.write_all(format!("111 {index:014}\r\n").as_bytes()).await.unwrap();
                            backend.flush().await.unwrap();
                        }
                    };
                    let (actual, ()) = tokio::join!(client_exchange, backend_exchange);
                    let result = proxy.await.unwrap().unwrap();
                    assert_eq!(result.disposition(), super::StatefulExitDisposition::RetireClient);
                    actual
                }).await.expect("mixed compressed pipeline stalled")
            });
            prop_assert_eq!(actual, expected);
        }

        #[test]
        fn prop_stateful_multiline_output_survives_client_readiness_during_backpressure(
            first_case in 0usize..5,
            first_body_len in 0usize..4096,
            second_case in 0usize..5,
            second_body_len in 0usize..4096,
            accepted_prefix in 1usize..64,
            backend_read_cap in 1usize..65,
            reader_capacity in prop_oneof![1usize..40, Just(511), Just(512)],
        ) {
            let (first_request, first_response) =
                crate::session::multiline_framing::framing_pipeline_fixture(first_case, first_body_len);
            let (second_request, second_response) =
                crate::session::multiline_framing::framing_pipeline_fixture(second_case, second_body_len);
            let expected = [
                first_response.as_slice(),
                crate::protocol::COMMAND_SYNTAX_ERROR_RESPONSE,
                second_response.as_slice(),
            ].concat();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            for compressed_backend in [false, true] {
                let backend_first_request = first_request.clone();
                let backend_second_request = second_request.clone();
                let backend_first_response = first_response.clone();
                let backend_second_response = second_response.clone();
                let (keep_backend_open_tx, keep_backend_open_rx) =
                    tokio::sync::oneshot::channel();
                runtime.block_on(async {
                    tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    let session = test_session();
                    let (mut client, proxy_client) = tokio::io::duplex(16_384);
                    let (backend, proxy_backend) = tokio::io::duplex(16_384);
                    let (backend, proxy_backend): (
                        Box<dyn crate::stream::AsyncStream>,
                        Box<dyn crate::stream::AsyncStream>,
                    ) = if compressed_backend {
                        (
                            Box::new(crate::compression::DecompressStream::new(backend)),
                            Box::new(crate::compression::DecompressStream::new(proxy_backend)),
                        )
                    } else {
                        (Box::new(backend), Box::new(proxy_backend))
                    };
                    let backend_task = tokio::spawn(async move {
                        let (backend_read, mut backend_write) = tokio::io::split(backend);
                        let mut reader = BufReader::new(backend_read);
                        let mut command = Vec::new();
                        reader.read_until(b'\n', &mut command).await.unwrap();
                        assert_eq!(command, backend_first_request);
                        backend_write
                            .write_all(&backend_first_response)
                            .await
                            .unwrap();
                        backend_write.flush().await.unwrap();
                        command.clear();
                        reader.read_until(b'\n', &mut command).await.unwrap();
                        assert_eq!(command, backend_second_request);
                        backend_write
                            .write_all(&backend_second_response)
                            .await
                            .unwrap();
                        backend_write.flush().await.unwrap();
                        let _ = keep_backend_open_rx.await;
                    });

                    let partial = Arc::new(Notify::new());
                    let complete = Arc::new(Notify::new());
                    let writer = GateWriter::with_first_accept_limit(
                        expected.len(),
                        Arc::clone(&partial),
                        Arc::clone(&complete),
                        Some(accepted_prefix),
                    );
                    let writer_control = writer.control();
                    let (proxy_client_read, _) = tokio::io::split(proxy_client);
                    let (backend_read, backend_write) = tokio::io::split(proxy_backend);
                    let backend_read_cap =
                        backend_read_cap.min((first_response.len() / 2).max(1));
                    let backend_read = ReadCap::new(backend_read, backend_read_cap);
                    let proxy = tokio::spawn(async move {
                        session.run_stateful_proxy_loop(
                            BufReader::with_capacity(reader_capacity, proxy_client_read),
                            writer,
                            backend_read,
                            backend_write,
                            SessionLoopState::new(false),
                            BackendId::from_index(0),
                        ).await
                    });

                    client.write_all(&first_request).await.unwrap();
                    tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        writer_control.partial.notified(),
                    ).await.expect("first backend response did not reach gated writer");

                    // These bytes become readable while the first response write
                    // is suspended; completing that response must retain priority.
                    client.write_all(b"\r\n").await.unwrap();
                    client.write_all(&second_request).await.unwrap();
                    writer_control.release();

                    tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        writer_control.complete.notified(),
                    ).await.expect("ordered multiline output did not finish");
                    assert_eq!(writer_control.bytes(), expected);
                    drop(client);
                    let result = tokio::time::timeout(std::time::Duration::from_secs(5), proxy)
                        .await.expect("stateful proxy did not stop")
                        .expect("stateful proxy task panicked")
                        .expect("stateful proxy failed");
                    assert_eq!(result.disposition(), super::StatefulExitDisposition::RetireClient);
                    let _ = keep_backend_open_tx.send(());
                    backend_task.await.unwrap();
                    })
                    .await
                    .expect("gated multiline property stalled");
                });
            }
        }
    }

    #[test]
    fn stateful_session_exit_never_assumes_reader_state_is_reset() {
        assert_eq!(
            super::StatefulSessionExit::ClientDisconnected.disposition(),
            super::StatefulExitDisposition::RetireClient
        );

        assert_eq!(
            super::StatefulSessionExit::ClientReadError.disposition(),
            super::StatefulExitDisposition::RetireClient
        );
        assert_eq!(
            super::StatefulSessionExit::ClientRequestedQuit.disposition(),
            super::StatefulExitDisposition::RetireClient
        );
        assert_eq!(
            super::StatefulSessionExit::BackendDisconnected.disposition(),
            super::StatefulExitDisposition::RetireBackend
        );
        assert_eq!(
            super::StatefulSessionExit::BackendReadError.disposition(),
            super::StatefulExitDisposition::RetireBackend
        );
    }

    struct ReadCap<R> {
        inner: R,
        max_read: usize,
    }

    impl<R> ReadCap<R> {
        fn new(inner: R, max_read: usize) -> Self {
            assert!(max_read > 0);
            Self { inner, max_read }
        }
    }

    impl<R: AsyncRead + Unpin> AsyncRead for ReadCap<R> {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let this = self.get_mut();
            let cap = this.max_read.min(buf.remaining());
            if cap == 0 {
                return Poll::Ready(Ok(()));
            }

            let (result, read) = {
                let unfilled = buf.initialize_unfilled_to(cap);
                let mut limited = ReadBuf::new(unfilled);
                let result = Pin::new(&mut this.inner).poll_read(cx, &mut limited);
                let read = if matches!(&result, Poll::Ready(Ok(()))) {
                    limited.filled().len()
                } else {
                    0
                };
                (result, read)
            };
            match result {
                Poll::Ready(Ok(())) => {
                    buf.advance(read);
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
                Poll::Pending => Poll::Pending,
            }
        }
    }

    impl<R: AsyncRead + Unpin> super::StatefulBackendRead for ReadCap<R> {}

    struct GateWriterState {
        bytes: Vec<u8>,
        blocked: bool,
        first_write: bool,
        waker: Option<Waker>,
    }

    struct GateWriter {
        state: Arc<Mutex<GateWriterState>>,
        partial: Arc<Notify>,
        complete: Arc<Notify>,
        expected_len: usize,
        first_accept_limit: Option<usize>,
    }

    impl GateWriter {
        fn new(expected_len: usize, partial: Arc<Notify>, complete: Arc<Notify>) -> Self {
            Self::with_first_accept_limit(expected_len, partial, complete, None)
        }

        fn with_first_accept_limit(
            expected_len: usize,
            partial: Arc<Notify>,
            complete: Arc<Notify>,
            first_accept_limit: Option<usize>,
        ) -> Self {
            Self {
                state: Arc::new(Mutex::new(GateWriterState {
                    bytes: Vec::new(),
                    blocked: false,
                    first_write: true,
                    waker: None,
                })),
                partial,
                complete,
                expected_len,
                first_accept_limit,
            }
        }

        fn release(&self) {
            let waker = {
                let mut state = self.state.lock().expect("writer mutex poisoned");
                state.blocked = false;
                state.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }

        fn bytes(&self) -> Vec<u8> {
            self.state
                .lock()
                .expect("writer mutex poisoned")
                .bytes
                .clone()
        }

        fn control(&self) -> Self {
            Self {
                state: Arc::clone(&self.state),
                partial: Arc::clone(&self.partial),
                complete: Arc::clone(&self.complete),
                expected_len: self.expected_len,
                first_accept_limit: self.first_accept_limit,
            }
        }
    }

    impl super::StatefulClientWrite for GateWriter {}

    impl AsyncWrite for GateWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            let mut state = this.state.lock().expect("writer mutex poisoned");
            if state.blocked {
                state.waker = Some(cx.waker().clone());
                drop(state);
                this.partial.notify_one();
                return Poll::Pending;
            }

            if state.first_write && !bytes.is_empty() {
                let accepted = this
                    .first_accept_limit
                    .unwrap_or_else(|| (bytes.len() / 2).max(1))
                    .min(bytes.len());
                state.bytes.extend_from_slice(&bytes[..accepted]);
                state.first_write = false;
                state.blocked = true;
                return Poll::Ready(Ok(accepted));
            }

            state.bytes.extend_from_slice(bytes);
            let complete = state.bytes.len() >= this.expected_len;
            drop(state);
            if complete {
                this.complete.notify_one();
            }
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn compressed_stateful_request_flushes_a_partial_window() {
        use tokio::io::AsyncReadExt;
        let session = test_session();
        let (mut client, proxy_client) = tokio::io::duplex(4096);
        let (backend, proxy_backend) = tokio::io::duplex(4096);
        let mut backend = crate::compression::DecompressStream::new(backend);
        let proxy_backend = crate::compression::DecompressStream::new(proxy_backend);
        let (client_read, client_write) = tokio::io::split(proxy_client);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend);
        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    BufReader::new(client_read),
                    client_write,
                    backend_read,
                    backend_write,
                    SessionLoopState::new(false),
                    BackendId::from_index(0),
                )
                .await
        });
        for commands in [b"DATE\r\n".as_slice(), b"DATE\r\nDA".as_slice()] {
            client.write_all(commands).await.unwrap();
            let mut command = [0; 6];
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                backend.read_exact(&mut command),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(&command, b"DATE\r\n");
            backend.write_all(b"111 ready\r\n").await.unwrap();
            backend.flush().await.unwrap();
            let mut reply = [0; 11];
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                client.read_exact(&mut reply),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(&reply, b"111 ready\r\n");
        }
        drop(client);
        let _ = proxy.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn malformed_client_lines_wait_for_prior_backend_replies() {
        use tokio::io::AsyncReadExt;
        for invalid in [
            b"\r\n".to_vec(),
            [vec![b'X'; 600], b"\r\n".to_vec()].concat(),
        ] {
            let session = test_session();
            let (mut client, proxy_client) = tokio::io::duplex(4096);
            let (backend, proxy_backend) = tokio::io::duplex(4096);
            let (mut backend_read, mut backend_write) = tokio::io::split(backend);
            let (client_read, client_write) = tokio::io::split(proxy_client);
            let (proxy_backend_read, proxy_backend_write) = tokio::io::split(proxy_backend);
            let proxy = tokio::spawn(async move {
                session
                    .run_stateful_proxy_loop(
                        BufReader::new(client_read),
                        client_write,
                        proxy_backend_read,
                        proxy_backend_write,
                        SessionLoopState::new(false),
                        BackendId::from_index(0),
                    )
                    .await
            });
            client.write_all(b"DATE\r\n").await.unwrap();
            let mut command = [0; 6];
            backend_read.read_exact(&mut command).await.unwrap();
            assert_eq!(&command, b"DATE\r\n");
            client.write_all(&invalid).await.unwrap();
            // No backend reply has been emitted, so no later local reply is ready.
            let mut first = [0; 1];
            assert!(
                tokio::time::timeout(
                    std::time::Duration::from_millis(50),
                    client.read_exact(&mut first)
                )
                .await
                .is_err()
            );
            backend_write.write_all(b"111 earlier\r\n").await.unwrap();
            let expected_error: &[u8] = if invalid.len() > 512 {
                crate::protocol::COMMAND_TOO_LONG
            } else {
                crate::protocol::COMMAND_SYNTAX_ERROR_RESPONSE
            };
            let expected = [b"111 earlier\r\n".as_slice(), expected_error].concat();
            let mut actual = vec![0; expected.len()];
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                client.read_exact(&mut actual),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(actual, expected);
            drop(client);
            let _ = proxy.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn backend_output_is_not_cancelled_by_ready_client_input() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);
        let first_response = b"111 first\r\n";
        let second_response = b"111 second\r\n";
        let expected = [first_response.as_slice(), second_response.as_slice()].concat();

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);
        client_end.write_all(b"DATE\r\n").await.unwrap();

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            for response in [first_response.as_slice(), second_response.as_slice()] {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                backend_write.write_all(response).await.unwrap();
            }
        });

        let partial = Arc::new(Notify::new());
        let complete = Arc::new(Notify::new());
        let writer = GateWriter::new(expected.len(), Arc::clone(&partial), Arc::clone(&complete));
        let writer_control = writer.control();
        let (proxy_client_read, _) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    client_reader,
                    writer,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        writer_control.partial.notified().await;
        client_end.write_all(b"DATE\r\n").await.unwrap();
        writer_control.release();

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            writer_control.complete.notified(),
        )
        .await
        .expect("backend output did not complete");
        assert_eq!(writer_control.bytes(), expected);

        drop(client_end);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("stateful proxy did not stop")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        backend.await.unwrap();
    }

    #[tokio::test]
    async fn upstream_window_releases_two_commands_before_backend_replies() {
        let session = test_session();
        let state = SessionLoopState::new(false);
        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut first = String::new();
            let mut second = String::new();
            reader.read_line(&mut first).await.unwrap();
            reader.read_line(&mut second).await.unwrap();
            assert_eq!(first, "DATE\r\n");
            assert_eq!(second, "DATE\r\n");
            backend_write
                .write_all(b"111 first\r\n111 second\r\n")
                .await
                .unwrap();
        });

        client_end.write_all(b"DATE\r\nDATE\r\n").await.unwrap();
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);
        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    client_reader,
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    BackendId::from_index(0),
                )
                .await
        });

        let mut responses = [0u8; b"111 first\r\n111 second\r\n".len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            tokio::io::AsyncReadExt::read_exact(&mut client_end, &mut responses),
        )
        .await
        .expect("client did not receive both ordered replies")
        .unwrap();
        assert_eq!(&responses, b"111 first\r\n111 second\r\n");

        drop(client_end);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("stateful proxy did not stop")
            .expect("stateful proxy task panicked");
        backend.await.unwrap();
    }

    #[tokio::test]
    async fn test_client_disconnect_returns_metrics() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false); // auth disabled → unrestricted access

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        // Backend echo: read and respond
        let echo = tokio::spawn(async move {
            let mut backend_end = backend_end;
            let mut buf = [0u8; 4096];
            loop {
                match tokio::io::AsyncReadExt::read(&mut backend_end, &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let _ = backend_end.write_all(b"200 ok\r\n").await;
                    }
                }
            }
        });

        // Client sends a command then closes
        client_end.write_all(b"LIST\r\n").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(client_end);

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.run_stateful_proxy_loop(
                client_reader,
                proxy_client_write,
                backend_read,
                backend_write,
                state,
                backend_id,
            ),
        )
        .await
        .expect("test timed out")
        .unwrap();

        echo.abort();

        assert!(
            result.client_to_backend.as_u64() > 0,
            "Should have forwarded client bytes: {}",
            result.client_to_backend.as_u64()
        );
    }

    #[tokio::test]
    async fn test_backend_disconnect_returns_metrics() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        // Drop backend immediately → EOF
        drop(backend_end);

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.run_stateful_proxy_loop(
                client_reader,
                proxy_client_write,
                backend_read,
                backend_write,
                state,
                backend_id,
            ),
        )
        .await
        .expect("test timed out")
        .unwrap();

        // No data was exchanged
        assert_eq!(result.client_to_backend.as_u64(), 0);
        assert_eq!(result.backend_to_client.as_u64(), 0);

        drop(client_end);
    }

    #[tokio::test]
    async fn test_auth_disabled_skips_auth_check() {
        use tokio::io::AsyncReadExt;

        let session = test_session(); // auth disabled by default (None, None)
        let metrics = session.metrics.clone();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false); // auth disabled

        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let mut backend_end = backend_end;
            let mut buf = [0u8; 4096];
            let mut total = 0usize;
            loop {
                match backend_end.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => total += n,
                }
            }
            total
        });

        let (client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let expected = [
            b"502 Authentication not supported\r\n".as_slice(),
            b"502 Authentication not supported\r\n".as_slice(),
            b"502 Authentication not supported\r\n".as_slice(),
            b"502 Authentication not supported\r\n".as_slice(),
            b"502 Authentication not supported\r\n".as_slice(),
        ]
        .concat();

        let commands = b"AUTHINFO PASS anything\r\n\
                      AUTHINFO GENERIC plain\r\n\
                      AUTHINFO USER test\r\n\
                      AUTHINFO PASS anything\r\n\
                      AUTHINFO USER other\r\n";
        let expected_len = expected.len();
        let client_task = tokio::spawn(async move {
            client_write.write_all(commands).await.unwrap();
            client_write.shutdown().await.unwrap();

            let mut client_read = client_read;
            let mut actual = vec![0u8; expected_len];
            client_read.read_exact(&mut actual).await.unwrap();
            let mut trailing = [0u8; 1];
            assert_eq!(client_read.read(&mut trailing).await.unwrap(), 0);
            actual
        });

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.run_stateful_proxy_loop(
                client_reader,
                proxy_client_write,
                backend_read,
                backend_write,
                state,
                backend_id,
            ),
        )
        .await
        .expect("test timed out")
        .unwrap();

        let actual = tokio::time::timeout(std::time::Duration::from_secs(5), client_task)
            .await
            .expect("client read timed out")
            .unwrap();

        assert_eq!(actual, expected);
        assert_eq!(backend.await.unwrap(), 0);
        assert_eq!(result.client_to_backend.as_u64(), 0);
        assert_eq!(result.backend_to_client.as_u64(), 0);
        assert_eq!(session.username(), None);

        let snapshot = metrics.snapshot(None);
        assert_eq!(snapshot.backend_stats[0].bytes_sent.as_u64(), 0);
        assert_eq!(snapshot.backend_stats[0].bytes_received.as_u64(), 0);
        let user_sent: u64 = snapshot
            .user_stats
            .iter()
            .map(|u| u.bytes_sent.as_u64())
            .sum();
        let user_received: u64 = snapshot
            .user_stats
            .iter()
            .map(|u| u.bytes_received.as_u64())
            .sum();
        assert_eq!(user_sent, commands.len() as u64);
        assert_eq!(user_received, expected.len() as u64);
    }

    #[tokio::test]
    async fn stateful_auth_disabled_orders_pipelined_auth_and_capabilities_after_backend_reply() {
        use tokio::io::AsyncReadExt;

        let session = test_session();
        let metrics = session.metrics.clone();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");

            // Give the proxy time to process the pipelined local commands before replying.
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            backend_write
                .write_all(b"111 20260526101010\r\n")
                .await
                .unwrap();
            backend_write.flush().await.unwrap();

            let mut unexpected = String::new();
            reader.read_line(&mut unexpected).await.unwrap();
            assert!(
                unexpected.is_empty(),
                "local AUTHINFO/CAPABILITIES must not reach backend: {unexpected:?}"
            );
        });

        let (mut client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let expected = [
            b"111 20260526101010\r\n".as_slice(),
            b"502 Authentication not supported\r\n".as_slice(),
            b"502 Authentication not supported\r\n".as_slice(),
            b"502 Authentication not supported\r\n".as_slice(),
            crate::session::backend::capabilities_without_authinfo_response(),
        ]
        .concat();
        let expected_len = expected.len();
        let client_input = b"DATE\r\n\
                      AUTHINFO USER test\r\n\
                      AUTHINFO PASS anything\r\n\
                      AUTHINFO USER bob\r\n\
                      CAPABILITIES\r\n";

        let client_task = tokio::spawn(async move {
            client_write.write_all(client_input).await.unwrap();
            client_write.shutdown().await.unwrap();

            let mut actual = vec![0u8; expected_len];
            client_read.read_exact(&mut actual).await.unwrap();
            let mut trailing = [0u8; 1];
            assert_eq!(client_read.read(&mut trailing).await.unwrap(), 0);
            actual
        });

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.run_stateful_proxy_loop(
                BufReader::new(proxy_client_read),
                proxy_client_write,
                backend_read,
                backend_write,
                state,
                backend_id,
            ),
        )
        .await
        .expect("test timed out")
        .unwrap();

        backend.await.unwrap();
        let actual = tokio::time::timeout(std::time::Duration::from_secs(5), client_task)
            .await
            .expect("client read timed out")
            .unwrap();

        assert_eq!(actual, expected);
        assert_eq!(result.client_to_backend.as_u64(), b"DATE\r\n".len() as u64);
        assert_eq!(
            result.backend_to_client.as_u64(),
            b"111 20260526101010\r\n".len() as u64
        );
        assert_eq!(session.username(), None);

        let snapshot = metrics.snapshot(None);
        assert_eq!(
            snapshot.backend_stats[0].bytes_sent.as_u64(),
            b"DATE\r\n".len() as u64
        );
        assert_eq!(
            snapshot.backend_stats[0].bytes_received.as_u64(),
            b"111 20260526101010\r\n".len() as u64
        );
        let user_sent: u64 = snapshot
            .user_stats
            .iter()
            .map(|u| u.bytes_sent.as_u64())
            .sum();
        let user_received: u64 = snapshot
            .user_stats
            .iter()
            .map(|u| u.bytes_received.as_u64())
            .sum();
        assert_eq!(user_sent, client_input.len() as u64);
        assert_eq!(user_received, expected.len() as u64);
    }

    #[tokio::test]
    async fn test_stateful_loop_forwards_non_utf8_command_bytes() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);
        let command = b"XFOO \xff\r\n";

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);
        let (captured_tx, captured_rx) = tokio::sync::oneshot::channel();

        let backend = tokio::spawn(async move {
            let mut backend_end = backend_end;
            let mut buf = [0u8; 64];
            let n = tokio::io::AsyncReadExt::read(&mut backend_end, &mut buf)
                .await
                .unwrap();
            let _ = captured_tx.send(buf[..n].to_vec());
        });

        client_end.write_all(command).await.unwrap();
        drop(client_end);

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.run_stateful_proxy_loop(
                client_reader,
                proxy_client_write,
                backend_read,
                backend_write,
                state,
                backend_id,
            ),
        )
        .await
        .expect("test timed out")
        .unwrap();

        backend.await.unwrap();

        assert_eq!(captured_rx.await.unwrap(), command);
        assert_eq!(result.client_to_backend.as_u64(), command.len() as u64);
    }

    #[tokio::test]
    async fn exhaustive_command_partitions_and_eof_agree_across_both_readers() {
        use super::super::pipeline::RequestBatch;
        use super::{BufferedClientStream, StatefulClientLine, StatefulCommandReader};

        // Each set bit ends a transport read. No command parsing in the reader.
        #[derive(Clone, Copy)]
        struct Partition<'a> {
            input: &'a [u8],
            cuts: u32,
        }
        impl AsyncRead for Partition<'_> {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                let count = (self.cuts.trailing_zeros() as usize + 1)
                    .min(self.input.len())
                    .min(buf.remaining());
                let (part, rest) = self.input.split_at(count);
                buf.put_slice(part);
                self.input = rest;
                self.cuts >>= count;
                Poll::Ready(Ok(()))
            }
        }

        let session = test_session();
        let mut batch = RequestBatch::new();
        let mut scratch = [0; 512];
        let mut checked = 0;
        // RFC 3977 section 3.1 defines a command line. Rejecting one
        // must preserve the next command. A partial last line is EOF.
        for (first, verb) in [
            (b"DATE\r\n".as_slice(), Some(b"DATE".as_slice())),
            (b"BODY\r\n", Some(b"BODY")),
            (b"\r\n", None),
            (b"DATE\n", None),
            (b"D\rE\r\n", None),
            (b"D\0E\r\n", None),
        ] {
            let wire = [first, b"QUIT\r\n"].concat();
            for end in 0..=wire.len() {
                for cuts in 0..1u32 << end.saturating_sub(1) {
                    let source = Partition {
                        input: &wire[..end],
                        cuts,
                    };
                    let mut buffered = BufReader::new(source);
                    let mut input = BufferedClientStream::new(BufReader::new(source));
                    let mut stateful = StatefulCommandReader::new();
                    let expected = [(first.len(), verb), (wire.len(), Some(b"QUIT".as_slice()))]
                        .into_iter()
                        .filter(|(len, _)| *len <= end)
                        .map(|(_, verb)| verb)
                        .collect::<Vec<_>>();
                    let mut got = Vec::new();
                    for _ in 0..=expected.len() {
                        session
                            .read_command_batch(&mut buffered, &mut scratch, &mut batch)
                            .await
                            .unwrap();
                        assert!(!batch.is_first_oversized() && !batch.is_trailing_oversized());
                        if batch.is_empty() {
                            break;
                        }
                        for i in 0..batch.len() {
                            got.push(Some(batch.context(i).request().verb().to_vec()));
                        }
                        if let Some(request) = batch.trailing_context() {
                            got.push(Some(request.verb().to_vec()));
                        }
                        if batch.is_first_invalid() || batch.is_trailing_invalid() {
                            got.push(None);
                        }
                    }
                    assert_eq!(
                        got.iter().map(Option::as_deref).collect::<Vec<_>>(),
                        expected,
                        "first={first:?} end={end} cuts={cuts}"
                    );
                    for want in expected {
                        let line = stateful.read_next(&mut input).await.unwrap();
                        match (line, want) {
                            (StatefulClientLine::Ready(request), Some(verb)) => {
                                assert_eq!(request.verb(), verb)
                            }
                            (StatefulClientLine::Invalid { wire_len }, None) => {
                                assert_eq!(wire_len, first.len())
                            }
                            _ => panic!("first={first:?} end={end} cuts={cuts}"),
                        }
                    }
                    assert!(matches!(
                        stateful.read_next(&mut input).await.unwrap(),
                        StatefulClientLine::Eof
                    ));
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 2 * 4096 + 256 + 3 * 2048);
    }

    #[tokio::test]
    async fn both_command_readers_preserve_the_next_request_at_the_wire_limit() {
        use super::super::pipeline::RequestBatch;
        use super::{BufferedClientStream, StatefulClientLine, StatefulCommandReader};
        use crate::protocol::RequestKind;
        let session = test_session();
        let mut batch = RequestBatch::new();
        let mut scratch = [0; 512];
        // RFC 3977 §3.1 permits 497 argument octets and 512 octets in all.
        for len in [511, 512, 513, 1025] {
            let mut line = b"XARTICLEINFO ".to_vec();
            line.resize(len - 2, b'x');
            line.extend_from_slice(b"\r\n");
            let wire = [line.as_slice(), b"BODY <next@example>\r\n"].concat();
            for split in 1..=len {
                let mut reader = BufReader::with_capacity(split, wire.as_slice());
                session
                    .read_command_batch(&mut reader, &mut scratch, &mut batch)
                    .await
                    .unwrap();
                let mut input =
                    BufferedClientStream::new(BufReader::with_capacity(split, &wire[split..]));
                input.reclaim_readahead.extend(&wire[..split]);
                let mut stateful = StatefulCommandReader::new();
                let first = stateful.read_next(&mut input).await.unwrap();
                if len <= 512 {
                    let StatefulClientLine::Ready(request) = first else {
                        panic!("len={len} split={split}")
                    };
                    let trailing = batch.trailing_context().unwrap();
                    assert_eq!(request.verb(), b"XARTICLEINFO");
                    assert_eq!(request.args(), vec![b'x'; len - 15]);
                    assert_eq!(trailing.verb(), request.verb());
                    assert_eq!(trailing.args(), request.args());
                } else {
                    assert!(batch.is_first_oversized());
                    assert!(
                        matches!(first, StatefulClientLine::Oversized { wire_len } if wire_len == len)
                    );
                }
                session
                    .read_command_batch(&mut reader, &mut scratch, &mut batch)
                    .await
                    .unwrap();
                assert_eq!(batch.len(), 1);
                let StatefulClientLine::Ready(next) = stateful.read_next(&mut input).await.unwrap()
                else {
                    panic!("lost next command")
                };
                for request in [&next, batch.context(0).request()] {
                    assert_eq!(request.kind(), RequestKind::Body);
                    assert_eq!(request.args(), b"<next@example>");
                }
                assert!(!stateful.has_pending_input());
            }
        }
    }

    #[tokio::test]
    async fn stateful_command_reader_rejects_oversized_line_without_buffer_growth() {
        let (mut client, proxy_client) = tokio::io::duplex(2048);
        let oversized = vec![b'x'; crate::protocol::MAX_COMMAND_LINE_OCTETS + 100];

        client.write_all(&oversized).await.unwrap();
        client.write_all(b"\nDATE\r\n").await.unwrap();

        let mut reader = super::BufferedClientStream::new(BufReader::new(proxy_client));
        let mut command_reader = super::StatefulCommandReader::new();

        assert!(matches!(
            command_reader.read_next(&mut reader).await.unwrap(),
            super::StatefulClientLine::Oversized { .. }
        ));

        let line = command_reader.read_next(&mut reader).await.unwrap();
        let super::StatefulClientLine::Ready(request) = line else {
            panic!("expected DATE request after oversized line");
        };
        assert_eq!(request.kind(), crate::protocol::RequestKind::Date);
    }

    #[tokio::test]
    async fn stateful_command_reader_drains_oversized_line_across_reads() {
        let (mut client, proxy_client) = tokio::io::duplex(64);
        let mut reader = super::BufferedClientStream::new(BufReader::new(proxy_client));
        let mut command_reader = super::StatefulCommandReader::new();

        let writer = tokio::spawn(async move {
            client
                .write_all(&vec![b'x'; crate::protocol::MAX_COMMAND_LINE_OCTETS + 1])
                .await
                .unwrap();
            client.write_all(b"still oversized").await.unwrap();
            client.write_all(b"\nHELP\r\n").await.unwrap();
        });

        assert!(matches!(
            command_reader.read_next(&mut reader).await.unwrap(),
            super::StatefulClientLine::Oversized { .. }
        ));

        let line = command_reader.read_next(&mut reader).await.unwrap();
        let super::StatefulClientLine::Ready(request) = line else {
            panic!("expected HELP request after drained oversized line");
        };
        assert_eq!(request.kind(), crate::protocol::RequestKind::Help);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn stateful_command_reader_rejects_malformed_framing_and_unterminated_eof() {
        let (mut client, proxy_client) = tokio::io::duplex(2048);
        client
            .write_all(b"DATE\nDATE\rFOO\r\nDATE\0\r\nHELP\r\nDATE")
            .await
            .unwrap();
        drop(client);

        let mut reader = super::BufferedClientStream::new(BufReader::new(proxy_client));
        let mut command_reader = super::StatefulCommandReader::new();

        for expected in ["bare LF", "embedded CR", "embedded NUL"] {
            assert!(
                matches!(
                    command_reader.read_next(&mut reader).await.unwrap(),
                    super::StatefulClientLine::Invalid { .. }
                ),
                "expected invalid line for {expected}"
            );
        }

        let line = command_reader.read_next(&mut reader).await.unwrap();
        let super::StatefulClientLine::Ready(request) = line else {
            panic!("expected HELP request after malformed lines");
        };
        assert_eq!(request.kind(), crate::protocol::RequestKind::Help);

        assert!(matches!(
            command_reader.read_next(&mut reader).await.unwrap(),
            super::StatefulClientLine::Eof
        ));
    }

    #[tokio::test]
    async fn stateful_loop_rejects_oversized_command_then_handles_next_command() {
        let session = test_session();
        let metrics = session.metrics.clone();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();

            while reader.read_line(&mut line).await.unwrap() > 0 {
                if line.eq_ignore_ascii_case("DATE\r\n") {
                    backend_write
                        .write_all(b"111 20260526101010\r\n")
                        .await
                        .unwrap();
                    break;
                }
                line.clear();
            }
        });

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let session_task = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    client_reader,
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
                .unwrap()
        });

        let oversized = vec![b'x'; crate::protocol::MAX_COMMAND_LINE_OCTETS + 100];
        client_end.write_all(&oversized).await.unwrap();
        client_end.write_all(b"\r\nDATE\r\n").await.unwrap();

        let mut client_reader = BufReader::new(client_end);
        let mut line = String::new();

        client_reader.read_line(&mut line).await.unwrap();
        assert_eq!(line, "501 Command too long\r\n");

        line.clear();
        client_reader.read_line(&mut line).await.unwrap();
        assert_eq!(line, "111 20260526101010\r\n");

        drop(client_reader);
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), session_task)
            .await
            .expect("stateful loop timed out")
            .unwrap();

        backend.await.unwrap();
        assert_eq!(result.client_to_backend.as_u64(), b"DATE\r\n".len() as u64);
        assert_eq!(
            result.backend_to_client.as_u64(),
            "111 20260526101010\r\n".len() as u64
        );
        let snapshot = metrics.snapshot(None);
        assert_eq!(
            snapshot.backend_stats[0].bytes_sent.as_u64(),
            b"DATE\r\n".len() as u64
        );
        assert_eq!(
            snapshot.backend_stats[0].bytes_received.as_u64(),
            "111 20260526101010\r\n".len() as u64
        );
        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        assert_eq!(
            anon.bytes_sent.as_u64(),
            (oversized.len() + b"\r\nDATE\r\n".len()) as u64
        );
        assert_eq!(
            anon.bytes_received.as_u64(),
            (crate::protocol::COMMAND_TOO_LONG.len() + "111 20260526101010\r\n".len()) as u64
        );
    }

    #[tokio::test]
    async fn test_byte_accumulation() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false).with_initial_bytes(100, 200);

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let echo = tokio::spawn(async move {
            let mut backend_end = backend_end;
            let mut buf = [0u8; 4096];
            loop {
                match tokio::io::AsyncReadExt::read(&mut backend_end, &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let _ = backend_end.write_all(b"200 ok\r\n").await;
                    }
                }
            }
        });

        client_end.write_all(b"LIST\r\n").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drop(client_end);

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.run_stateful_proxy_loop(
                client_reader,
                proxy_client_write,
                backend_read,
                backend_write,
                state,
                backend_id,
            ),
        )
        .await
        .expect("test timed out")
        .unwrap();

        echo.abort();

        // Initial bytes + forwarded bytes
        assert!(
            result.client_to_backend.as_u64() >= 100 + b"LIST\r\n".len() as u64,
            "c2b should include initial + forwarded: {}",
            result.client_to_backend.as_u64()
        );
        assert!(
            result.backend_to_client.as_u64() >= 200,
            "b2c should include at least initial bytes: {}",
            result.backend_to_client.as_u64()
        );
    }

    #[tokio::test]
    async fn stateful_quit_is_local_and_stops_forwarding_pipelined_commands() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");
            backend_write
                .write_all(b"111 20260526101010\r\n")
                .await
                .unwrap();
            backend_write.flush().await.unwrap();
            let mut unexpected = String::new();
            reader.read_line(&mut unexpected).await.unwrap();
            assert!(
                unexpected.is_empty(),
                "QUIT or a later command reached backend: {unexpected:?}"
            );
        });

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    client_reader,
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_end
            .write_all(b"DATE\r\nQUIT\r\nDATE\r\n")
            .await
            .unwrap();
        let mut client_reader = BufReader::new(client_end);
        let mut reply = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client_reader.read_line(&mut reply),
        )
        .await
        .expect("timed out reading DATE reply")
        .unwrap();
        assert_eq!(reply, "111 20260526101010\r\n");
        reply.clear();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client_reader.read_line(&mut reply),
        )
        .await
        .expect("timed out reading local QUIT reply")
        .unwrap();
        assert_eq!(reply, "205 Connection closing\r\n");

        let result = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("stateful proxy did not exit after client QUIT")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        backend.await.unwrap();

        assert_eq!(
            result.disposition(),
            super::StatefulExitDisposition::RetireClient
        );
        drop(client_reader);
    }

    #[tokio::test]
    async fn backend_eof_before_prior_reply_completes_retires_backend_after_quit() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");
            backend_write.write_all(b"111 partial").await.unwrap();
            backend_write.flush().await.unwrap();
        });

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    client_reader,
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_end.write_all(b"DATE\r\nQUIT\r\n").await.unwrap();
        let mut client_reader = BufReader::new(client_end);
        let mut reply = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client_reader.read_line(&mut reply),
        )
        .await
        .expect("proxy did not close the client after backend EOF")
        .unwrap();
        assert_eq!(reply, "111 partial");
        reply.clear();
        assert_eq!(client_reader.read_line(&mut reply).await.unwrap(), 0);

        let result = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("stateful proxy did not exit after backend EOF")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        backend.await.unwrap();

        assert_eq!(
            result.disposition(),
            super::StatefulExitDisposition::RetireBackend
        );
    }

    #[tokio::test]
    async fn unexpected_backend_eof_without_quit_retires_backend() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");
            backend_write
                .write_all(b"111 20260526101010\r\n")
                .await
                .unwrap();
            backend_write.flush().await.unwrap();
            // Unexpected EOF without QUIT.
        });

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    client_reader,
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_end.write_all(b"DATE\r\n").await.unwrap();
        let mut client_reader = BufReader::new(client_end);
        let mut reply = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client_reader.read_line(&mut reply),
        )
        .await
        .expect("timed out reading DATE reply")
        .unwrap();
        assert_eq!(reply, "111 20260526101010\r\n");

        let result = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("stateful proxy did not exit on backend EOF")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        backend.await.unwrap();

        assert_eq!(
            result.disposition(),
            super::StatefulExitDisposition::RetireBackend
        );
        drop(client_reader);
    }

    #[tokio::test]
    async fn unauthenticated_quit_replies_205_and_retires_client_without_forwarding() {
        use tokio::io::AsyncReadExt;

        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler =
            Arc::new(AuthHandler::new(Some("user".to_string()), Some("pass".to_string())).unwrap());
        let metrics = MetricsCollector::new(1);
        let session = ClientSession::builder(
            ClientAddress::from(addr),
            buffer_pool,
            auth_handler,
            metrics,
        )
        .build();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(true);

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (mut backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let client_reader = BufReader::new(proxy_client_read);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    client_reader,
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_end.write_all(b"QUIT\r\n").await.unwrap();
        let mut client_reader = BufReader::new(client_end);
        let mut reply = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client_reader.read_line(&mut reply),
        )
        .await
        .expect("timed out reading local QUIT reply")
        .unwrap();
        assert_eq!(reply, "205 Connection closing\r\n");

        let result = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("stateful proxy did not exit on unauthenticated QUIT")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");

        assert_eq!(
            result.disposition(),
            super::StatefulExitDisposition::RetireClient
        );
        let mut forwarded = [0u8; 64];
        let forwarded_len = backend_end.read(&mut forwarded).await.unwrap();
        assert_eq!(
            forwarded_len,
            0,
            "unauthenticated QUIT must not be forwarded to backend: {:?}",
            &forwarded[..forwarded_len]
        );
        drop(client_reader);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unsolicited_backend_bytes_prevent_parking_and_retire_the_session() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let backend = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"200 Mock Ready\r\n").await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                let _ = write_half.write_all(b"200 OK\r\n").await;
                line.clear();
            }
        });

        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut conn_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        conn_guard
            .stream_mut()
            .queue_pending_bytes(b"400 extra\r\n")
            .unwrap();

        let session = test_session();
        let metrics = session.metrics.clone();
        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop_with_guard(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    conn_guard,
                    SessionLoopState::new(false),
                    BackendId::from_index(0),
                )
                .await
        });

        let result = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("stateful loop with pending bytes must not spin when unparkable")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        assert_eq!(result.client_to_backend.as_u64(), 0);
        assert_eq!(result.backend_to_client.as_u64(), 0);
        let snapshot = metrics.snapshot(None);
        assert_eq!(snapshot.backend_stats[0].bytes_sent.as_u64(), 0);
        assert_eq!(snapshot.backend_stats[0].bytes_received.as_u64(), 0);
        drop(client_end);
        backend.await.unwrap();
    }

    #[tokio::test]
    async fn deferred_authinfo_pass_does_not_publish_auth_when_backend_closes_before_reply() {
        use tokio::io::AsyncReadExt;

        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(
            AuthHandler::new(Some("alice".to_string()), Some("secret".to_string())).unwrap(),
        );
        let metrics = MetricsCollector::new(1);
        let connection_stats = crate::metrics::ConnectionStatsAggregator::new();
        let session = Arc::new(
            ClientSession::builder(
                ClientAddress::from(addr),
                buffer_pool,
                auth_handler,
                metrics,
            )
            .with_connection_stats(connection_stats.clone())
            .build(),
        );
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");

            backend_write
                .write_all(b"111 20260526101010\r\n")
                .await
                .unwrap();
            backend_write.flush().await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");

            // Give the proxy loop time to consume the pipelined AUTHINFO PASS
            // and queue its deferred 281 before closing the backend without a reply.
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            backend_write.shutdown().await.unwrap();

            let mut trailing = String::new();
            reader.read_line(&mut trailing).await.unwrap();
            assert!(
                trailing.is_empty(),
                "local AUTHINFO PASS must not reach backend: {trailing:?}"
            );
        });

        let (mut client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy_session = Arc::clone(&session);
        let proxy = tokio::spawn(async move {
            proxy_session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        let first_expected = [
            b"111 20260526101010\r\n".as_slice(),
            crate::protocol::AUTH_REQUIRED,
        ]
        .concat();
        client_write
            .write_all(b"DATE\r\nAUTHINFO USER alice\r\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        let mut first_actual = vec![0u8; first_expected.len()];
        client_read.read_exact(&mut first_actual).await.unwrap();
        assert_eq!(first_actual, first_expected);

        client_write
            .write_all(b"DATE\r\nAUTHINFO PASS secret\r\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        let mut trailing_client_bytes = [0u8; 64];
        let trailing_len = client_read.read(&mut trailing_client_bytes).await.unwrap();
        assert_eq!(
            trailing_len,
            0,
            "281 must not be written when backend closes before second DATE reply: {:?}",
            String::from_utf8_lossy(&trailing_client_bytes[..trailing_len])
        );

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), proxy)
            .await
            .expect("stateful proxy timed out")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        backend.await.unwrap();

        assert_eq!(
            result.disposition(),
            super::StatefulExitDisposition::RetireBackend
        );
        assert_eq!(session.username(), None);
        connection_stats.flush();
        assert_eq!(connection_stats.connection_count("alice"), None);
        drop(client_write);
    }

    #[tokio::test]
    async fn deferred_authinfo_pass_does_not_publish_auth_on_client_write_failure() {
        use tokio::io::AsyncReadExt;

        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(
            AuthHandler::new(Some("alice".to_string()), Some("secret".to_string())).unwrap(),
        );
        let metrics = MetricsCollector::new(1);
        let session = Arc::new(
            ClientSession::builder(
                ClientAddress::from(addr),
                buffer_pool,
                auth_handler,
                metrics,
            )
            .build(),
        );
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let (client_dropped_tx, client_dropped_rx) = tokio::sync::oneshot::channel();
        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");

            backend_write
                .write_all(b"111 20260526101010\r\n")
                .await
                .unwrap();
            backend_write.flush().await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");

            client_dropped_rx.await.unwrap();
            let _ = backend_write.write_all(b"111 20260526101011\r\n").await;
            let _ = backend_write.flush().await;
        });

        let (mut client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy_session = Arc::clone(&session);
        let proxy = tokio::spawn(async move {
            proxy_session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        let first_expected = [
            b"111 20260526101010\r\n".as_slice(),
            crate::protocol::AUTH_REQUIRED,
        ]
        .concat();
        client_write
            .write_all(b"DATE\r\nAUTHINFO USER alice\r\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        let mut first_actual = vec![0u8; first_expected.len()];
        client_read.read_exact(&mut first_actual).await.unwrap();
        assert_eq!(first_actual, first_expected);

        client_write
            .write_all(b"DATE\r\nAUTHINFO PASS secret\r\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        drop(client_read);
        drop(client_write);
        let _ = client_dropped_tx.send(());

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), proxy)
            .await
            .expect("stateful proxy timed out")
            .expect("stateful proxy task panicked");
        backend.await.unwrap();

        assert!(result.is_err());
        assert_eq!(session.username(), None);
    }

    #[tokio::test]
    async fn pipelined_authinfo_user_and_pass_validates_against_pending_state_and_rejects_third_authinfo()
     {
        use tokio::io::AsyncReadExt;

        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(
            AuthHandler::new(Some("alice".to_string()), Some("secret".to_string())).unwrap(),
        );
        let metrics = MetricsCollector::new(1);
        let connection_stats = crate::metrics::ConnectionStatsAggregator::new();
        let session = Arc::new(
            ClientSession::builder(
                ClientAddress::from(addr),
                buffer_pool,
                auth_handler,
                metrics,
            )
            .with_connection_stats(connection_stats.clone())
            .build(),
        );
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend_session = Arc::clone(&session);
        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");

            // Allow pipelined AUTHINFO commands to queue before releasing the DATE reply.
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            assert_eq!(
                backend_session.username(),
                None,
                "auth must not publish before deferred 281 flushes"
            );

            backend_write
                .write_all(b"111 20260526101010\r\n")
                .await
                .unwrap();
            backend_write.flush().await.unwrap();

            let mut trailing = String::new();
            reader.read_line(&mut trailing).await.unwrap();
            assert!(
                trailing.is_empty(),
                "local AUTHINFO commands must not reach backend: {trailing:?}"
            );
        });

        let (mut client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy_session = Arc::clone(&session);
        let proxy = tokio::spawn(async move {
            proxy_session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_write
            .write_all(
                b"DATE\r\nAUTHINFO USER alice\r\nAUTHINFO PASS secret\r\nAUTHINFO USER bob\r\n",
            )
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        let expected = [
            b"111 20260526101010\r\n".as_slice(),
            crate::protocol::AUTH_REQUIRED,
            crate::protocol::AUTH_ACCEPTED,
            crate::protocol::AUTH_ALREADY_AUTHENTICATED,
        ]
        .concat();
        let mut actual = vec![0u8; expected.len()];
        client_read.read_exact(&mut actual).await.unwrap();
        assert_eq!(actual, expected);

        drop(client_read);
        drop(client_write);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), proxy)
            .await
            .expect("stateful proxy timed out")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        backend.await.unwrap();

        assert_eq!(session.username(), Some("alice"));
        assert_eq!(connection_stats.connection_count("alice"), Some(1));
        connection_stats.flush();
        assert_eq!(connection_stats.connection_count("alice"), None);
    }

    #[tokio::test]
    async fn pipelined_authinfo_bad_pass_clears_pending_user_so_next_pass_returns_482() {
        use tokio::io::AsyncReadExt;

        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(
            AuthHandler::new(Some("alice".to_string()), Some("secret".to_string())).unwrap(),
        );
        let metrics = MetricsCollector::new(1);
        let session = Arc::new(
            ClientSession::builder(
                ClientAddress::from(addr),
                buffer_pool,
                auth_handler,
                metrics,
            )
            .build(),
        );
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");

            backend_write
                .write_all(b"111 20260526101010\r\n")
                .await
                .unwrap();
            backend_write.flush().await.unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");

            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            backend_write
                .write_all(b"111 20260526101011\r\n")
                .await
                .unwrap();
            backend_write.flush().await.unwrap();

            let mut trailing = String::new();
            reader.read_line(&mut trailing).await.unwrap();
            assert!(
                trailing.is_empty(),
                "local AUTHINFO commands must not reach backend: {trailing:?}"
            );
        });

        let (mut client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy_session = Arc::clone(&session);
        let proxy = tokio::spawn(async move {
            proxy_session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_write
            .write_all(b"DATE\r\nAUTHINFO USER alice\r\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        let first_expected = [
            b"111 20260526101010\r\n".as_slice(),
            crate::protocol::AUTH_REQUIRED,
        ]
        .concat();
        let mut first_actual = vec![0u8; first_expected.len()];
        client_read.read_exact(&mut first_actual).await.unwrap();
        assert_eq!(first_actual, first_expected);

        client_write
            .write_all(b"DATE\r\nAUTHINFO PASS wrong\r\nAUTHINFO PASS secret\r\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        let second_expected = [
            b"111 20260526101011\r\n".as_slice(),
            crate::protocol::AUTH_FAILED,
            crate::protocol::AUTH_OUT_OF_SEQUENCE,
        ]
        .concat();
        let mut second_actual = vec![0u8; second_expected.len()];
        client_read.read_exact(&mut second_actual).await.unwrap();
        assert_eq!(second_actual, second_expected);

        drop(client_read);
        drop(client_write);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), proxy)
            .await
            .expect("stateful proxy timed out")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        backend.await.unwrap();

        assert_eq!(session.username(), None);
    }

    #[tokio::test]
    async fn pipelined_authinfo_user_and_pass_does_not_publish_auth_when_backend_closes_before_reply()
     {
        use tokio::io::AsyncReadExt;

        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(
            AuthHandler::new(Some("alice".to_string()), Some("secret".to_string())).unwrap(),
        );
        let metrics = MetricsCollector::new(1);
        let connection_stats = crate::metrics::ConnectionStatsAggregator::new();
        let session = Arc::new(
            ClientSession::builder(
                ClientAddress::from(addr),
                buffer_pool,
                auth_handler,
                metrics,
            )
            .with_connection_stats(connection_stats.clone())
            .build(),
        );
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");

            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            backend_write.shutdown().await.unwrap();

            let mut trailing = String::new();
            reader.read_line(&mut trailing).await.unwrap();
            assert!(
                trailing.is_empty(),
                "local AUTHINFO commands must not reach backend: {trailing:?}"
            );
        });

        let (mut client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy_session = Arc::clone(&session);
        let proxy = tokio::spawn(async move {
            proxy_session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_write
            .write_all(b"DATE\r\nAUTHINFO USER alice\r\nAUTHINFO PASS secret\r\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        let mut trailing_client_bytes = [0u8; 64];
        let trailing_len = client_read.read(&mut trailing_client_bytes).await.unwrap();
        assert_eq!(
            trailing_len,
            0,
            "deferred 381/281 must not be written when backend closes before DATE reply: {:?}",
            String::from_utf8_lossy(&trailing_client_bytes[..trailing_len])
        );

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), proxy)
            .await
            .expect("stateful proxy timed out")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        backend.await.unwrap();

        assert_eq!(
            result.disposition(),
            super::StatefulExitDisposition::RetireBackend
        );
        assert_eq!(session.username(), None);
        connection_stats.flush();
        assert_eq!(connection_stats.connection_count("alice"), None);
        drop(client_write);
    }

    #[tokio::test]
    async fn pipelined_repeated_authinfo_user_returns_482_and_preserves_first_username() {
        use tokio::io::AsyncReadExt;

        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(
            AuthHandler::new(Some("alice".to_string()), Some("secret".to_string())).unwrap(),
        );
        let metrics = MetricsCollector::new(1);
        let session = Arc::new(
            ClientSession::builder(
                ClientAddress::from(addr),
                buffer_pool,
                auth_handler,
                metrics,
            )
            .build(),
        );
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, "DATE\r\n");

            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            backend_write
                .write_all(b"111 20260526101010\r\n")
                .await
                .unwrap();
            backend_write.flush().await.unwrap();

            let mut trailing = String::new();
            reader.read_line(&mut trailing).await.unwrap();
            assert!(
                trailing.is_empty(),
                "local AUTHINFO commands must not reach backend: {trailing:?}"
            );
        });

        let (mut client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);

        let proxy_session = Arc::clone(&session);
        let proxy = tokio::spawn(async move {
            proxy_session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_write
            .write_all(b"DATE\r\nAUTHINFO USER alice\r\nAUTHINFO USER bob\r\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        let first_expected = [
            b"111 20260526101010\r\n".as_slice(),
            crate::protocol::AUTH_REQUIRED,
            crate::protocol::AUTH_OUT_OF_SEQUENCE,
        ]
        .concat();
        let mut first_actual = vec![0u8; first_expected.len()];
        client_read.read_exact(&mut first_actual).await.unwrap();
        assert_eq!(first_actual, first_expected);
        assert_eq!(session.username(), None);

        // Sending the valid password for alice confirms bob did not overwrite alice.
        client_write
            .write_all(b"AUTHINFO PASS secret\r\n")
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        let mut pass_actual = vec![0u8; crate::protocol::AUTH_ACCEPTED.len()];
        client_read.read_exact(&mut pass_actual).await.unwrap();
        assert_eq!(pass_actual, crate::protocol::AUTH_ACCEPTED);

        drop(client_read);
        drop(client_write);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), proxy)
            .await
            .expect("stateful proxy timed out")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        backend.await.unwrap();

        assert_eq!(session.username(), Some("alice"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn owner_disconnect_during_reclaim_exits_without_waiting_for_borrower() {
        use crate::protocol::RequestContext;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let accepts = Arc::clone(&accept_count);
        let backend = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepts.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if write_half.write_all(b"200 Mock Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let reply = match RequestContext::parse(&line).map(|r| r.kind()) {
                                    Some(crate::protocol::RequestKind::Date) => {
                                        b"111 20260526101010\r\n".as_slice()
                                    }
                                    Some(crate::protocol::RequestKind::Quit) => {
                                        let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                        break;
                                    }
                                    _ => b"200 OK\r\n".as_slice(),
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

        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let conn_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();

        let session = test_session();
        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop_with_guard(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    conn_guard,
                    SessionLoopState::new(false),
                    BackendId::from_index(0),
                )
                .await
        });

        // Borrow the parked stateful socket before the owner receives a command.
        let date_req = RequestContext::parse(b"DATE\r\n").unwrap();
        let mut borrowed = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            provider.checkout_connection_guard_for_request(&date_req),
        )
        .await
        .expect("timed out borrowing parked stateful socket")
        .unwrap()
        .activate();
        assert!(borrowed.is_borrowed_stateful());
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        // Send a command so the owner transitions from parked idle into reclaim().
        client_end.write_all(b"DATE\r\n").await.unwrap();
        client_end.flush().await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !provider.has_owner_waiting_to_reclaim() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("owner did not enter reclaim wait");

        // Owner disconnects while borrower still holds the backend socket.
        drop(client_end);

        let metrics = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect(
                "owner must exit immediately on EOF during reclaim without waiting for borrower",
            )
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed cleanly on client EOF");
        assert_eq!(metrics.backend_to_client, 0.into());

        // Borrower still owns the socket cleanly until its exchange completes, then retires it.
        borrowed.stream_mut().write_all(b"DATE\r\n").await.unwrap();
        borrowed.stream_mut().flush().await.unwrap();
        let response = crate::session::TestResponseReader::new()
            .read_response(borrowed.stream_mut(), crate::protocol::RequestKind::Date)
            .await
            .unwrap();
        assert_eq!(response, "111 20260526101010\r\n");
        borrowed.mark_response_complete();
        borrowed.complete_success();

        let fresh = provider.checkout_connection_guard().await.unwrap();
        fresh.release();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
        backend.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pipelined_client_bytes_during_reclaim_are_preserved_and_forwarded() {
        use crate::protocol::RequestContext;
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let backend = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if write_half.write_all(b"200 Mock Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let reply = match RequestContext::parse(&line).map(|r| r.kind()) {
                                    Some(crate::protocol::RequestKind::Date) => {
                                        b"111 20260526101010\r\n".as_slice()
                                    }
                                    Some(crate::protocol::RequestKind::Quit) => {
                                        let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                        break;
                                    }
                                    _ => b"200 OK\r\n".as_slice(),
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

        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let conn_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();

        let session = test_session();
        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (mut client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop_with_guard(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    conn_guard,
                    SessionLoopState::new(false),
                    BackendId::from_index(0),
                )
                .await
        });

        let date_req = RequestContext::parse(b"DATE\r\n").unwrap();
        let borrowed = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            provider.checkout_connection_guard_for_request(&date_req),
        )
        .await
        .expect("timed out borrowing parked stateful socket")
        .unwrap();

        client_write.write_all(b"DATE\r\n").await.unwrap();
        client_write.flush().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !provider.has_owner_waiting_to_reclaim() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("owner did not enter reclaim wait");

        // Send a pipelined command while reclaim is blocked; it must remain buffered, not lost.
        client_write.write_all(b"DATE\r\n").await.unwrap();
        client_write.flush().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;

        borrowed.release();

        let expected = b"111 20260526101010\r\n111 20260526101010\r\n";
        let mut actual = vec![0u8; expected.len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client_read.read_exact(&mut actual),
        )
        .await
        .expect("timed out reading pipelined DATE replies after reclaim")
        .unwrap();
        assert_eq!(actual, expected);

        client_write.write_all(b"QUIT\r\n").await.unwrap();
        client_write.flush().await.unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("proxy did not exit after QUIT")
            .unwrap()
            .unwrap();
        backend.abort();
    }

    async fn spawn_mock_reclaim_backend() -> (
        u16,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use crate::protocol::RequestContext;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let accepts = Arc::clone(&accept_count);
        let backend = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepts.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if write_half.write_all(b"200 Mock Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let reply = match RequestContext::parse(&line).map(|r| r.kind()) {
                                    Some(crate::protocol::RequestKind::Date) => {
                                        b"111 20260526101010\r\n".as_slice()
                                    }
                                    Some(crate::protocol::RequestKind::Quit) => {
                                        let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                        break;
                                    }
                                    _ => b"200 OK\r\n".as_slice(),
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
        (port, accept_count, backend)
    }

    async fn assert_owner_eof_exits_during_reclaim_with_borrower(prebuffered_pipeline: bool) {
        use crate::protocol::RequestContext;
        use std::sync::atomic::Ordering;

        let (port, accept_count, backend) = spawn_mock_reclaim_backend().await;
        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let conn_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();

        let session = test_session();
        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop_with_guard(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    conn_guard,
                    SessionLoopState::new(false),
                    BackendId::from_index(0),
                )
                .await
        });

        // Borrow the parked stateful socket before the owner receives any command.
        let date_req = RequestContext::parse(b"DATE\r\n").unwrap();
        let mut borrowed = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            provider.checkout_connection_guard_for_request(&date_req),
        )
        .await
        .expect("timed out borrowing parked stateful socket")
        .unwrap()
        .activate();
        assert!(borrowed.is_borrowed_stateful());
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        if prebuffered_pipeline {
            // Leave a pipelined second command in BufReader alongside EOF before reclaim starts.
            client_end
                .write_all(b"GROUP alt.test\r\nDATE\r\n")
                .await
                .unwrap();
        } else {
            client_end.write_all(b"DATE\r\n").await.unwrap();
            client_end.flush().await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while !provider.has_owner_waiting_to_reclaim() {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("owner did not enter reclaim wait");

            // Pipeline another command while reclaim is blocked, then close immediately.
            client_end.write_all(b"DATE\r\n").await.unwrap();
        }
        client_end.flush().await.unwrap();
        drop(client_end);

        let metrics = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect(
                "owner must observe EOF despite pipelined bytes during reclaim without waiting for borrower",
            )
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed cleanly on client EOF");
        assert_eq!(metrics.backend_to_client, 0.into());

        // Borrower still owns the socket cleanly until its exchange completes, then retires it.
        borrowed.stream_mut().write_all(b"DATE\r\n").await.unwrap();
        borrowed.stream_mut().flush().await.unwrap();
        let response = crate::session::TestResponseReader::new()
            .read_response(borrowed.stream_mut(), crate::protocol::RequestKind::Date)
            .await
            .unwrap();
        assert_eq!(response, "111 20260526101010\r\n");
        borrowed.mark_response_complete();
        borrowed.complete_success();

        let fresh = provider.checkout_connection_guard().await.unwrap();
        fresh.release();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
        backend.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn owner_disconnect_with_prebuffered_pipeline_during_reclaim_exits_without_waiting_for_borrower()
     {
        assert_owner_eof_exits_during_reclaim_with_borrower(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn owner_disconnect_after_pipelined_bytes_during_reclaim_exits_without_waiting_for_borrower()
     {
        assert_owner_eof_exits_during_reclaim_with_borrower(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn uncontended_stateful_session_avoids_idle_parking_until_borrower_arrives() {
        use crate::protocol::RequestContext;
        use std::sync::atomic::Ordering;
        use tokio::io::AsyncReadExt;

        let (port, accept_count, backend) = spawn_mock_reclaim_backend().await;
        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let conn_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();

        let session = test_session();
        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (mut client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop_with_guard(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    conn_guard,
                    SessionLoopState::new(false),
                    BackendId::from_index(0),
                )
                .await
        });

        let expected = b"111 20260526101010\r\n";
        for _ in 0..2 {
            client_write.write_all(b"DATE\r\n").await.unwrap();
            client_write.flush().await.unwrap();
            let mut reply = vec![0u8; expected.len()];
            tokio::time::timeout(
                std::time::Duration::from_secs(1),
                client_read.read_exact(&mut reply),
            )
            .await
            .expect("timed out reading DATE reply")
            .unwrap();
            assert_eq!(reply, expected);
            tokio::task::yield_now().await;
            assert!(
                !provider.stateful_loans_arc().has_parked_lendable(),
                "uncontended stateful session should not park when no borrowers are waiting"
            );
        }

        // Now a borrower arrives at saturation: the idle stateful session must wake, park, and lend.
        let date_req = RequestContext::parse(b"DATE\r\n").unwrap();
        let mut borrowed = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            provider.checkout_connection_guard_for_request(&date_req),
        )
        .await
        .expect("timed out borrowing idle stateful socket on demand")
        .unwrap()
        .activate();
        assert!(borrowed.is_borrowed_stateful());
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        borrowed.stream_mut().write_all(b"DATE\r\n").await.unwrap();
        borrowed.stream_mut().flush().await.unwrap();
        let response = crate::session::TestResponseReader::new()
            .read_response(borrowed.stream_mut(), crate::protocol::RequestKind::Date)
            .await
            .unwrap();
        assert_eq!(response, "111 20260526101010\r\n");
        borrowed.mark_response_complete();
        borrowed.complete_success();

        // Owner reclaims and continues cleanly, then exits on QUIT.
        client_write.write_all(b"DATE\r\n").await.unwrap();
        client_write.flush().await.unwrap();
        let mut reply = vec![0u8; expected.len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client_read.read_exact(&mut reply),
        )
        .await
        .expect("timed out reading DATE reply after reclaim")
        .unwrap();
        assert_eq!(reply, expected);

        client_write.write_all(b"QUIT\r\n").await.unwrap();
        client_write.flush().await.unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("proxy did not exit after QUIT")
            .unwrap()
            .unwrap();
        backend.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn uncontended_idle_stateful_session_holds_zero_pooled_buffers() {
        use tokio::io::AsyncReadExt;

        let (port, _accept_count, backend) = spawn_mock_reclaim_backend().await;
        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let conn_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();

        let session = test_session();
        let buffer_pool = session.buffer_pool.clone();
        let (client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (mut client_read, mut client_write) = tokio::io::split(client_end);
        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop_with_guard(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    conn_guard,
                    SessionLoopState::new(false),
                    BackendId::from_index(0),
                )
                .await
        });

        // Allow the uncontended stateful loop to park at its idle select! before any command.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert_eq!(
            buffer_pool.buffers_in_use(),
            0,
            "idle uncontended stateful session must not pin a pooled buffer before first command"
        );

        let expected = b"111 20260526101010\r\n";
        client_write.write_all(b"DATE\r\n").await.unwrap();
        client_write.flush().await.unwrap();
        let mut reply = vec![0u8; expected.len()];
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client_read.read_exact(&mut reply),
        )
        .await
        .expect("timed out reading DATE reply")
        .unwrap();
        assert_eq!(reply, expected);

        // Allow the loop to settle back into its idle select! after serving the command.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert_eq!(
            buffer_pool.buffers_in_use(),
            0,
            "idle uncontended stateful session must not pin a pooled buffer after serving a command"
        );

        client_write.write_all(b"QUIT\r\n").await.unwrap();
        client_write.flush().await.unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("proxy did not exit after QUIT")
            .unwrap()
            .unwrap();
        backend.abort();
    }

    #[cfg(target_os = "linux")]
    mod splice_delivery {
        use super::super::{
            ActiveBurstExit, BufferedClientStream, IdleParking, QuitState, StatefulCommandReader,
            StatefulLoopContext, StatefulSessionExit,
        };
        use super::*;
        use crate::protocol::RequestKind;
        use crate::session::multiline_framing::framing_pipeline_fixture;
        use crate::stream::PipeOp;
        use rustix::io::Errno;
        use tokio::io::AsyncReadExt;
        use tokio::net::{TcpListener, TcpStream};

        async fn pair() -> (TcpStream, TcpStream) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (a, b) = tokio::join!(
                TcpStream::connect(listener.local_addr().unwrap()),
                listener.accept()
            );
            (a.unwrap(), b.unwrap().0)
        }

        fn context(writer: TcpStream) -> StatefulLoopContext<tokio::io::Empty, TcpStream> {
            StatefulLoopContext {
                client_stream: BufferedClientStream::new(BufReader::new(tokio::io::empty())),
                client_write: writer,
                command_reader: StatefulCommandReader::new(),
                backend_write_buf: Vec::new(),
                state: SessionLoopState::new(false),
                backend_id: BackendId::from_index(0),
                quit_state: QuitState::Active,
                transfer_mode: super::super::super::PassthroughTransferMode::SpliceLargeBodies,
                current_reply_bytes: 0,
            }
        }

        const LOCAL: &[u8] = b"500 Local rejection\r\n";
        const QUIT: &[u8] = b"205 Closing\r\n";

        #[tokio::test]
        async fn every_backend_write_cut_and_flush_failure_retires_the_window() {
            use super::super::StatefulExitDisposition;
            struct FailAfter(usize);
            impl AsyncWrite for FailAfter {
                fn poll_write(
                    mut self: Pin<&mut Self>,
                    _: &mut Context<'_>,
                    data: &[u8],
                ) -> Poll<std::io::Result<usize>> {
                    let n = self.0.min(data.len());
                    if n == 0 {
                        return Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()));
                    }
                    self.0 -= n;
                    Poll::Ready(Ok(n))
                }
                fn poll_flush(
                    self: Pin<&mut Self>,
                    _: &mut Context<'_>,
                ) -> Poll<std::io::Result<()>> {
                    Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
                }
                fn poll_shutdown(
                    self: Pin<&mut Self>,
                    _: &mut Context<'_>,
                ) -> Poll<std::io::Result<()>> {
                    Poll::Ready(Ok(()))
                }
            }
            let session = test_session();
            let commands = b"DATE\r\nBODY <id@example>\r\n";
            for cut in 0..=commands.len() {
                let (writer, _peer) = pair().await;
                let mut ctx = context(writer);
                let mut count = 0;
                let mut backend = FailAfter(cut);
                session
                    .flush_pending_backend_writes(&mut ctx, &mut backend, &mut count)
                    .await
                    .unwrap();
                assert!(ctx.is_idle_for_parking());
                ctx.backend_write_buf.extend_from_slice(commands);
                assert!(!ctx.is_idle_for_parking());
                count = 2;
                let error = session
                    .flush_pending_backend_writes(&mut ctx, &mut backend, &mut count)
                    .await
                    .unwrap_err();
                assert_eq!(error.disposition(), StatefulExitDisposition::RetireBackend);
                assert_eq!(ctx.state.client_to_backend.as_u64(), cut as u64);
                assert_eq!(count, 2);
            }
        }

        #[tokio::test]
        async fn local_only_deferred_replies_flush_before_quit_or_client_eof() {
            let session = test_session();
            for quit in [QuitState::Active, QuitState::Requested] {
                let (writer, mut peer) = pair().await;
                let mut ctx = context(writer);
                ctx.state.push_deferred_reply(LOCAL);
                assert!(!ctx.is_idle_for_parking());
                ctx.quit_state = quit;
                if quit == QuitState::Requested {
                    ctx.state.push_deferred_reply(QUIT);
                }
                let (_upstream, mut backend) = pair().await;
                let exit = session
                    .run_active_burst(
                        &mut ctx,
                        IdleParking::Disabled,
                        None,
                        &mut backend,
                        &mut tokio::io::sink(),
                        None,
                    )
                    .await
                    .unwrap();
                let expected = if quit == QuitState::Requested {
                    assert!(matches!(
                        exit,
                        ActiveBurstExit::SessionExit(StatefulSessionExit::ClientRequestedQuit)
                    ));
                    [LOCAL, QUIT].concat()
                } else {
                    assert!(matches!(
                        exit,
                        ActiveBurstExit::SessionExit(StatefulSessionExit::ClientDisconnected)
                    ));
                    LOCAL.to_vec()
                };
                drop(ctx);
                let mut actual = vec![0; expected.len()];
                peer.read_exact(&mut actual).await.unwrap();
                assert_eq!(actual, expected);
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            }
        }

        #[tokio::test]
        async fn every_short_splice_prefix_preserves_deferred_order_on_fallback() {
            let first = framing_pipeline_fixture(1, 5).1;
            let second = framing_pipeline_fixture(2, 0).1;
            let input = [first.as_slice(), &second].concat();
            let expected = [first.as_slice(), LOCAL, &second, QUIT].concat();
            let mut scripts = vec![
                vec![],
                vec![(PipeOp::Receive, Err(Errno::PERM))],
                vec![(PipeOp::Tee, Err(Errno::PERM))],
                vec![
                    (PipeOp::Tee, Ok(first.len())),
                    (PipeOp::Tee, Err(Errno::PERM)),
                ],
            ];
            for prefix in 0..first.len() {
                let mut script = Vec::new();
                if prefix != 0 {
                    script.push((PipeOp::Send, Ok(prefix)));
                }
                script.push((PipeOp::Send, Err(Errno::PERM)));
                scripts.push(script);
            }
            for script in scripts {
                let session = test_session();
                let Some(mut pipe) = session.buffer_pool.acquire_splice_pipe() else {
                    return;
                };
                for &(op, result) in &script {
                    pipe.script(op, result);
                }
                session.buffer_pool.release_splice_pipe(pipe);
                let (mut upstream, mut backend) = pair().await;
                let (writer, mut peer) = pair().await;
                let mut ctx = context(writer);
                ctx.state.mark_backend_request_sent(RequestKind::Body);
                ctx.state.push_deferred_reply(LOCAL);
                ctx.state.mark_backend_request_sent(RequestKind::Head);
                ctx.state.push_deferred_reply(QUIT);
                ctx.quit_state = QuitState::Requested;
                upstream.write_all(&input).await.unwrap();
                upstream.shutdown().await.unwrap();
                let exit = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    session.run_active_burst(
                        &mut ctx,
                        IdleParking::Disabled,
                        None,
                        &mut backend,
                        &mut tokio::io::sink(),
                        None,
                    ),
                )
                .await
                .unwrap()
                .unwrap();
                assert!(
                    matches!(
                        exit,
                        ActiveBurstExit::SessionExit(StatefulSessionExit::ClientRequestedQuit)
                    ),
                    "{script:?}"
                );
                assert!(ctx.is_quit_drained());
                assert_eq!(ctx.state.backend_to_client.as_u64(), input.len() as u64);
                assert_eq!(
                    session.buffer_pool.is_splice_unsupported(),
                    !script.is_empty(),
                    "{script:?}"
                );
                ctx.client_write.shutdown().await.unwrap();
                let mut actual = vec![0; expected.len()];
                peer.read_exact(&mut actual).await.unwrap();
                assert_eq!(actual, expected, "{script:?}");
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            }
        }

        #[tokio::test]
        async fn splice_errors_separate_backend_retirement_from_client_delivery() {
            use PipeOp::{Discard, Drain, Receive, Send, Tee};
            for (script, expected, delivered) in [
                (
                    vec![(Receive, Err(Errno::IO))],
                    StatefulExitDisposition::RetireBackend,
                    0,
                ),
                (
                    vec![(Tee, Ok(0))],
                    StatefulExitDisposition::RetireBackend,
                    0,
                ),
                (
                    vec![(Tee, Err(Errno::IO))],
                    StatefulExitDisposition::RetireBackend,
                    0,
                ),
                (
                    vec![(Tee, Err(Errno::PERM)), (Drain, Ok(0))],
                    StatefulExitDisposition::RetireBackend,
                    0,
                ),
                (
                    vec![(Tee, Err(Errno::PERM)), (Drain, Err(Errno::IO))],
                    StatefulExitDisposition::RetireBackend,
                    0,
                ),
                (
                    vec![(Send, Ok(4)), (Send, Err(Errno::PIPE))],
                    StatefulExitDisposition::RetireClient,
                    4,
                ),
                (
                    vec![(Send, Err(Errno::PERM)), (Discard, Err(Errno::IO))],
                    StatefulExitDisposition::RetireClient,
                    5,
                ),
            ] {
                let session = test_session();
                let Some(mut pipe) = session.buffer_pool.acquire_splice_pipe() else {
                    return;
                };
                for &(op, result) in &script {
                    pipe.script(op, result);
                }
                session.buffer_pool.release_splice_pipe(pipe);
                let (mut upstream, mut backend) = pair().await;
                let (writer, mut peer) = pair().await;
                let mut ctx = context(writer);
                ctx.state.mark_backend_request_sent(RequestKind::Body);
                upstream.write_all(b"430\r\n").await.unwrap();
                backend.readable().await.unwrap();
                let result = session
                    .handle_spliced_stateful_backend_readable(&mut backend, &mut ctx, Ok(()))
                    .await;
                let disposition = match result {
                    Ok(Some(exit)) => exit.disposition(),
                    Err(error) => error.disposition(),
                    Ok(None) => panic!("did not retire after {script:?}"),
                };
                assert_eq!(disposition, expected, "{script:?}");
                assert_eq!(ctx.state.backend_to_client.as_u64(), delivered);
                ctx.client_write.shutdown().await.unwrap();
                let mut actual = vec![0; delivered as usize];
                peer.read_exact(&mut actual).await.unwrap();
                assert_eq!(actual, &b"430\r\n"[..delivered as usize]);
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            }
        }

        #[tokio::test]
        async fn splice_readiness_and_unsolicited_input_require_distinct_exits() {
            let session = test_session();
            let (mut upstream, mut backend) = pair().await;
            let (writer, _peer) = pair().await;
            let mut ctx = context(writer);
            assert!(
                session
                    .handle_spliced_stateful_backend_readable(&mut backend, &mut ctx, Ok(()))
                    .await
                    .unwrap()
                    .is_none()
            );
            let failure = Err(std::io::ErrorKind::ConnectionReset.into());
            assert!(matches!(
                session
                    .handle_spliced_stateful_backend_readable(&mut backend, &mut ctx, failure)
                    .await,
                Ok(Some(StatefulSessionExit::BackendReadError))
            ));
            upstream.shutdown().await.unwrap();
            backend.readable().await.unwrap();
            assert!(matches!(
                session
                    .handle_spliced_stateful_backend_readable(&mut backend, &mut ctx, Ok(()))
                    .await,
                Ok(Some(StatefulSessionExit::BackendDisconnected))
            ));
            for denied in [false, true] {
                let session = test_session();
                let Some(mut pipe) = session.buffer_pool.acquire_splice_pipe() else {
                    return;
                };
                if denied {
                    pipe.script(PipeOp::Tee, Err(Errno::PERM));
                }
                session.buffer_pool.release_splice_pipe(pipe);
                let (mut upstream, mut backend) = pair().await;
                let (writer, _peer) = pair().await;
                let mut ctx = context(writer);
                ctx.state.mark_backend_request_sent(RequestKind::Body);
                upstream.write_all(b"invalid status\r\n").await.unwrap();
                backend.readable().await.unwrap();
                assert!(matches!(
                    session
                        .handle_spliced_stateful_backend_readable(&mut backend, &mut ctx, Ok(()))
                        .await,
                    Ok(Some(StatefulSessionExit::BackendDisconnected))
                ));
                assert!(ctx.state.backend_requires_close());
                assert!(!ctx.is_idle_for_parking());
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spliced_stateful_fallback_returns_to_select_and_observes_client_eof() {
        let backend_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_addr = backend_listener.local_addr().unwrap();
        let (backend_stream, _backend_server_stream) = tokio::join!(
            tokio::net::TcpStream::connect(backend_addr),
            backend_listener.accept(),
        );
        let backend_stream = backend_stream.unwrap();
        let _backend_server_stream = _backend_server_stream.unwrap().0;
        let (mut backend_read, mut backend_write) = backend_stream.into_split();

        let client_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let (client_stream, proxy_client) = tokio::join!(
            tokio::net::TcpStream::connect(client_addr),
            client_listener.accept(),
        );
        let client_stream = client_stream.unwrap();
        let (proxy_client_read, proxy_client_write) = proxy_client.unwrap().0.into_split();

        let session = test_session();
        session.buffer_pool.mark_splice_unsupported();

        let mut state = SessionLoopState::new(false);
        state.mark_backend_request_sent(crate::protocol::RequestKind::Article);

        let mut ctx = super::StatefulLoopContext {
            client_stream: super::BufferedClientStream::new(BufReader::new(proxy_client_read)),
            client_write: proxy_client_write,
            command_reader: super::StatefulCommandReader::new(),
            backend_write_buf: Vec::with_capacity(4096),
            state,
            backend_id: BackendId::from_index(0),
            quit_state: super::QuitState::Active,
            transfer_mode: super::super::PassthroughTransferMode::SpliceLargeBodies,
            current_reply_bytes: 64 * 1024,
        };

        // Simulates readable() firing on a paused backend when splice is disabled/denied:
        // must NOT block on a buffered backend read outside tokio::select!.
        let fallback_outcome = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            session.handle_spliced_stateful_backend_readable(&mut backend_read, &mut ctx, Ok(())),
        )
        .await
        .expect("splice fallback stalled reading from paused backend")
        .unwrap();
        assert!(fallback_outcome.is_none());
        assert_eq!(
            ctx.transfer_mode,
            super::super::PassthroughTransferMode::Buffered
        );

        drop(client_stream);
        let burst_exit = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            session.run_active_burst(
                &mut ctx,
                super::IdleParking::Disabled,
                None,
                &mut backend_read,
                &mut backend_write,
                None,
            ),
        )
        .await
        .expect("stateful loop stalled instead of observing client EOF")
        .unwrap();
        assert!(matches!(
            burst_exit,
            super::ActiveBurstExit::SessionExit(super::StatefulSessionExit::ClientDisconnected)
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spliced_stateful_pipe_fallback_releases_backend_on_client_eof() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let accepts = Arc::clone(&accept_count);
        let (partial_sent_tx, partial_sent_rx) = tokio::sync::oneshot::channel::<()>();
        let mut partial_sent_tx = Some(partial_sent_tx);

        let header = b"220 0 <large@example.com>\r\n";
        let body = vec![b'a'; 64 * 1024];
        let trailing_partial = b"more-partial-body\r\n";
        let total_partial_len = header.len() + body.len() + trailing_partial.len();

        let backend = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let conn_num = accepts.fetch_add(1, Ordering::SeqCst);
                let (read_half, mut write_half) = stream.into_split();
                if write_half.write_all(b"200 Mock Ready\r\n").await.is_err() {
                    continue;
                }
                if conn_num == 0 {
                    let mut reader = BufReader::new(read_half);
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let is_article = crate::protocol::RequestContext::parse(&line)
                                    .is_some_and(|r| {
                                        r.kind() == crate::protocol::RequestKind::Article
                                    });
                                if !is_article {
                                    if write_half.write_all(b"200 OK\r\n").await.is_err() {
                                        break;
                                    }
                                    continue;
                                }
                                write_half.write_all(header).await.unwrap();
                                write_half.write_all(&body).await.unwrap();
                                write_half.flush().await.unwrap();
                                if let Some(tx) = partial_sent_tx.take() {
                                    let _ = tx.send(());
                                }
                                // Send a second partial chunk after SpliceLargeBodies is active, then pause.
                                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                                let _ = write_half.write_all(trailing_partial).await;
                                let _ = write_half.flush().await;
                                break;
                            }
                        }
                    }
                    tokio::spawn(async move {
                        let _keep_open = (reader, write_half);
                        std::future::pending::<()>().await;
                    });
                } else {
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(read_half);
                        let mut line = Vec::new();
                        loop {
                            line.clear();
                            match reader.read_until(b'\n', &mut line).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    if write_half.write_all(b"200 OK\r\n").await.is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    });
                }
            }
        });

        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let conn_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();

        let client_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let (client_stream, proxy_client) = tokio::join!(
            tokio::net::TcpStream::connect(client_addr),
            client_listener.accept(),
        );
        let mut client_stream = client_stream.unwrap();
        let (proxy_client_read, proxy_client_write) = proxy_client.unwrap().0.into_split();

        let session = test_session();
        session.buffer_pool.set_splice_acquire_denied_for_test(true);

        let proxy = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop_with_guard(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    conn_guard,
                    SessionLoopState::new(false),
                    BackendId::from_index(0),
                )
                .await
        });

        client_stream
            .write_all(b"ARTICLE <large@example.com>\r\n")
            .await
            .unwrap();
        client_stream.flush().await.unwrap();
        partial_sent_rx.await.unwrap();

        let mut received = vec![0u8; total_partial_len];
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client_stream.read_exact(&mut received),
        )
        .await
        .expect("timed out reading partial large article")
        .unwrap();

        // Client closes while backend is still paused mid-article.
        drop(client_stream);

        let metrics = tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("stateful loop stalled on paused backend after splice fallback")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed on client EOF");
        assert_eq!(metrics.backend_to_client, (total_partial_len as u64).into());

        // Backend connection was retired/released cleanly so a new checkout succeeds immediately.
        let fresh = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            provider.checkout_connection_guard(),
        )
        .await
        .expect("timed out checking out backend connection after stateful exit")
        .unwrap();
        fresh.release();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
        backend.abort();
    }

    #[derive(Clone)]
    struct MockVectoredWriter {
        state: Arc<Mutex<MockVectoredWriterState>>,
        vectored: bool,
        max_per_call: usize,
        return_zero: bool,
        panic_on_vectored: bool,
    }

    struct MockVectoredWriterState {
        written: Vec<u8>,
        chunks: Vec<Vec<u8>>,
        write_calls: usize,
        vectored_calls: usize,
        interrupted_remaining: usize,
    }

    impl MockVectoredWriter {
        fn new(vectored: bool, max_per_call: usize) -> Self {
            Self {
                state: Arc::new(Mutex::new(MockVectoredWriterState {
                    written: Vec::new(),
                    chunks: Vec::new(),
                    write_calls: 0,
                    vectored_calls: 0,
                    interrupted_remaining: 0,
                })),
                vectored,
                max_per_call,
                return_zero: false,
                panic_on_vectored: false,
            }
        }

        fn with_interrupted(self, interrupted_remaining: usize) -> Self {
            self.state.lock().unwrap().interrupted_remaining = interrupted_remaining;
            self
        }

        fn snapshot(&self) -> (Vec<u8>, Vec<Vec<u8>>, usize, usize) {
            let state = self.state.lock().unwrap();
            (
                state.written.clone(),
                state.chunks.clone(),
                state.write_calls,
                state.vectored_calls,
            )
        }
    }

    impl super::StatefulClientWrite for MockVectoredWriter {}

    impl AsyncWrite for MockVectoredWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            let mut state = this.state.lock().unwrap();
            state.write_calls += 1;
            if state.interrupted_remaining > 0 {
                state.interrupted_remaining -= 1;
                return Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::Interrupted)));
            }
            if this.return_zero {
                return Poll::Ready(Ok(0));
            }
            let take = buf.len().min(this.max_per_call);
            state.written.extend_from_slice(&buf[..take]);
            state.chunks.push(buf[..take].to_vec());
            Poll::Ready(Ok(take))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_write_vectored(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[std::io::IoSlice<'_>],
        ) -> Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            assert!(
                !this.panic_on_vectored,
                "poll_write_vectored should not have been called"
            );
            let mut state = this.state.lock().unwrap();
            state.vectored_calls += 1;
            if state.interrupted_remaining > 0 {
                state.interrupted_remaining -= 1;
                return Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::Interrupted)));
            }
            if this.return_zero {
                return Poll::Ready(Ok(0));
            }
            let mut remaining = this.max_per_call;
            let mut total = 0usize;
            let mut chunk = Vec::new();
            for slice in bufs {
                if remaining == 0 {
                    break;
                }
                let take = slice.len().min(remaining);
                state.written.extend_from_slice(&slice[..take]);
                chunk.extend_from_slice(&slice[..take]);
                total += take;
                remaining -= take;
            }
            state.chunks.push(chunk);
            Poll::Ready(Ok(total))
        }

        fn is_write_vectored(&self) -> bool {
            self.vectored
        }
    }

    #[tokio::test]
    async fn write_all_vectored_handles_partial_writes_empty_slices_fallbacks_and_write_zero() {
        use std::io::IoSlice;

        // Partial 3-byte vectored writes across slices including leading/middle/trailing empty slices.
        let mut writer = MockVectoredWriter::new(true, 3);
        let mut slices = [
            IoSlice::new(b""),
            IoSlice::new(b"hello "),
            IoSlice::new(b""),
            IoSlice::new(b"world!"),
            IoSlice::new(b""),
        ];
        super::write_all_vectored(&mut writer, &mut slices)
            .await
            .unwrap();
        let (written, _chunks, write_calls, vectored_calls) = writer.snapshot();
        assert_eq!(written, b"hello world!");
        assert_eq!(write_calls, 0);
        assert_eq!(vectored_calls, 4);

        // WriteZero on Ok(0) from poll_write_vectored.
        let mut zero_writer = MockVectoredWriter::new(true, 3);
        zero_writer.return_zero = true;
        let mut slices = [IoSlice::new(b"ab"), IoSlice::new(b"cd")];
        let err = super::write_all_vectored(&mut zero_writer, &mut slices)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);

        // Non-vectored writer fallback skips empty slices and uses poll_write.
        let mut non_vectored = MockVectoredWriter::new(false, 2);
        non_vectored.panic_on_vectored = true;
        let mut slices = [
            IoSlice::new(b""),
            IoSlice::new(b"abc"),
            IoSlice::new(b""),
            IoSlice::new(b"defg"),
            IoSlice::new(b""),
        ];
        super::write_all_vectored(&mut non_vectored, &mut slices)
            .await
            .unwrap();
        let (written, _chunks, write_calls, vectored_calls) = non_vectored.snapshot();
        assert_eq!(written, b"abcdefg");
        assert!(write_calls >= 2);
        assert_eq!(vectored_calls, 0);

        // Single-slice fast path uses write_all directly.
        let mut single_slice = MockVectoredWriter::new(true, 1024);
        single_slice.panic_on_vectored = true;
        let mut slices = [IoSlice::new(b"only-one")];
        super::write_all_vectored(&mut single_slice, &mut slices)
            .await
            .unwrap();
        let (written, _chunks, write_calls, vectored_calls) = single_slice.snapshot();
        assert_eq!(written, b"only-one");
        assert_eq!(write_calls, 1);
        assert_eq!(vectored_calls, 0);

        // ErrorKind::Interrupted retries cleanly on vectored, non-vectored, and single-slice paths.
        let mut interrupted_vectored = MockVectoredWriter::new(true, 3).with_interrupted(2);
        let mut slices = [IoSlice::new(b"hello "), IoSlice::new(b"world!")];
        super::write_all_vectored(&mut interrupted_vectored, &mut slices)
            .await
            .unwrap();
        let (written, _chunks, write_calls, vectored_calls) = interrupted_vectored.snapshot();
        assert_eq!(written, b"hello world!");
        assert_eq!(write_calls, 0);
        assert_eq!(vectored_calls, 6);

        let mut interrupted_non_vectored = MockVectoredWriter::new(false, 2).with_interrupted(2);
        interrupted_non_vectored.panic_on_vectored = true;
        let mut slices = [IoSlice::new(b"abc"), IoSlice::new(b"defg")];
        super::write_all_vectored(&mut interrupted_non_vectored, &mut slices)
            .await
            .unwrap();
        let (written, _chunks, write_calls, vectored_calls) = interrupted_non_vectored.snapshot();
        assert_eq!(written, b"abcdefg");
        assert_eq!(write_calls, 6);
        assert_eq!(vectored_calls, 0);

        let mut interrupted_single = MockVectoredWriter::new(true, 1024).with_interrupted(2);
        interrupted_single.panic_on_vectored = true;
        let mut slices = [IoSlice::new(b"only-one")];
        super::write_all_vectored(&mut interrupted_single, &mut slices)
            .await
            .unwrap();
        let (written, _chunks, write_calls, vectored_calls) = interrupted_single.snapshot();
        assert_eq!(written, b"only-one");
        assert_eq!(write_calls, 3);
        assert_eq!(vectored_calls, 0);
    }

    #[tokio::test]
    async fn stateful_coalesces_upstream_writes_and_interleaves_vectored_downstream_replies() {
        use tokio::io::AsyncReadExt;

        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(
            AuthHandler::new(Some("alice".to_string()), Some("secret".to_string())).unwrap(),
        );
        let metrics = MetricsCollector::new(1);
        let metrics_collector = metrics.clone();
        let session = Arc::new(
            ClientSession::builder(
                ClientAddress::from(addr),
                buffer_pool,
                auth_handler,
                metrics,
            )
            .build(),
        );
        let backend_id = BackendId::from_index(0);

        // Authenticate first so subsequent pipelined commands forward directly,
        // while a pipelined AUTHINFO USER + QUIT are intercepted locally.
        let mut state = SessionLoopState::new(true);
        state.mark_authenticated();

        let (mut client_end, proxy_client_read) = tokio::io::duplex(4096);
        let (mut backend_write_tx, proxy_backend_read) = tokio::io::duplex(4096);
        let (proxy_backend_read, _) = tokio::io::split(proxy_backend_read);

        let client_writer = MockVectoredWriter::new(true, 4096);
        let client_writer_probe = client_writer.clone();
        let backend_writer = MockVectoredWriter::new(true, 4096);
        let backend_writer_probe = backend_writer.clone();

        let session_for_task = Arc::clone(&session);
        let proxy = tokio::spawn(async move {
            session_for_task
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    client_writer,
                    proxy_backend_read,
                    backend_writer,
                    state,
                    backend_id,
                )
                .await
        });

        let batch1 = b"DATE\r\nARTICLE <coalesce@example.com>\r\nAUTHINFO USER alice\r\n";
        client_end.write_all(batch1).await.unwrap();
        client_end.flush().await.unwrap();

        // Wait until the coalesced upstream write arrives before sending backend replies.
        let expected_upstream_1 = b"DATE\r\nARTICLE <coalesce@example.com>\r\n";
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let (written, _, _, _) = backend_writer_probe.snapshot();
                if written.len() >= expected_upstream_1.len() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for coalesced upstream flush");

        let (upstream_written, upstream_chunks, _, _) = backend_writer_probe.snapshot();
        assert_eq!(upstream_written, expected_upstream_1);
        assert_eq!(
            upstream_chunks,
            vec![expected_upstream_1.to_vec()],
            "pipelined forwarded commands before DrainBackendReplies must coalesce into one backend write"
        );

        // Send both backend replies in a single read so downstream vectored write
        // interleaves them with the deferred AUTHINFO 381 local reply.
        let backend_replies_1 =
            b"111 20261203000000\r\n220 0 <coalesce@example.com>\r\nBody\r\n.\r\n";
        backend_write_tx.write_all(backend_replies_1).await.unwrap();
        backend_write_tx.flush().await.unwrap();

        let expected_client_1 =
            [backend_replies_1.as_slice(), crate::protocol::AUTH_REQUIRED].concat();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let (written, _, _, _) = client_writer_probe.snapshot();
                if written.len() >= expected_client_1.len() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for vectored downstream write");

        let (downstream_1, chunks_1, write_calls_1, vectored_calls_1) =
            client_writer_probe.snapshot();
        assert_eq!(downstream_1, expected_client_1);
        assert_eq!(write_calls_1, 0);
        assert_eq!(vectored_calls_1, 1);
        assert_eq!(chunks_1, vec![expected_client_1.clone()]);

        // Second pipelined batch ending in QUIT flushes DATE upstream before draining,
        // then writes DATE reply + deferred 205 in one vectored client write.
        let batch2 = b"DATE\r\nQUIT\r\n";
        client_end.write_all(batch2).await.unwrap();
        client_end.flush().await.unwrap();

        let expected_upstream_total = [expected_upstream_1.as_slice(), b"DATE\r\n"].concat();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let (written, _, _, _) = backend_writer_probe.snapshot();
                if written.len() >= expected_upstream_total.len() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for second upstream flush");

        let backend_reply_2 = b"111 20261203000001\r\n";
        backend_write_tx.write_all(backend_reply_2).await.unwrap();
        backend_write_tx.flush().await.unwrap();

        let result = tokio::time::timeout(std::time::Duration::from_secs(2), proxy)
            .await
            .expect("stateful proxy timed out")
            .expect("stateful proxy task panicked")
            .expect("stateful proxy failed");
        assert_eq!(
            result.disposition(),
            super::StatefulExitDisposition::RetireClient
        );

        let expected_client_2 = [
            backend_reply_2.as_slice(),
            crate::protocol::CONNECTION_CLOSING,
        ]
        .concat();
        let expected_client_total =
            [expected_client_1.as_slice(), expected_client_2.as_slice()].concat();
        let (downstream_written, downstream_chunks, write_calls, vectored_calls) =
            client_writer_probe.snapshot();
        assert_eq!(downstream_written, expected_client_total);
        assert_eq!(write_calls, 0);
        assert_eq!(vectored_calls, 2);
        let expected_backend_bytes = (backend_replies_1.len() + backend_reply_2.len()) as u64;
        let expected_total_bytes = expected_client_total.len() as u64;
        assert_eq!(
            downstream_chunks,
            vec![expected_client_1, expected_client_2]
        );
        assert_eq!(
            result.client_to_backend.as_u64(),
            expected_upstream_total.len() as u64
        );
        assert_eq!(result.backend_to_client.as_u64(), expected_backend_bytes);

        let snapshot = metrics_collector.snapshot(None);
        assert_eq!(
            snapshot.backend_stats[0].bytes_sent.as_u64(),
            expected_upstream_total.len() as u64
        );
        assert_eq!(
            snapshot.backend_stats[0].bytes_received.as_u64(),
            expected_backend_bytes
        );
        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        assert_eq!(
            anon.bytes_sent.as_u64(),
            (batch1.len() + batch2.len()) as u64
        );
        assert_eq!(anon.bytes_received.as_u64(), expected_total_bytes);

        let mut leftover = [0u8; 8];
        assert_eq!(backend_write_tx.read(&mut leftover).await.unwrap(), 0);
        drop(client_end);
    }

    #[derive(Clone, Debug)]
    enum StatefulMixOp {
        Date,
        List,
        SyntaxError,
        Oversized,
        Capabilities,
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(32))]
        #[test]
        fn prop_stateful_byte_command_and_disconnect_conservation(
            ops in prop::collection::vec(
                prop_oneof![
                    Just(StatefulMixOp::Date),
                    Just(StatefulMixOp::List),
                    Just(StatefulMixOp::SyntaxError),
                    Just(StatefulMixOp::Oversized),
                    Just(StatefulMixOp::Capabilities),
                ],
                1..=12,
            ),
            send_quit in proptest::bool::ANY,
        ) {
            let mut client_wire = Vec::new();
            let mut expected_client_read = Vec::new();
            let mut expected_backend_reqs: Vec<&'static [u8]> = Vec::new();
            let mut expected_backend_resps: Vec<Vec<u8>> = Vec::new();
            let mut expected_backend_sent = 0u64;
            let mut expected_backend_recv = 0u64;
            let mut expected_forwarded_cmds = 0u64;

            for (idx, op) in ops.iter().enumerate() {
                match op {
                    StatefulMixOp::Date => {
                        let req = b"DATE\r\n";
                        let resp = format!("111 20260526{:06}\r\n", idx).into_bytes();
                        client_wire.extend_from_slice(req);
                        expected_client_read.extend_from_slice(&resp);
                        expected_backend_reqs.push(req);
                        expected_backend_sent += req.len() as u64;
                        expected_backend_recv += resp.len() as u64;
                        expected_backend_resps.push(resp);
                        expected_forwarded_cmds += 1;
                    }
                    StatefulMixOp::List => {
                        let req = b"LIST\r\n";
                        let resp = format!("215 list\r\nalt.test.{idx} 1 1 y\r\n.\r\n").into_bytes();
                        client_wire.extend_from_slice(req);
                        expected_client_read.extend_from_slice(&resp);
                        expected_backend_reqs.push(req);
                        expected_backend_sent += req.len() as u64;
                        expected_backend_recv += resp.len() as u64;
                        expected_backend_resps.push(resp);
                        expected_forwarded_cmds += 1;
                    }
                    StatefulMixOp::SyntaxError => {
                        let req = b"\r\n";
                        client_wire.extend_from_slice(req);
                        expected_client_read
                            .extend_from_slice(crate::protocol::COMMAND_SYNTAX_ERROR_RESPONSE);
                    }
                    StatefulMixOp::Oversized => {
                        let oversized = vec![b'z'; crate::protocol::MAX_COMMAND_LINE_OCTETS + 16];
                        client_wire.extend_from_slice(&oversized);
                        client_wire.extend_from_slice(b"\r\n");
                        expected_client_read.extend_from_slice(crate::protocol::COMMAND_TOO_LONG);
                    }
                    StatefulMixOp::Capabilities => {
                        let req = b"CAPABILITIES\r\n";
                        client_wire.extend_from_slice(req);
                        expected_client_read.extend_from_slice(
                            crate::session::backend::capabilities_without_authinfo_response(),
                        );
                    }
                }
            }

            if send_quit {
                client_wire.extend_from_slice(b"QUIT\r\n");
                expected_client_read.extend_from_slice(crate::protocol::CONNECTION_CLOSING);
            }

            let expected_client_sent = client_wire.len() as u64;
            let expected_client_recv = expected_client_read.len() as u64;

            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let session = test_session();
                let metrics = session.metrics.clone();
                let backend_id = BackendId::from_index(0);
                let state = SessionLoopState::new(false);

                let (mut client_end, proxy_client_end) = tokio::io::duplex(32_768);
                let (mut backend_end, proxy_backend_end) = tokio::io::duplex(32_768);

                let backend_task = tokio::spawn(async move {
                    let mut got_req = Vec::new();
                    for (expected_req, resp) in expected_backend_reqs
                        .into_iter()
                        .zip(expected_backend_resps.into_iter())
                    {
                        got_req.resize(expected_req.len(), 0);
                        tokio::io::AsyncReadExt::read_exact(&mut backend_end, &mut got_req)
                            .await
                            .unwrap();
                        assert_eq!(&got_req, expected_req);
                        backend_end.write_all(&resp).await.unwrap();
                        backend_end.flush().await.unwrap();
                    }
                    backend_end
                });

                let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
                let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);
                let proxy_task = tokio::spawn(async move {
                    session
                        .run_stateful_proxy_loop(
                            BufReader::new(proxy_client_read),
                            proxy_client_write,
                            backend_read,
                            backend_write,
                            state,
                            backend_id,
                        )
                        .await
                });

                let mut got_client = vec![0u8; expected_client_read.len()];
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    client_end.write_all(&client_wire).await.unwrap();
                    client_end.flush().await.unwrap();
                    tokio::io::AsyncReadExt::read_exact(&mut client_end, &mut got_client)
                        .await
                        .unwrap();
                })
                .await
                .expect("client exchange timed out");
                assert_eq!(got_client, expected_client_read);
                drop(client_end);

                let loop_res = tokio::time::timeout(std::time::Duration::from_secs(5), proxy_task)
                    .await
                    .expect("stateful loop timed out")
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    loop_res.disposition(),
                    super::StatefulExitDisposition::RetireClient
                );
                let _backend_end = backend_task.await.unwrap();

                assert_eq!(loop_res.client_to_backend.as_u64(), expected_backend_sent);
                assert_eq!(loop_res.backend_to_client.as_u64(), expected_backend_recv);

                let snapshot = metrics.snapshot(None);
                assert_eq!(snapshot.backend_stats[0].bytes_sent.as_u64(), expected_backend_sent);
                assert_eq!(
                    snapshot.backend_stats[0].bytes_received.as_u64(),
                    expected_backend_recv
                );
                assert_eq!(
                    snapshot.backend_stats[0].total_commands.get(),
                    expected_forwarded_cmds
                );
                assert_eq!(snapshot.backend_stats[0].errors.get(), 0);
                assert_eq!(snapshot.backend_stats[0].errors_4xx.get(), 0);
                assert_eq!(snapshot.backend_stats[0].errors_5xx.get(), 0);

                let anon = snapshot
                    .user_stats
                    .iter()
                    .find(|u| u.username == crate::constants::user::ANONYMOUS)
                    .expect("anonymous user stats present");
                assert_eq!(anon.total_commands.get(), expected_forwarded_cmds);
                assert_eq!(anon.bytes_sent.as_u64(), expected_client_sent);
                assert_eq!(anon.bytes_received.as_u64(), expected_client_recv);
                assert_eq!(anon.errors.get(), 0);
            });
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stateful_loop_times_out_silent_backend_with_pending_request_and_retires_backend() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (mut backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend_task = tokio::spawn(async move {
            let mut req = [0u8; 16];
            tokio::io::AsyncReadExt::read_exact(&mut backend_end, &mut req[..14])
                .await
                .unwrap();
            assert_eq!(&req[..14], b"GROUP alt.test");
            std::future::pending::<()>().await;
            backend_end
        });

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);
        let started = tokio::time::Instant::now();
        let proxy_task = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_end.write_all(b"GROUP alt.test\r\n").await.unwrap();
        client_end.flush().await.unwrap();

        let outcome = proxy_task.await.unwrap().unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            outcome.disposition(),
            super::StatefulExitDisposition::RetireBackend
        );
        assert!(
            elapsed >= crate::constants::timeout::BACKEND_READ
                && elapsed
                    < crate::constants::timeout::BACKEND_READ + std::time::Duration::from_secs(1),
            "silent pinned backend should time out at BACKEND_READ, elapsed={elapsed:?}"
        );
        backend_task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn stateful_loop_times_out_partial_status_line_without_resetting_deadline() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (mut backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend_task = tokio::spawn(async move {
            let mut req = [0u8; 16];
            tokio::io::AsyncReadExt::read_exact(&mut backend_end, &mut req[..16])
                .await
                .unwrap();
            assert_eq!(&req[..16], b"GROUP alt.test\r\n");
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            backend_end.write_all(b"211 10 ").await.unwrap();
            backend_end.flush().await.unwrap();
            std::future::pending::<()>().await;
            backend_end
        });

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);
        let started = tokio::time::Instant::now();
        let proxy_task = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_end.write_all(b"GROUP alt.test\r\n").await.unwrap();
        client_end.flush().await.unwrap();

        let outcome = proxy_task.await.unwrap().unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            outcome.disposition(),
            super::StatefulExitDisposition::RetireBackend
        );
        assert!(
            elapsed >= crate::constants::timeout::BACKEND_READ
                && elapsed
                    < crate::constants::timeout::BACKEND_READ + std::time::Duration::from_secs(1),
            "partial stateful status line must not reset BACKEND_READ deadline, elapsed={elapsed:?}"
        );
        backend_task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn stateful_loop_keeps_idle_reader_session_alive_beyond_backend_read_timeout() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (mut backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend_task = tokio::spawn(async move {
            let mut req = [0u8; 6];
            tokio::io::AsyncReadExt::read_exact(&mut backend_end, &mut req)
                .await
                .unwrap();
            assert_eq!(&req, b"DATE\r\n");
            backend_end
                .write_all(b"111 20261206120000\r\n")
                .await
                .unwrap();
            backend_end.flush().await.unwrap();
            backend_end
        });

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);
        let proxy_task = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        // Stay completely idle past BACKEND_READ before sending a request.
        tokio::time::sleep(
            crate::constants::timeout::BACKEND_READ + std::time::Duration::from_secs(10),
        )
        .await;
        client_end.write_all(b"DATE\r\nQUIT\r\n").await.unwrap();
        client_end.flush().await.unwrap();

        let expected = b"111 20261206120000\r\n205 Connection closing\r\n";
        let mut got = vec![0u8; expected.len()];
        tokio::io::AsyncReadExt::read_exact(&mut client_end, &mut got)
            .await
            .unwrap();
        assert_eq!(got, expected);

        let outcome = proxy_task.await.unwrap().unwrap();
        assert_eq!(
            outcome.disposition(),
            super::StatefulExitDisposition::RetireClient
        );
        let _backend_end = backend_task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stateful_loop_does_not_count_client_write_backpressure_against_backend_status_budget()
    {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        // Tiny duplex buffer forces backpressure on proxy's write to the client.
        let (mut client_end, proxy_client_end) = tokio::io::duplex(4);
        let (mut backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend_task = tokio::spawn(async move {
            let mut req = [0u8; 16];
            tokio::io::AsyncReadExt::read_exact(&mut backend_end, &mut req)
                .await
                .unwrap();
            assert_eq!(&req, b"GROUP alt.test\r\n");
            // Wait 5s, send a partial status larger than the 4-byte client duplex buffer.
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            backend_end.write_all(b"211 10 1 10 ").await.unwrap();
            backend_end.flush().await.unwrap();
            // Sleep 40s (> BACKEND_READ) while client write is stalled, then finish status line.
            tokio::time::sleep(
                crate::constants::timeout::BACKEND_READ + std::time::Duration::from_secs(10),
            )
            .await;
            backend_end.write_all(b"alt.test\r\n").await.unwrap();
            backend_end.flush().await.unwrap();
            backend_end
        });

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);
        let proxy_task = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        client_end.write_all(b"GROUP alt.test\r\n").await.unwrap();
        client_end.flush().await.unwrap();

        // Hold client unread for BACKEND_READ + 8s so client write backpressure exceeds BACKEND_READ.
        tokio::time::sleep(
            crate::constants::timeout::BACKEND_READ + std::time::Duration::from_secs(8),
        )
        .await;

        let expected = b"211 10 1 10 alt.test\r\n";
        let mut got = vec![0u8; expected.len()];
        tokio::io::AsyncReadExt::read_exact(&mut client_end, &mut got)
            .await
            .unwrap();
        assert_eq!(got, expected);

        drop(client_end);
        let outcome = proxy_task.await.unwrap().unwrap();
        assert_eq!(
            outcome.disposition(),
            super::StatefulExitDisposition::RetireClient
        );
        let _backend_end = backend_task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn stateful_loop_times_out_silent_backend_blocking_deferred_local_reply() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
        let (mut backend_end, proxy_backend_end) = tokio::io::duplex(4096);

        let backend_task = tokio::spawn(async move {
            let mut req = [0u8; 16];
            tokio::io::AsyncReadExt::read_exact(&mut backend_end, &mut req)
                .await
                .unwrap();
            assert_eq!(&req, b"GROUP alt.test\r\n");
            std::future::pending::<()>().await;
            backend_end
        });

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (backend_read, backend_write) = tokio::io::split(proxy_backend_end);
        let started = tokio::time::Instant::now();
        let proxy_task = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    backend_read,
                    backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        // Pipeline a local reply behind a silent backend request to exercise DrainBackendReplies.
        client_end
            .write_all(b"GROUP alt.test\r\nCAPABILITIES\r\n")
            .await
            .unwrap();
        client_end.flush().await.unwrap();

        let outcome = proxy_task.await.unwrap().unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            outcome.disposition(),
            super::StatefulExitDisposition::RetireBackend
        );
        assert!(
            elapsed >= crate::constants::timeout::BACKEND_READ
                && elapsed
                    < crate::constants::timeout::BACKEND_READ + std::time::Duration::from_secs(1),
            "silent backend blocking deferred local reply must time out at BACKEND_READ, elapsed={elapsed:?}"
        );
        backend_task.abort();
    }

    #[tokio::test]
    async fn stateful_loop_classifies_completed_replies_into_article_430_4xx_and_5xx_metrics() {
        let session = test_session();
        let metrics = session.metrics.clone();
        let backend_id = BackendId::from_index(0);
        let state = SessionLoopState::new(false);

        let article_reply = b"220 1 <art@example>\r\nSubject: a\r\n\r\npayload\r\n.\r\n";
        let head_reply = b"221 2 <head@example>\r\nSubject: h\r\n.\r\n";
        let body_reply = b"222 3 <body@example>\r\nbody-bytes\r\n.\r\n";
        let stat_reply = b"223 4 <stat@example>\r\n";
        let group_reply = b"211 10 1 10 alt.test\r\n";
        let missing_reply = b"430 no such article\r\n";
        let no_group_reply = b"411 no such newsgroup\r\n";
        let no_artnum_reply = b"423 no such article number\r\n";
        let server_err_reply = b"500 internal error\r\n";

        let (mut client_end, proxy_client_end) = tokio::io::duplex(8192);
        let (backend_end, proxy_backend_end) = tokio::io::duplex(8192);

        let backend_task = tokio::spawn(async move {
            let (backend_read, mut backend_write) = tokio::io::split(backend_end);
            let mut reader = BufReader::new(backend_read);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        match line.as_slice() {
                            b"GROUP alt.test\r\n" => {
                                backend_write.write_all(group_reply).await.unwrap();
                            }
                            b"ARTICLE <art@example>\r\n" => {
                                // Split across multiple writes to exercise multi-chunk framing.
                                backend_write.write_all(&article_reply[..10]).await.unwrap();
                                backend_write.flush().await.unwrap();
                                tokio::task::yield_now().await;
                                backend_write.write_all(&article_reply[10..]).await.unwrap();
                            }
                            b"HEAD <head@example>\r\n" => {
                                backend_write.write_all(head_reply).await.unwrap();
                            }
                            b"BODY <body@example>\r\n" => {
                                backend_write.write_all(body_reply).await.unwrap();
                            }
                            b"STAT <stat@example>\r\n" => {
                                backend_write.write_all(stat_reply).await.unwrap();
                            }
                            b"ARTICLE <missing@example>\r\n" => {
                                backend_write.write_all(missing_reply).await.unwrap();
                            }
                            b"GROUP alt.missing\r\n" => {
                                backend_write.write_all(no_group_reply).await.unwrap();
                            }
                            b"ARTICLE 999\r\n" => {
                                backend_write.write_all(no_artnum_reply).await.unwrap();
                            }
                            b"BODY <boom@example>\r\n" => {
                                backend_write.write_all(server_err_reply).await.unwrap();
                            }
                            b"ARTICLE <truncated@example>\r\n" => {
                                // Incomplete multiline reply followed by backend disconnect must not tally.
                                backend_write
                                    .write_all(b"220 9 <truncated@example>\r\npartial")
                                    .await
                                    .unwrap();
                                backend_write.flush().await.unwrap();
                                break;
                            }
                            other => {
                                panic!("unexpected command: {:?}", String::from_utf8_lossy(other))
                            }
                        }
                        backend_write.flush().await.unwrap();
                    }
                }
            }
        });

        let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
        let (proxy_backend_read, proxy_backend_write) = tokio::io::split(proxy_backend_end);
        let proxy_task = tokio::spawn(async move {
            session
                .run_stateful_proxy_loop(
                    BufReader::new(proxy_client_read),
                    proxy_client_write,
                    proxy_backend_read,
                    proxy_backend_write,
                    state,
                    backend_id,
                )
                .await
        });

        let mut response_reader = crate::session::multiline_framing::TestResponseReader::new();
        let commands = [
            (
                &b"GROUP alt.test\r\n"[..],
                crate::protocol::RequestKind::Group,
            ),
            (
                &b"ARTICLE <art@example>\r\n"[..],
                crate::protocol::RequestKind::Article,
            ),
            (
                &b"HEAD <head@example>\r\n"[..],
                crate::protocol::RequestKind::Head,
            ),
            (
                &b"BODY <body@example>\r\n"[..],
                crate::protocol::RequestKind::Body,
            ),
            (
                &b"STAT <stat@example>\r\n"[..],
                crate::protocol::RequestKind::Stat,
            ),
            (
                &b"ARTICLE <missing@example>\r\n"[..],
                crate::protocol::RequestKind::Article,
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
        ];
        for (cmd, kind) in commands {
            client_end.write_all(cmd).await.unwrap();
            client_end.flush().await.unwrap();
            let _ = response_reader
                .read_response(&mut client_end, kind)
                .await
                .unwrap();
        }

        // Send a final command whose reply is truncated when the backend disconnects.
        client_end
            .write_all(b"ARTICLE <truncated@example>\r\n")
            .await
            .unwrap();
        client_end.flush().await.unwrap();
        let mut partial = vec![0u8; b"220 9 <truncated@example>\r\npartial".len()];
        tokio::io::AsyncReadExt::read_exact(&mut client_end, &mut partial)
            .await
            .unwrap();
        let mut eof = [0u8; 1];
        assert_eq!(
            tokio::io::AsyncReadExt::read(&mut client_end, &mut eof)
                .await
                .unwrap(),
            0
        );

        let outcome = proxy_task.await.unwrap().unwrap();
        backend_task.await.unwrap();
        assert_eq!(
            outcome.disposition(),
            super::StatefulExitDisposition::RetireBackend
        );

        let stats = &metrics.snapshot(None).backend_stats[0];
        assert_eq!(stats.total_commands.get(), 10);
        assert_eq!(
            stats.article_count.get(),
            3,
            "ARTICLE 220 + HEAD 221 + BODY 222 counted; truncated ARTICLE excluded"
        );
        assert_eq!(
            stats.article_bytes_total.get(),
            (article_reply.len() + head_reply.len() + body_reply.len()) as u64
        );
        assert_eq!(stats.errors_4xx.get(), 2, "430 + 411 counted; 423 excluded");
        assert_eq!(stats.errors_5xx.get(), 1, "500 counted");
        assert_eq!(stats.errors.get(), 3, "430 + 411 + 500 total errors");
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        #[test]
        fn prop_stateful_status_budget_tracks_per_reply_wait_and_resets_on_progress(
            ops in proptest::collection::vec(
                (0u8..4u8, proptest::option::of(0u64..=4u64), 0u64..=20_000u64),
                1..=40,
            ),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .expect("paused runtime");

            rt.block_on(async move {
                let full = crate::constants::timeout::BACKEND_READ;
                let mut budget = super::StatefulStatusBudget::default();
                let mut model: Option<(u64, std::time::Duration)> = None;

                for (op, reply_id, wait_ms) in ops {
                    match op {
                        // Query deadline for current front reply ID.
                        0 => {
                            let now = tokio::time::Instant::now();
                            let got = budget.deadline_for(reply_id);
                            match reply_id {
                                None => assert!(got.is_none()),
                                Some(id) => {
                                    let expected_rem = match model {
                                        Some((active_id, rem)) if active_id == id => rem,
                                        _ => {
                                            model = Some((id, full));
                                            full
                                        }
                                    };
                                    assert_eq!(got, Some((id, now + expected_rem, expected_rem)));
                                }
                            }
                        }
                        // Record elapsed status wait for a reply ID.
                        1 => {
                            if let Some(id) = reply_id {
                                let elapsed = std::time::Duration::from_millis(wait_ms);
                                budget.record_wait_elapsed(id, elapsed);
                                if let Some((active_id, rem)) = &mut model
                                    && *active_id == id
                                {
                                    *rem = rem.saturating_sub(elapsed);
                                }
                            }
                        }
                        // Sync after backend read progress.
                        2 => {
                            budget.sync_after_progress(reply_id);
                            match (model, reply_id) {
                                (Some((active_id, _)), Some(curr)) if active_id == curr => {}
                                _ => model = None,
                            }
                        }
                        // Advance Tokio clock without affecting stored remaining duration.
                        _ => {
                            tokio::time::advance(std::time::Duration::from_millis(wait_ms)).await;
                        }
                    }
                }
            });
        }

        #[test]
        fn prop_stateful_exit_disposition_separates_client_and_backend_errors(
            prefix_cmds in 0usize..=4usize,
            exit_kind in 0u8..4u8,
        ) {
            // exit_kind:
            //   0 = client sends QUIT and closes -> RetireClient
            //   1 = client closes stream (EOF) -> RetireClient
            //   2 = backend closes stream while idle -> RetireBackend
            //   3 = backend closes mid-reply before terminator -> RetireBackend
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let metrics = crate::metrics::MetricsCollector::new(1);
                let session = crate::session::ClientSession::builder(
                    crate::types::ClientAddress::from(
                        "127.0.0.1:41234".parse::<std::net::SocketAddr>().unwrap(),
                    ),
                    crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4),
                    std::sync::Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
                    metrics.clone(),
                )
                .build();

                let state = crate::session::state::SessionLoopState::new(false);
                let backend_id = crate::types::BackendId::from_index(0);
                let (mut client_end, proxy_client_end) = tokio::io::duplex(4096);
                let (proxy_backend_end, backend_end) = tokio::io::duplex(4096);
                let (backend_read, mut backend_write) = tokio::io::split(backend_end);
                let mut backend_reader = BufReader::new(backend_read);

                let backend_task = tokio::spawn(async move {
                    let mut line = Vec::new();
                    let mut handled = 0usize;
                    while handled < prefix_cmds {
                        line.clear();
                        match backend_reader.read_until(b'\n', &mut line).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {
                                handled += 1;
                                backend_write
                                    .write_all(b"111 20261206120000\r\n")
                                    .await
                                    .unwrap();
                                backend_write.flush().await.unwrap();
                            }
                        }
                    }

                    match exit_kind {
                        0 | 1 => {
                            // Keep backend open until proxy finishes retiring client side.
                            line.clear();
                            let _ = backend_reader.read_until(b'\n', &mut line).await;
                        }
                        2 => {
                            // Close backend cleanly while idle.
                            drop(backend_write);
                        }
                        _ => {
                            // Accept one more command, send a partial multiline body, then drop.
                            line.clear();
                            if backend_reader.read_until(b'\n', &mut line).await.unwrap_or(0) > 0 {
                                let _ = backend_write
                                    .write_all(b"222 0 <cut@example.com>\r\npartial-body")
                                    .await;
                                let _ = backend_write.flush().await;
                            }
                            drop(backend_write);
                        }
                    }
                });

                let (proxy_client_read, proxy_client_write) = tokio::io::split(proxy_client_end);
                let (proxy_backend_read, proxy_backend_write) = tokio::io::split(proxy_backend_end);
                let proxy_task = tokio::spawn(async move {
                    session
                        .run_stateful_proxy_loop(
                            BufReader::new(proxy_client_read),
                            proxy_client_write,
                            proxy_backend_read,
                            proxy_backend_write,
                            state,
                            backend_id,
                        )
                        .await
                });

                let mut response_reader =
                    crate::session::multiline_framing::TestResponseReader::new();
                for _ in 0..prefix_cmds {
                    client_end.write_all(b"DATE\r\n").await.unwrap();
                    client_end.flush().await.unwrap();
                    let reply = response_reader
                        .read_response(&mut client_end, crate::protocol::RequestKind::Date)
                        .await
                        .unwrap();
                    assert_eq!(reply.as_bytes(), b"111 20261206120000\r\n");
                }

                match exit_kind {
                    0 => {
                        client_end.write_all(b"QUIT\r\n").await.unwrap();
                        client_end.flush().await.unwrap();
                        let quit_reply = response_reader
                            .read_response(&mut client_end, crate::protocol::RequestKind::Quit)
                            .await
                            .unwrap();
                        assert_eq!(quit_reply.as_bytes(), crate::protocol::CONNECTION_CLOSING);
                        drop(client_end);
                    }
                    1 => {
                        drop(client_end);
                    }
                    2 => {
                        let mut eof = [0u8; 1];
                        assert_eq!(
                            tokio::io::AsyncReadExt::read(&mut client_end, &mut eof)
                                .await
                                .unwrap(),
                            0
                        );
                        drop(client_end);
                    }
                    _ => {
                        client_end
                            .write_all(b"BODY <cut@example.com>\r\n")
                            .await
                            .unwrap();
                        client_end.flush().await.unwrap();
                        let mut buf = [0u8; 256];
                        while tokio::io::AsyncReadExt::read(&mut client_end, &mut buf)
                            .await
                            .unwrap()
                            > 0
                        {}
                        drop(client_end);
                    }
                }

                let outcome = proxy_task.await.unwrap().unwrap();
                backend_task.await.unwrap();

                let expected_disposition = match exit_kind {
                    0 | 1 => super::StatefulExitDisposition::RetireClient,
                    _ => super::StatefulExitDisposition::RetireBackend,
                };
                assert_eq!(
                    outcome.disposition(),
                    expected_disposition,
                    "exit_kind={exit_kind} must classify client vs backend termination accurately"
                );

                let stats = &metrics.snapshot(None).backend_stats[0];
                let expected_cmds = prefix_cmds as u64 + u64::from(exit_kind == 3);
                assert_eq!(stats.total_commands.get(), expected_cmds);
                assert_eq!(
                    stats.article_count.get(),
                    0,
                    "truncated BODY must never increment article_count"
                );
            });
        }
    }
}
