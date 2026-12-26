//! Per-command routing mode handler and command dispatch
//!
//! This module implements the command loop for per-command routing where each
//! command can be routed to a different backend. The actual routing, backend
//! execution, and cache logic are split into sub-modules:
//!
//! - [`article_retry`](super::article_retry): Availability-aware backend selection and retry logic
//! - [`command_execution`](super::command_execution): Single-backend command execution and response writing
//! - [`cache_operations`](super::cache_operations): Cache lookups, upserts, and tier helpers

use super::{BackendLease, release_backend_lease};

use crate::protocol::single_line::CommandReader;
use crate::protocol::{
    AUTH_REQUIRED_FOR_COMMAND, RequestCacheStatus, RequestContext, RequestKind,
    RequestResponseMetadata, StatusCode, codes,
};
use crate::session::common;
use crate::session::{ClientAuthState, ClientSession, connection};
use anyhow::Result;
use smallvec::SmallVec;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tracing::{debug, warn};

use crate::command::{AuthAction, AuthenticationAccess, CommandHandler, CommandPlan};
use crate::router::BackendSelector;
use crate::session::SessionError;
use crate::types::{BackendToClientBytes, ClientToBackendBytes, TransferMetrics};

fn safe_command_log_label(request: &RequestContext) -> &str {
    std::str::from_utf8(request.verb()).unwrap_or("<non-utf8-command>")
}

/// Result of executing a routing decision
enum CommandResult {
    /// Continue processing commands
    Continue,
}

/// Result of processing a single command
enum SingleCommandResult {
    /// Continue processing commands
    Continue,
    /// A terminal response has been delivered and accounted for.
    Quit,
}

/// A classified command plan whose request-borrowing evidence has been reduced
/// to the execution data needed after the request is mutably borrowed.
///
/// Authentication arguments are copied because `CommandPlan` borrows them from
/// the request. The classification itself still happens exactly once.
enum ExecutableCommandPlan {
    InterceptAuth(OwnedAuthAction),
    Reject(crate::command::RejectResponse),
    Forward,
    RequireAuth,
    SwitchToStateful,
    InterceptCapabilities,
}

enum OwnedAuthAction {
    RequestPassword(String),
    RequestPasswordBytes(Vec<u8>),
    ValidateAndRespondBytes(Vec<u8>),
    ValidateAndRespond { password: String },
    UnknownSubcommand,
}

impl From<CommandPlan<'_>> for ExecutableCommandPlan {
    fn from(plan: CommandPlan<'_>) -> Self {
        match plan {
            CommandPlan::InterceptAuth(AuthAction::RequestPassword(username)) => {
                Self::InterceptAuth(OwnedAuthAction::RequestPassword(username.to_owned()))
            }
            CommandPlan::InterceptAuth(AuthAction::ValidateAndRespond { password }) => {
                Self::InterceptAuth(OwnedAuthAction::ValidateAndRespond {
                    password: password.to_owned(),
                })
            }
            CommandPlan::InterceptAuth(AuthAction::RequestPasswordBytes(username)) => {
                Self::InterceptAuth(OwnedAuthAction::RequestPasswordBytes(username.to_vec()))
            }
            CommandPlan::InterceptAuth(AuthAction::ValidateAndRespondBytes { password }) => {
                Self::InterceptAuth(OwnedAuthAction::ValidateAndRespondBytes(password.to_vec()))
            }
            CommandPlan::InterceptAuth(AuthAction::UnknownSubcommand) => {
                Self::InterceptAuth(OwnedAuthAction::UnknownSubcommand)
            }
            CommandPlan::Reject(response) => Self::Reject(response),
            CommandPlan::Forward => Self::Forward,
            CommandPlan::RequireAuth => Self::RequireAuth,
            CommandPlan::SwitchToStateful(_) => Self::SwitchToStateful,
            CommandPlan::InterceptCapabilities => Self::InterceptCapabilities,
        }
    }
}

impl OwnedAuthAction {
    fn as_borrowed(&self) -> AuthAction<'_> {
        match self {
            Self::RequestPassword(username) => AuthAction::RequestPassword(username),
            Self::ValidateAndRespond { password } => AuthAction::ValidateAndRespond { password },
            Self::RequestPasswordBytes(username) => AuthAction::RequestPasswordBytes(username),
            Self::ValidateAndRespondBytes(password) => {
                AuthAction::ValidateAndRespondBytes { password }
            }
            Self::UnknownSubcommand => AuthAction::UnknownSubcommand,
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "the owned stateful handoff avoids a heap allocation on this rare transition"
)]
enum BatchLoopAction {
    Continue,
    Break,
    SwitchToStateful(crate::command::StatefulHandoff),
}

/// Shared parameters for command execution and single-command processing
struct CommandExecutionParams<'a> {
    request: &'a mut RequestContext,
    auth_access: AuthenticationAccess,
    router: &'a Arc<BackendSelector>,
    client_writer: &'a mut crate::session::ClientWriter,
    backend_connection: &'a mut Option<BackendLease>,
    auth_username: &'a mut ClientAuthState,
    client_to_backend_bytes: ClientToBackendBytes,
    backend_to_client_bytes: &'a mut BackendToClientBytes,
    transfer_mode: &'a mut super::PassthroughTransferMode,
}

const IDLE_BATCH_LEASE_HOLD_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(20);

#[derive(Clone, Copy, Default, Eq, PartialEq)]
enum IdleLeaseTimerState {
    #[default]
    Disarmed,
    ArmedIdle,
    ArmedActive,
}

/// Session-owned reusable idle timer for retained per-command backend leases.
///
/// Keeping one pinned `Sleep` armed across fast request bursts avoids
/// per-request timer-wheel insert/cancel churn and the reactor `eventfd` wakeup
/// Tokio triggers when registering an earlier deadline on every `d=1` request.
#[derive(Default)]
struct IdleLeaseTimer {
    sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
    state: IdleLeaseTimerState,
}

impl IdleLeaseTimer {
    #[inline]
    fn note_activity(&mut self) {
        if self.state == IdleLeaseTimerState::ArmedIdle {
            self.state = IdleLeaseTimerState::ArmedActive;
        }
    }

    #[inline]
    fn arm_if_needed(&mut self) {
        if self.state == IdleLeaseTimerState::Disarmed {
            let deadline = tokio::time::Instant::now() + IDLE_BATCH_LEASE_HOLD_TIMEOUT;
            match self.sleep.as_mut() {
                Some(sleep) => sleep.as_mut().reset(deadline),
                None => self.sleep = Some(Box::pin(tokio::time::sleep_until(deadline))),
            }
            self.state = IdleLeaseTimerState::ArmedIdle;
        }
    }

    #[inline]
    fn poll_sleep(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        let sleep = self
            .sleep
            .as_mut()
            .expect("idle lease timer must be armed before polling");
        std::future::Future::poll(sleep.as_mut(), cx)
    }

    /// Return `true` when no activity occurred since arming and the lease should
    /// be released; otherwise re-arm for another idle interval.
    fn on_elapsed(&mut self) -> bool {
        match self.state {
            IdleLeaseTimerState::ArmedActive => {
                let deadline = tokio::time::Instant::now() + IDLE_BATCH_LEASE_HOLD_TIMEOUT;
                self.sleep
                    .as_mut()
                    .expect("idle lease timer must be initialized when elapsed")
                    .as_mut()
                    .reset(deadline);
                self.state = IdleLeaseTimerState::ArmedIdle;
                false
            }
            IdleLeaseTimerState::ArmedIdle | IdleLeaseTimerState::Disarmed => {
                self.state = IdleLeaseTimerState::Disarmed;
                true
            }
        }
    }
}

#[derive(Default)]
struct BatchBackendConnection {
    conn: Option<BackendLease>,
}

impl BatchBackendConnection {
    fn slot(&mut self) -> &mut Option<BackendLease> {
        &mut self.conn
    }

    fn has_lease_waiters(&self) -> bool {
        self.conn
            .as_ref()
            .is_some_and(BackendLease::has_lease_waiters)
    }

    fn set_reuse(&mut self, reuse: super::BatchLeaseReuse) {
        if let Some(lease) = self.conn.as_mut() {
            lease.reuse = reuse;
        }
    }

    fn complete_success(&mut self) {
        if let Some(lease) = self.conn.take() {
            lease.complete_success();
        }
    }
}

impl Drop for BatchBackendConnection {
    fn drop(&mut self) {
        if let Some(mut lease) = self.conn.take() {
            if lease.connection.response_is_complete()
                && !lease.connection.has_pending_bytes()
                && !lease.connection.has_tls_buffered_plaintext()
            {
                lease.complete_success();
            } else {
                lease.fail_client();
            }
        }
    }
}

struct PerCommandLoopState {
    client_to_backend_bytes: ClientToBackendBytes,
    backend_to_client_bytes: BackendToClientBytes,
    auth_username: ClientAuthState,
    auth_access: AuthenticationAccess,
    transfer_mode: super::PassthroughTransferMode,
}

const MAX_UPSTREAM_ARTICLE_WINDOW: usize = 16;
const WINDOW_COALESCE_BUF_LEN: usize = 4096;

#[derive(Clone, Copy)]
struct WindowGuardTarget<'a> {
    router: &'a Arc<BackendSelector>,
    backend_id: crate::types::BackendId,
}

async fn flush_coalesced_window_buffer<W>(
    writer: &mut W,
    buf: &[u8],
    spans: &[(usize, usize)],
    requests: &mut [ArticleWindowRequest],
    in_flight: &mut usize,
    newly_sent: &mut usize,
    guard_target: Option<WindowGuardTarget<'_>>,
) -> std::io::Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let total = spans.last().map_or(0, |&(_, end)| end);
    let mut written = 0usize;
    let mut next_span = 0usize;
    while written < total {
        match writer.write(&buf[written..total]).await {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write coalesced window requests",
                ));
            }
            Ok(n) => {
                written += n;
                while let Some(&(route_index, end_offset)) = spans.get(next_span) {
                    if written < end_offset {
                        break;
                    }
                    requests[route_index].mark_sent(guard_target);
                    *newly_sent += 1;
                    *in_flight += 1;
                    next_span += 1;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

async fn write_coalesced_window_requests<'a, W, F, M>(
    writer: &mut W,
    requests: &mut [ArticleWindowRequest],
    guard_target: Option<WindowGuardTarget<'_>>,
    request_at: F,
    record_commands: M,
) -> std::io::Result<usize>
where
    W: tokio::io::AsyncWrite + Unpin,
    F: Fn(usize) -> &'a crate::protocol::RequestContext,
    M: FnMut(u64),
{
    write_coalesced_window_requests_from(
        writer,
        requests,
        0,
        0,
        guard_target,
        request_at,
        record_commands,
    )
    .await
}

async fn write_coalesced_window_requests_inner<'a, W, F>(
    writer: &mut W,
    requests: &mut [ArticleWindowRequest],
    start_index: usize,
    mut in_flight: usize,
    newly_sent: &mut usize,
    guard_target: Option<WindowGuardTarget<'_>>,
    request_at: F,
) -> std::io::Result<usize>
where
    W: tokio::io::AsyncWrite + Unpin,
    F: Fn(usize) -> &'a crate::protocol::RequestContext,
{
    let mut buf = [0u8; WINDOW_COALESCE_BUF_LEN];
    let mut spans = [(0usize, 0usize); MAX_UPSTREAM_ARTICLE_WINDOW];
    let mut buffered = 0usize;
    let mut buffered_count = 0usize;
    let mut wrote_any = false;

    for i in start_index..requests.len() {
        if in_flight + buffered_count == MAX_UPSTREAM_ARTICLE_WINDOW {
            break;
        }
        if !requests[i].needs_unsent_upstream_request() {
            continue;
        }
        let request = request_at(i);
        let wire_len = request.request_wire_len().get();
        if buffered > 0 && buffered.saturating_add(wire_len) > WINDOW_COALESCE_BUF_LEN {
            flush_coalesced_window_buffer(
                writer,
                &buf,
                &spans[..buffered_count],
                requests,
                &mut in_flight,
                newly_sent,
                guard_target,
            )
            .await?;
            buffered = 0;
            buffered_count = 0;
        }
        if wire_len > WINDOW_COALESCE_BUF_LEN {
            request.write_wire_to(writer).await?;
            requests[i].mark_sent(guard_target);
            *newly_sent += 1;
            in_flight += 1;
        } else {
            buffered += request.write_wire_into(&mut buf[buffered..]);
            spans[buffered_count] = (i, buffered);
            buffered_count += 1;
        }
        wrote_any = true;
    }

    if buffered > 0 {
        flush_coalesced_window_buffer(
            writer,
            &buf,
            &spans[..buffered_count],
            requests,
            &mut in_flight,
            newly_sent,
            guard_target,
        )
        .await?;
    }
    if wrote_any {
        writer.flush().await?;
    }
    Ok(in_flight)
}

struct SentWindowCommandsGuard<M: FnMut(u64)> {
    sent: usize,
    record_commands: M,
}

impl<M: FnMut(u64)> Drop for SentWindowCommandsGuard<M> {
    fn drop(&mut self) {
        if self.sent > 0 {
            (self.record_commands)(self.sent as u64);
        }
    }
}

async fn write_coalesced_window_requests_from<'a, W, F, M>(
    writer: &mut W,
    requests: &mut [ArticleWindowRequest],
    start_index: usize,
    in_flight: usize,
    guard_target: Option<WindowGuardTarget<'_>>,
    request_at: F,
    record_commands: M,
) -> std::io::Result<usize>
where
    W: tokio::io::AsyncWrite + Unpin,
    F: Fn(usize) -> &'a crate::protocol::RequestContext,
    M: FnMut(u64),
{
    let mut guard = SentWindowCommandsGuard {
        sent: 0,
        record_commands,
    };
    write_coalesced_window_requests_inner(
        writer,
        requests,
        start_index,
        in_flight,
        &mut guard.sent,
        guard_target,
        request_at,
    )
    .await
}

enum ArticleWindowRequest {
    SendUpstream {
        backend: crate::router::ArticleBackend,
        availability: crate::cache::ArticleAvailability,
        guard: Option<crate::router::CommandGuard>,
        sent: bool,
    },
    KnownMissing,
}

impl ArticleWindowRequest {
    const fn needs_upstream_request(&self) -> bool {
        matches!(self, Self::SendUpstream { .. })
    }

    const fn needs_unsent_upstream_request(&self) -> bool {
        matches!(self, Self::SendUpstream { sent: false, .. })
    }

    fn mark_sent(&mut self, guard_target: Option<WindowGuardTarget<'_>>) {
        if let Self::SendUpstream { sent, guard, .. } = self {
            *sent = true;
            if guard.is_none()
                && let Some(target) = guard_target
            {
                *guard = Some(BackendSelector::guard_for_manual_backend(
                    Arc::clone(target.router),
                    target.backend_id,
                ));
            }
        }
    }
}

struct SingleBackendArticleWindow<'a> {
    backend_id: crate::types::BackendId,
    availability_slot: crate::cache::AvailabilitySlot,
    provider: &'a crate::pool::DeadpoolConnectionProvider,
}

struct UpstreamRequestIndex(usize);

struct RoutedArticleWindow<'a> {
    target: SingleBackendArticleWindow<'a>,
    requests: SmallVec<[ArticleWindowRequest; 32]>,
    first_upstream_request: UpstreamRequestIndex,
}

#[expect(
    clippy::large_enum_variant,
    reason = "routing keeps its bounded request window inline on the forwarding hot path"
)]
enum ArticleWindowRouting<'a> {
    AllKnownMissing,
    SendUpstream(RoutedArticleWindow<'a>),
}

struct SentArticleWindow {
    backend_id: crate::types::BackendId,
    requests: SmallVec<[ArticleWindowRequest; 32]>,
    in_flight: usize,
    conn: crate::pool::ConnectionGuard,
}

struct AccountedPipelineCommandIndex(usize);

enum ArticleWindowExecution {
    ForwardedAllResponses,
    RetryAllSequentially,
}

#[expect(
    clippy::large_enum_variant,
    reason = "the sent typestate owns the live connection without a hot-path heap allocation"
)]
enum ArticleWindowSend {
    Sent(SentArticleWindow),
    RetryAllSequentially,
}

struct PipelineCommandParams<'a> {
    router: &'a Arc<BackendSelector>,
    client_writer: &'a mut crate::session::ClientWriter,
    state: &'a mut PerCommandLoopState,
    batch: &'a mut crate::session::handlers::pipeline::RequestBatch,
    backend_connection: &'a mut BatchBackendConnection,
}

#[allow(clippy::large_enum_variant)]
enum WindowConn {
    Guard(crate::pool::ConnectionGuard),
    #[cfg(target_os = "linux")]
    Spliced(crate::session::multiline_framing::SplicedConnection),
}

impl WindowConn {
    #[cfg(target_os = "linux")]
    fn writer(&mut self) -> impl tokio::io::AsyncWrite + Unpin + '_ {
        enum WindowWriter<G, S> {
            Guard(G),
            Spliced(S),
        }
        impl<G, S> tokio::io::AsyncWrite for WindowWriter<G, S>
        where
            G: tokio::io::AsyncWrite + Unpin,
            S: tokio::io::AsyncWrite + Unpin,
        {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                match self.get_mut() {
                    Self::Guard(w) => std::pin::Pin::new(w).poll_write(cx, buf),
                    Self::Spliced(w) => std::pin::Pin::new(w).poll_write(cx, buf),
                }
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                match self.get_mut() {
                    Self::Guard(w) => std::pin::Pin::new(w).poll_flush(cx),
                    Self::Spliced(w) => std::pin::Pin::new(w).poll_flush(cx),
                }
            }

            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                match self.get_mut() {
                    Self::Guard(w) => std::pin::Pin::new(w).poll_shutdown(cx),
                    Self::Spliced(w) => std::pin::Pin::new(w).poll_shutdown(cx),
                }
            }
        }
        match self {
            Self::Guard(conn) => WindowWriter::Guard(conn.writer()),
            Self::Spliced(conn) => WindowWriter::Spliced(conn.writer()),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn writer(&mut self) -> impl tokio::io::AsyncWrite + Unpin + '_ {
        let Self::Guard(conn) = self;
        conn.writer()
    }

    fn fail_client(
        self,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
        pool: &crate::pool::BufferPool,
    ) {
        match self {
            Self::Guard(conn) => conn.fail_client(),
            #[cfg(target_os = "linux")]
            Self::Spliced(conn) => conn.fail_client(pool),
        }
    }

    fn fail_backend(
        self,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
        pool: &crate::pool::BufferPool,
    ) {
        match self {
            Self::Guard(conn) => conn.fail_backend(),
            #[cfg(target_os = "linux")]
            Self::Spliced(conn) => conn.fail_backend(pool),
        }
    }

    fn into_clean_guard(
        self,
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
        pool: &crate::pool::BufferPool,
    ) -> crate::session::multiline_framing::CleanGuardOutcome<Self> {
        use crate::session::multiline_framing::CleanGuardOutcome;
        match self {
            Self::Guard(conn) => CleanGuardOutcome::Clean(conn),
            #[cfg(target_os = "linux")]
            Self::Spliced(conn) => match conn.into_clean_guard(pool) {
                CleanGuardOutcome::Clean(guard) => CleanGuardOutcome::Clean(guard),
                CleanGuardOutcome::Dirty(spliced) => {
                    CleanGuardOutcome::Dirty(Self::Spliced(spliced))
                }
            },
        }
    }
}

struct WindowSequentialRetry<'a> {
    backend_id: crate::types::BackendId,
    start_index: usize,
    conn: Option<WindowConn>,
    requests: SmallVec<[ArticleWindowRequest; 32]>,
    reason: &'static str,
    error: &'a (dyn std::fmt::Display + Sync),
}

struct WindowLookupRefusal<'a> {
    backend_id: crate::types::BackendId,
    index: usize,
    refused_conn: Option<Box<crate::pool::ConnectionGuard>>,
    status_code: crate::protocol::StatusCode,
    in_flight: &'a mut usize,
    requests: &'a mut SmallVec<[ArticleWindowRequest; 32]>,
}

enum WindowRefusalAction {
    ContinueWindow(Box<crate::pool::ConnectionGuard>),
    FinishedSequentially,
}

impl PerCommandLoopState {
    const fn new(auth_access: AuthenticationAccess) -> Self {
        Self {
            client_to_backend_bytes: ClientToBackendBytes::zero(),
            backend_to_client_bytes: BackendToClientBytes::zero(),
            auth_username: ClientAuthState::anonymous(),
            auth_access,
            transfer_mode: super::PassthroughTransferMode::Buffered,
        }
    }

    const fn transfer_metrics(&self) -> TransferMetrics {
        TransferMetrics {
            client_to_backend: self.client_to_backend_bytes,
            backend_to_client: self.backend_to_client_bytes,
        }
    }
}

fn record_local_response(request: &mut RequestContext, status: u16, response: &[u8]) {
    request.record_local_response(RequestResponseMetadata::new(
        StatusCode::new(status),
        response.len().into(),
    ));
}

impl ClientSession {
    async fn handle_intercept_auth(
        &self,
        auth_action: AuthAction<'_>,
        client_writer: &mut crate::session::ClientWriter,
        auth_username: &mut ClientAuthState,
    ) -> std::result::Result<common::AuthResult, SessionError> {
        debug!("Client {} decision: InterceptAuth", self.client_addr);
        let client_write = client_writer.get_mut();
        common::handle_auth_command(
            &self.auth_handler,
            auth_action,
            client_write,
            auth_username,
            &self.auth_state,
        )
        .await
        .map_err(SessionError::from)
    }

    async fn handle_forward_decision(
        &self,
        params: CommandExecutionParams<'_>,
    ) -> std::result::Result<CommandResult, SessionError> {
        let CommandExecutionParams {
            request,
            router,
            client_writer,
            backend_connection,
            mut client_to_backend_bytes,
            backend_to_client_bytes,
            transfer_mode,
            ..
        } = params;
        debug!(
            "Client {} decision: Forward kind={:?}, verb={:?}",
            self.client_addr,
            request.kind(),
            request.verb()
        );
        self.route_and_execute_request(
            router.clone(),
            request,
            crate::session::handlers::article_retry::RequestExecutionIo {
                client_writer,
                backend_connection,
                client_to_backend_bytes: &mut client_to_backend_bytes,
                backend_to_client_bytes,
                transfer_mode,
            },
        )
        .await?;
        Ok(CommandResult::Continue)
    }

    async fn handle_require_auth(
        &self,
        request: &mut RequestContext,
        client_writer: &mut crate::session::ClientWriter,
        backend_to_client_bytes: &mut BackendToClientBytes,
    ) -> std::result::Result<CommandResult, SessionError> {
        debug!("Client {} decision: RequireAuth", self.client_addr);
        let client_write = client_writer.get_mut();
        client_write.write_all(AUTH_REQUIRED_FOR_COMMAND).await?;
        record_local_response(request, codes::AUTH_REQUIRED, AUTH_REQUIRED_FOR_COMMAND);
        *backend_to_client_bytes = backend_to_client_bytes.add(AUTH_REQUIRED_FOR_COMMAND.len());
        Ok(CommandResult::Continue)
    }

    async fn handle_rejected_request(
        &self,
        request: &mut RequestContext,
        response: crate::command::RejectResponse,
        client_writer: &mut crate::session::ClientWriter,
        backend_to_client_bytes: &mut BackendToClientBytes,
    ) -> std::result::Result<CommandResult, SessionError> {
        debug!("Client {} decision: Reject", self.client_addr);
        let client_write = client_writer.get_mut();
        client_write.write_all(response.as_bytes()).await?;
        request.record_local_response(response.metadata());
        *backend_to_client_bytes = backend_to_client_bytes.add(response.len());
        Ok(CommandResult::Continue)
    }

    async fn resolve_hybrid_extension_caps(
        &self,
        router: &Arc<BackendSelector>,
    ) -> crate::session::backend::ExtensionCaps {
        use crate::session::backend::ExtensionCaps;
        use futures::{StreamExt, stream::FuturesUnordered};

        if router.backend_count().get() == 0 {
            return ExtensionCaps::NONE;
        }
        let backend_ids = router.backend_count().backend_ids();

        let mut acc = ExtensionCaps {
            over: true,
            hdr: true,
        };
        let mut to_probe = Vec::new();
        for backend_id in backend_ids {
            let Some(provider) = router.backend_provider(backend_id) else {
                return ExtensionCaps::NONE;
            };
            if let Some(cached) = provider.cached_extension_caps() {
                acc = acc.intersect(cached);
                if acc == ExtensionCaps::NONE {
                    return ExtensionCaps::NONE;
                }
            } else if !provider.should_probe_extension_caps() {
                return ExtensionCaps::NONE;
            } else {
                to_probe.push((backend_id, provider));
            }
        }
        if to_probe.is_empty() {
            return acc;
        }

        let probe_request = RequestContext::from_verb_args(b"CAPABILITIES", b"");
        let mut pending = FuturesUnordered::new();
        for (backend_id, provider) in to_probe {
            let buffer_pool = &self.buffer_pool;
            let metrics = &self.metrics;
            let probe_request = &probe_request;
            pending.push(async move {
                let Ok(idle_conn) = provider
                    .checkout_connection_guard_for_request_with_wait_timeout(
                        probe_request,
                        crate::constants::timeout::PROBE_POOL_WAIT,
                    )
                    .await
                else {
                    provider.record_extension_caps_transient_failure();
                    return ExtensionCaps::NONE;
                };
                let mut conn = idle_conn.activate();
                let result =
                    tokio::time::timeout(crate::constants::timeout::PRECHECK_QUERY, async {
                        crate::session::multiline_framing::probe_extensions(
                            &mut conn,
                            buffer_pool,
                            provider,
                            metrics,
                            backend_id,
                        )
                        .await
                    })
                    .await;
                match result {
                    Ok(Ok(caps)) => {
                        conn.complete_success();
                        caps
                    }
                    Ok(Err(error)) => {
                        debug!(
                            backend = backend_id.as_index(),
                            error = %error,
                            "Lazy CAPABILITIES probe failed; omitting optional extensions"
                        );
                        ExtensionCaps::NONE
                    }
                    Err(_) => {
                        provider.record_extension_caps_transient_failure();
                        debug!(
                            backend = backend_id.as_index(),
                            timeout = ?crate::constants::timeout::PRECHECK_QUERY,
                            "Lazy CAPABILITIES probe timed out; omitting optional extensions"
                        );
                        ExtensionCaps::NONE
                    }
                }
            });
        }

        while let Some(caps) = pending.next().await {
            acc = acc.intersect(caps);
            if acc == ExtensionCaps::NONE {
                return ExtensionCaps::NONE;
            }
        }
        acc
    }

    async fn handle_capabilities_request(
        &self,
        request: &mut RequestContext,
        auth_access: AuthenticationAccess,
        router: &Arc<BackendSelector>,
        client_writer: &mut crate::session::ClientWriter,
        backend_to_client_bytes: &mut BackendToClientBytes,
    ) -> std::result::Result<CommandResult, SessionError> {
        debug!(
            "Client {} decision: InterceptCapabilities",
            self.client_addr
        );
        let routing_mode = self.mode_state.routing_mode();
        let extensions = if matches!(routing_mode, crate::config::RoutingMode::Hybrid) {
            self.resolve_hybrid_extension_caps(router).await
        } else {
            crate::session::backend::ExtensionCaps::NONE
        };
        let capabilities = crate::session::backend::capabilities_response_for_extensions(
            routing_mode,
            !auth_access.can_access_backend(),
            extensions,
        );
        let client_write = client_writer.get_mut();
        client_write.write_all(capabilities).await?;
        record_local_response(request, codes::CAPABILITY_LIST, capabilities);
        *backend_to_client_bytes = backend_to_client_bytes.add(capabilities.len());
        Ok(CommandResult::Continue)
    }

    /// Process a single command (handles QUIT, auth, routing decision)
    ///
    /// Returns `SingleCommandResult` indicating whether to continue, quit, or switch to stateful mode.
    async fn process_single_command(
        &self,
        params: CommandExecutionParams<'_>,
    ) -> std::result::Result<SingleCommandResult, SessionError> {
        let CommandExecutionParams {
            request,
            auth_access,
            router,
            client_writer,
            backend_connection,
            auth_username,
            client_to_backend_bytes,
            backend_to_client_bytes,
            transfer_mode,
        } = params;
        let plan = ExecutableCommandPlan::from(CommandHandler::classify_request(
            request,
            auth_access,
            self.mode_state.routing_mode(),
        ));
        self.process_single_command_with_plan(
            CommandExecutionParams {
                request,
                auth_access,
                router,
                client_writer,
                backend_connection,
                auth_username,
                client_to_backend_bytes,
                backend_to_client_bytes,
                transfer_mode,
            },
            plan,
        )
        .await
    }

    async fn process_single_command_with_plan(
        &self,
        params: CommandExecutionParams<'_>,
        plan: ExecutableCommandPlan,
    ) -> std::result::Result<SingleCommandResult, SessionError> {
        let CommandExecutionParams {
            request,
            auth_access,
            router,
            client_writer,
            backend_connection,
            auth_username,
            client_to_backend_bytes,
            backend_to_client_bytes,
            transfer_mode,
        } = params;

        // Handle QUIT locally
        if request.kind() == RequestKind::Quit && request.args().is_empty() {
            release_backend_lease(backend_connection);
        }
        let quit_status = {
            let client_write = client_writer.get_mut();
            common::handle_quit_command(request, &mut *client_write).await?
        };
        if let common::QuitStatus::Quit(bytes) = quit_status {
            record_local_response(
                request,
                codes::CONNECTION_CLOSING,
                crate::protocol::CONNECTION_CLOSING,
            );
            *backend_to_client_bytes = backend_to_client_bytes.add_u64(bytes.into());
            return Ok(SingleCommandResult::Quit);
        }

        match plan {
            ExecutableCommandPlan::InterceptAuth(auth_action) => {
                release_backend_lease(backend_connection);
                let result = self
                    .handle_intercept_auth(auth_action.as_borrowed(), client_writer, auth_username)
                    .await?;
                if matches!(result, common::AuthResult::Authenticated { .. }) {
                    common::on_authentication_success(
                        self.client_id(),
                        self.client_addr,
                        auth_username.username().map(str::to_owned),
                        self.mode_state.routing_mode(),
                        self.connection_stats(),
                        |username| self.set_username(username),
                    );
                }
                request.record_local_response(result.response_metadata());
                *backend_to_client_bytes =
                    backend_to_client_bytes.add_u64(result.bytes_written().as_u64());
                Ok(SingleCommandResult::Continue)
            }
            ExecutableCommandPlan::Forward => self
                .handle_forward_decision(CommandExecutionParams {
                    request,
                    auth_access,
                    router,
                    client_writer,
                    backend_connection,
                    auth_username,
                    client_to_backend_bytes,
                    backend_to_client_bytes,
                    transfer_mode,
                })
                .await
                .map(|CommandResult::Continue| {
                    if request
                        .response_status()
                        .is_some_and(|status| status.as_u16() == codes::SERVICE_UNAVAILABLE)
                    {
                        SingleCommandResult::Quit
                    } else {
                        SingleCommandResult::Continue
                    }
                }),
            ExecutableCommandPlan::RequireAuth => {
                release_backend_lease(backend_connection);
                self.handle_require_auth(request, client_writer, backend_to_client_bytes)
                    .await
                    .map(|CommandResult::Continue| SingleCommandResult::Continue)
            }
            ExecutableCommandPlan::SwitchToStateful => Err(SessionError::Backend(anyhow::anyhow!(
                "stateful command reached per-command execution after classification"
            ))),
            ExecutableCommandPlan::Reject(response) => {
                release_backend_lease(backend_connection);
                self.handle_rejected_request(
                    request,
                    response,
                    client_writer,
                    backend_to_client_bytes,
                )
                .await
                .map(|CommandResult::Continue| {
                    if super::closes_after_local_reply(request.kind(), response.status()) {
                        SingleCommandResult::Quit
                    } else {
                        SingleCommandResult::Continue
                    }
                })
            }
            ExecutableCommandPlan::InterceptCapabilities => {
                release_backend_lease(backend_connection);
                self.handle_capabilities_request(
                    request,
                    auth_access,
                    router,
                    client_writer,
                    backend_to_client_bytes,
                )
                .await
                .map(|CommandResult::Continue| SingleCommandResult::Continue)
            }
        }
    }

    pub(in crate::session) async fn run_per_command_loop(
        &mut self,
        router: &Arc<BackendSelector>,
        mut client_reader: CommandReader<tokio::net::tcp::OwnedReadHalf>,
        mut client_writer: crate::session::ClientWriter,
    ) -> Result<TransferMetrics, SessionError> {
        debug!("Client {} entering command loop", self.client_addr);
        let mut state = PerCommandLoopState::new(AuthenticationAccess::from_auth_enabled(
            self.auth_handler.is_enabled(),
        ));
        let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
        let mut backend_connection = BatchBackendConnection::default();
        let mut idle_timer = IdleLeaseTimer::default();

        loop {
            if !self
                .read_next_batch(
                    &mut client_reader,
                    &mut batch,
                    state.transfer_metrics(),
                    &mut backend_connection,
                    &mut idle_timer,
                )
                .await
            {
                backend_connection.complete_success();
                break;
            }

            let action = match self
                .handle_command_batch(
                    router,
                    &mut client_writer,
                    &mut state,
                    &mut batch,
                    &mut backend_connection,
                )
                .await
            {
                Ok(action) => action,
                Err(error) => {
                    backend_connection.complete_success();
                    return Err(error);
                }
            };

            match action {
                BatchLoopAction::Continue => {}
                BatchLoopAction::Break => {
                    backend_connection.complete_success();
                    break;
                }
                BatchLoopAction::SwitchToStateful(initial_request) => {
                    backend_connection.complete_success();
                    drop(batch);
                    drop(idle_timer);
                    let client_write = client_writer.into_inner();
                    return self
                        .switch_to_stateful_mode(
                            client_reader,
                            client_write,
                            initial_request,
                            state.client_to_backend_bytes.into(),
                            state.backend_to_client_bytes.into(),
                        )
                        .await;
                }
            }
        }

        Ok(state.transfer_metrics())
    }

    async fn prepare_retained_lease_for_next_batch(
        &self,
        client_reader: &mut CommandReader<tokio::net::tcp::OwnedReadHalf>,
        metrics: TransferMetrics,
        backend_connection: &mut BatchBackendConnection,
        idle_timer: &mut IdleLeaseTimer,
    ) -> bool {
        idle_timer.note_activity();

        let Some(lease) = backend_connection.slot().as_ref() else {
            return true;
        };

        if client_reader.has_buffered_command() {
            if lease.has_lease_waiters() {
                backend_connection.complete_success();
                tokio::task::yield_now().await;
            }
            return true;
        }

        if !client_reader.is_empty() {
            let yield_to_waiters = lease.has_lease_waiters();
            backend_connection.complete_success();
            if yield_to_waiters {
                tokio::task::yield_now().await;
            }
            return true;
        }

        match client_reader.refill() {
            Ok(true) => {
                let has_waiters = backend_connection.has_lease_waiters();
                if !client_reader.has_buffered_command() || has_waiters {
                    backend_connection.complete_success();
                    if has_waiters {
                        tokio::task::yield_now().await;
                    }
                }
                return true;
            }
            Ok(false) => {}
            Err(io_err) => {
                backend_connection.complete_success();
                connection::log_client_error(
                    self.client_addr,
                    connection::ClientAuthLogState::from_authenticated(self.username().is_some()),
                    &io_err,
                    metrics,
                );
                return false;
            }
        }

        let release = {
            let Some(lease) = backend_connection.slot().as_ref() else {
                return true;
            };
            let waiter_notified = lease.idle_lease_release_notified();
            tokio::pin!(waiter_notified);
            waiter_notified.as_mut().enable();
            if lease.has_lease_waiters() {
                true
            } else {
                idle_timer.arm_if_needed();
                loop {
                    tokio::select! {
                        biased;
                        () = &mut waiter_notified => break true,
                        ready = client_reader.readable() => break ready.is_err(),
                        () = std::future::poll_fn(|cx| idle_timer.poll_sleep(cx)) => {
                            if idle_timer.on_elapsed() {
                                break true;
                            }
                        }
                    }
                }
            }
        };

        if release {
            let yield_to_waiters = backend_connection.has_lease_waiters();
            backend_connection.complete_success();
            if yield_to_waiters {
                tokio::task::yield_now().await;
            }
            return true;
        }

        match client_reader.refill() {
            Ok(true) if client_reader.has_buffered_command() => {
                if backend_connection.has_lease_waiters() {
                    backend_connection.complete_success();
                    tokio::task::yield_now().await;
                }
                true
            }
            Ok(_) => {
                let yield_to_waiters = backend_connection.has_lease_waiters();
                backend_connection.complete_success();
                if yield_to_waiters {
                    tokio::task::yield_now().await;
                }
                true
            }
            Err(io_err) => {
                backend_connection.complete_success();
                connection::log_client_error(
                    self.client_addr,
                    connection::ClientAuthLogState::from_authenticated(self.username().is_some()),
                    &io_err,
                    metrics,
                );
                false
            }
        }
    }

    async fn read_next_batch(
        &self,
        client_reader: &mut CommandReader<tokio::net::tcp::OwnedReadHalf>,
        batch: &mut crate::session::handlers::pipeline::RequestBatch,
        metrics: TransferMetrics,
        backend_connection: &mut BatchBackendConnection,
        idle_timer: &mut IdleLeaseTimer,
    ) -> bool {
        if !self
            .prepare_retained_lease_for_next_batch(
                client_reader,
                metrics,
                backend_connection,
                idle_timer,
            )
            .await
        {
            return false;
        }

        match self.read_command_batch(client_reader, batch).await {
            Ok(()) => true,
            Err(e) => {
                if let Some(io_err) = e.downcast_ref::<std::io::Error>() {
                    connection::log_client_error(
                        self.client_addr,
                        connection::ClientAuthLogState::from_authenticated(
                            self.username().is_some(),
                        ),
                        io_err,
                        metrics,
                    );
                } else {
                    debug!("Client {} read error: {}", self.client_addr, e);
                }
                false
            }
        }
    }

    async fn handle_command_batch(
        &self,
        router: &Arc<BackendSelector>,
        client_writer: &mut crate::session::ClientWriter,
        state: &mut PerCommandLoopState,
        batch: &mut crate::session::handlers::pipeline::RequestBatch,
        backend_connection: &mut BatchBackendConnection,
    ) -> Result<BatchLoopAction, SessionError> {
        if let Some(action) = self
            .handle_batch_rejections(batch, client_writer, backend_connection)
            .await?
        {
            return Ok(action);
        }

        self.process_pipelineable_batch(router, client_writer, state, batch, backend_connection)
            .await?;
        let action = self
            .handle_trailing_command(router, client_writer, state, batch, backend_connection)
            .await?;
        backend_connection.set_reuse(super::BatchLeaseReuse::PreferRetained);
        Ok(action)
    }

    async fn handle_batch_rejections(
        &self,
        batch: &crate::session::handlers::pipeline::RequestBatch,
        client_writer: &mut crate::session::ClientWriter,
        backend_connection: &mut BatchBackendConnection,
    ) -> Result<Option<BatchLoopAction>, SessionError> {
        if batch.is_first_oversized() {
            warn!(
                "Client {} sent oversized first command, rejecting with 501",
                self.client_addr
            );
            backend_connection.complete_success();
            let client_write = client_writer.get_mut();
            client_write
                .write_all(crate::protocol::COMMAND_TOO_LONG)
                .await
                .map_err(|e| SessionError::from(anyhow::Error::from(e)))?;
            return Ok(Some(BatchLoopAction::Continue));
        }
        if batch.is_first_invalid() {
            warn!(
                "Client {} sent invalid first command, rejecting with 501",
                self.client_addr
            );
            backend_connection.complete_success();
            let client_write = client_writer.get_mut();
            client_write
                .write_all(crate::protocol::COMMAND_SYNTAX_ERROR_RESPONSE)
                .await
                .map_err(|e| SessionError::from(anyhow::Error::from(e)))?;
            return Ok(Some(BatchLoopAction::Continue));
        }
        if batch.is_empty() {
            debug!("Client {} disconnected", self.client_addr);
            return Ok(Some(BatchLoopAction::Break));
        }

        Ok(None)
    }

    async fn process_pipelineable_batch(
        &self,
        router: &Arc<BackendSelector>,
        client_writer: &mut crate::session::ClientWriter,
        state: &mut PerCommandLoopState,
        batch: &mut crate::session::handlers::pipeline::RequestBatch,
        backend_connection: &mut BatchBackendConnection,
    ) -> Result<(), SessionError> {
        let batch_size = batch.len();
        if batch_size == 0 {
            return Ok(());
        }
        if batch_size > 1 {
            debug!(
                "Client {} pipeline batch: {} pipelineable commands",
                self.client_addr, batch_size
            );
        }

        self.execute_pipelineable_batch(router, client_writer, state, batch, backend_connection)
            .await?;
        if batch_size > 1 {
            self.metrics.record_pipeline_batch(batch_size as u64);
        }
        Ok(())
    }

    async fn execute_pipelineable_batch(
        &self,
        router: &Arc<BackendSelector>,
        client_writer: &mut crate::session::ClientWriter,
        state: &mut PerCommandLoopState,
        batch: &mut crate::session::handlers::pipeline::RequestBatch,
        backend_connection: &mut BatchBackendConnection,
    ) -> Result<(), SessionError> {
        state.auth_access = self.authentication_access(state.auth_access);
        if let Some(window) =
            self.select_single_backend_article_window(router, state.auth_access, batch)
        {
            let execution = self
                .forward_single_backend_article_window(
                    window,
                    PipelineCommandParams {
                        router,
                        client_writer,
                        state,
                        batch,
                        backend_connection,
                    },
                )
                .await?;
            match execution {
                ArticleWindowExecution::ForwardedAllResponses => return Ok(()),
                ArticleWindowExecution::RetryAllSequentially => {}
            }
        }

        let batch_size = batch.len();
        for i in 0..batch_size {
            if i > 0 {
                backend_connection.set_reuse(super::BatchLeaseReuse::PreferIdlePool);
            }
            self.execute_pipelineable_command_and_record_request_bytes(
                i,
                PipelineCommandParams {
                    router,
                    client_writer,
                    state,
                    batch,
                    backend_connection,
                },
            )
            .await?;
        }

        Ok(())
    }

    async fn execute_pipelineable_command_and_record_request_bytes(
        &self,
        i: usize,
        params: PipelineCommandParams<'_>,
    ) -> Result<(), SessionError> {
        let request_wire_len = params.batch.context(i).request().request_wire_len().get();
        params.state.client_to_backend_bytes =
            params.state.client_to_backend_bytes.add(request_wire_len);
        self.execute_pipelineable_command_with_recorded_request_bytes(
            AccountedPipelineCommandIndex(i),
            params,
        )
        .await
    }

    async fn execute_pipelineable_command_with_recorded_request_bytes(
        &self,
        index: AccountedPipelineCommandIndex,
        params: PipelineCommandParams<'_>,
    ) -> Result<(), SessionError> {
        let AccountedPipelineCommandIndex(i) = index;
        let PipelineCommandParams {
            router,
            client_writer,
            state,
            batch,
            backend_connection,
        } = params;
        let request = batch.context(i).request();
        debug!(
            "Client {} received {} request bytes: kind={:?}, verb={:?}",
            self.client_addr,
            request.request_wire_len().get(),
            request.kind(),
            request.verb()
        );

        state.auth_access = self.authentication_access(state.auth_access);

        let command_result = self
            .process_single_command(CommandExecutionParams {
                request: batch.request_mut(i),
                auth_access: state.auth_access,
                router,
                client_writer,
                backend_connection: backend_connection.slot(),
                auth_username: &mut state.auth_username,
                client_to_backend_bytes: state.client_to_backend_bytes,
                backend_to_client_bytes: &mut state.backend_to_client_bytes,
                transfer_mode: &mut state.transfer_mode,
            })
            .await;
        match command_result? {
            SingleCommandResult::Continue => {}
            SingleCommandResult::Quit => {
                return Err(SessionError::Backend(anyhow::anyhow!(
                    "pipelineable request unexpectedly terminated the session"
                )));
            }
        }

        Ok(())
    }

    fn select_single_backend_article_window<'a>(
        &self,
        router: &'a Arc<BackendSelector>,
        auth_access: AuthenticationAccess,
        batch: &crate::session::handlers::pipeline::RequestBatch,
    ) -> Option<SingleBackendArticleWindow<'a>> {
        if batch.len() < 2
            || router.backend_count() != 1
            || self.cache.stores_payload_responses()
            || !auth_access.can_access_backend()
            || (0..batch.len()).any(|i| {
                let request = batch.context(i).request();
                !matches!(
                    request.kind(),
                    RequestKind::Article | RequestKind::Body | RequestKind::Head
                ) || !matches!(
                    CommandHandler::classify_request(
                        request,
                        auth_access,
                        self.mode_state.routing_mode(),
                    ),
                    CommandPlan::Forward
                )
            })
        {
            return None;
        }

        let backend_id = router
            .tiers()
            .flat_map(|tier| router.backend_ids_in_tier(tier))
            .next()?;
        let provider = router.backend_provider(backend_id)?;
        if provider.stat_missing_enabled() {
            return None;
        }
        let availability_slot = router.availability_slot(backend_id)?;

        Some(SingleBackendArticleWindow {
            backend_id,
            availability_slot,
            provider,
        })
    }

    async fn load_cached_availability_and_route_article_window_requests<'a>(
        &self,
        batch: &mut crate::session::handlers::pipeline::RequestBatch,
        target: SingleBackendArticleWindow<'a>,
    ) -> Result<ArticleWindowRouting<'a>, SessionError> {
        let mut requests = SmallVec::new();
        for i in 0..batch.len() {
            let availability = self
                .load_cached_article_availability(batch.request_mut(i))
                .await;
            let Some(backend) = crate::router::ArticleBackend::from_availability_slot(
                target.backend_id,
                target.availability_slot,
                &availability,
            ) else {
                requests.push(ArticleWindowRequest::KnownMissing);
                continue;
            };
            // Attach pending guards only once requests are actually written
            // upstream so pool checkout waiters do not inflate backend load.
            requests.push(ArticleWindowRequest::SendUpstream {
                backend,
                availability,
                guard: None,
                sent: false,
            });
        }
        let Some(first_upstream_request) = requests
            .iter()
            .position(ArticleWindowRequest::needs_upstream_request)
            .map(UpstreamRequestIndex)
        else {
            return Ok(ArticleWindowRouting::AllKnownMissing);
        };
        Ok(ArticleWindowRouting::SendUpstream(RoutedArticleWindow {
            target,
            requests,
            first_upstream_request,
        }))
    }

    async fn load_cached_article_availability(
        &self,
        request: &mut RequestContext,
    ) -> crate::cache::ArticleAvailability {
        let cached = match request.message_id() {
            Some(message_id) => self.cache.get_request_message_id(message_id).await,
            None => None,
        };
        let Some(cached) = cached else {
            request.record_cache_status(RequestCacheStatus::Miss);
            return crate::cache::ArticleAvailability::new();
        };

        let availability = cached.to_availability();
        request.record_cache_entry_metadata(cached.request_cache_metadata(&availability));
        request.record_cache_status(RequestCacheStatus::PartialHit);
        availability
    }

    async fn write_and_flush_article_window_requests(
        &self,
        router: &Arc<BackendSelector>,
        backend_id: crate::types::BackendId,
        requests: &mut [ArticleWindowRequest],
        batch: &crate::session::handlers::pipeline::RequestBatch,
        conn: &mut crate::pool::ConnectionGuard,
    ) -> std::io::Result<usize> {
        write_coalesced_window_requests(
            &mut conn.writer(),
            requests,
            Some(WindowGuardTarget { router, backend_id }),
            |i| batch.context(i).request(),
            |count| {
                self.metrics.record_commands(backend_id, count);
            },
        )
        .await
    }

    fn record_article_window_request_bytes(
        state: &mut PerCommandLoopState,
        batch: &crate::session::handlers::pipeline::RequestBatch,
    ) {
        for i in 0..batch.len() {
            state.client_to_backend_bytes = state
                .client_to_backend_bytes
                .add(batch.context(i).request().request_wire_len().get());
        }
    }

    async fn write_known_missing_responses_for_entire_window(
        &self,
        client_writer: &mut crate::session::ClientWriter,
        backend_to_client_bytes: &mut BackendToClientBytes,
        batch: &crate::session::handlers::pipeline::RequestBatch,
    ) -> Result<(), SessionError> {
        self.write_known_missing_responses_to_writer(
            client_writer.get_mut(),
            backend_to_client_bytes,
            batch,
        )
        .await
    }

    async fn write_known_missing_responses_to_writer<W>(
        &self,
        client_write: &mut W,
        backend_to_client_bytes: &mut BackendToClientBytes,
        batch: &crate::session::handlers::pipeline::RequestBatch,
    ) -> Result<(), SessionError>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        for i in 0..batch.len() {
            self.send_430_to_client(client_write, backend_to_client_bytes)
                .await?;
            self.record_user_command();
            self.record_user_bytes_transferred(
                batch.context(i).request().request_wire_len().as_u64(),
                crate::protocol::NO_SUCH_ARTICLE.len() as u64,
            );
        }
        client_write.flush().await?;
        Ok(())
    }

    async fn execute_pipelineable_commands_with_recorded_request_bytes_from(
        &self,
        first_index: AccountedPipelineCommandIndex,
        params: PipelineCommandParams<'_>,
    ) -> Result<(), SessionError> {
        let PipelineCommandParams {
            router,
            client_writer,
            state,
            batch,
            backend_connection,
        } = params;
        for i in first_index.0..batch.len() {
            self.execute_pipelineable_command_with_recorded_request_bytes(
                AccountedPipelineCommandIndex(i),
                PipelineCommandParams {
                    router,
                    client_writer,
                    state,
                    batch,
                    backend_connection,
                },
            )
            .await?;
        }
        Ok(())
    }

    async fn forward_single_backend_article_window(
        &self,
        target: SingleBackendArticleWindow<'_>,
        params: PipelineCommandParams<'_>,
    ) -> Result<ArticleWindowExecution, SessionError> {
        let PipelineCommandParams {
            router,
            client_writer,
            state,
            batch,
            backend_connection,
        } = params;
        let routing = self
            .load_cached_availability_and_route_article_window_requests(batch, target)
            .await?;
        let routed = match routing {
            ArticleWindowRouting::AllKnownMissing => {
                backend_connection.complete_success();
                Self::record_article_window_request_bytes(state, batch);
                self.write_known_missing_responses_for_entire_window(
                    client_writer,
                    &mut state.backend_to_client_bytes,
                    batch,
                )
                .await?;
                return Ok(ArticleWindowExecution::ForwardedAllResponses);
            }
            ArticleWindowRouting::SendUpstream(routed) => routed,
        };

        let sent = match self
            .transition_routed_article_window_to_sent(
                router,
                routed,
                state,
                batch,
                backend_connection,
            )
            .await
        {
            ArticleWindowSend::Sent(sent) => sent,
            ArticleWindowSend::RetryAllSequentially => {
                return Ok(ArticleWindowExecution::RetryAllSequentially);
            }
        };
        self.forward_sent_article_window_responses(
            sent,
            PipelineCommandParams {
                router,
                client_writer,
                state,
                batch,
                backend_connection,
            },
        )
        .await?;
        Ok(ArticleWindowExecution::ForwardedAllResponses)
    }

    async fn transition_routed_article_window_to_sent(
        &self,
        router: &Arc<BackendSelector>,
        routed: RoutedArticleWindow<'_>,
        state: &mut PerCommandLoopState,
        batch: &crate::session::handlers::pipeline::RequestBatch,
        backend_connection: &mut BatchBackendConnection,
    ) -> ArticleWindowSend {
        let RoutedArticleWindow {
            target,
            mut requests,
            first_upstream_request: UpstreamRequestIndex(first_upstream_request),
        } = routed;
        let first_request = batch.context(first_upstream_request).request();
        let mut conn = match self
            .checkout_direct_backend_connection_with_wait_deadline(
                target.provider,
                target.backend_id,
                first_request,
                backend_connection.slot(),
                Some(tokio::time::Instant::now() + crate::constants::timeout::ARTICLE_POOL_WAIT),
            )
            .await
        {
            Ok(conn) => conn,
            Err(_) => return ArticleWindowSend::RetryAllSequentially,
        };
        if conn.is_borrowed_stateful() {
            conn.release_idle();
            return ArticleWindowSend::RetryAllSequentially;
        }

        let in_flight = match self
            .write_and_flush_article_window_requests(
                router,
                target.backend_id,
                &mut requests,
                batch,
                &mut conn,
            )
            .await
        {
            Ok(in_flight) => in_flight,
            Err(_) => {
                self.charge_sent_unanswered_requests(target.backend_id, &mut requests, batch, 0);
                conn.fail_backend();
                return ArticleWindowSend::RetryAllSequentially;
            }
        };
        Self::record_article_window_request_bytes(state, batch);
        ArticleWindowSend::Sent(SentArticleWindow {
            backend_id: target.backend_id,
            requests,
            in_flight,
            conn,
        })
    }

    /// Charge backend `bytes_sent` once for every already-sent window request,
    /// consuming its command guard so the same request cannot be charged twice.
    fn charge_sent_unanswered_requests(
        &self,
        backend_id: crate::types::BackendId,
        requests: &mut [ArticleWindowRequest],
        batch: &crate::session::handlers::pipeline::RequestBatch,
        start_index: usize,
    ) {
        let mut sent_bytes = 0u64;
        for (idx, req) in requests.iter_mut().enumerate().skip(start_index) {
            if let ArticleWindowRequest::SendUpstream {
                sent: true, guard, ..
            } = req
                && let Some(active_guard) = guard.take()
            {
                drop(active_guard);
                sent_bytes = sent_bytes
                    .saturating_add(batch.context(idx).request().request_wire_len().as_u64());
            }
        }
        if sent_bytes > 0 {
            self.metrics
                .record_backend_transfer_bytes(backend_id, sent_bytes, 0);
        }
    }

    async fn retry_window_sequentially_from(
        &self,
        retry: WindowSequentialRetry<'_>,
        params: PipelineCommandParams<'_>,
    ) -> Result<(), SessionError> {
        let WindowSequentialRetry {
            backend_id,
            start_index,
            conn,
            mut requests,
            reason,
            error,
        } = retry;
        debug!(
            client = %self.client_addr,
            backend = backend_id.as_index(),
            error = %error,
            "{reason}"
        );
        self.charge_sent_unanswered_requests(backend_id, &mut requests, params.batch, start_index);
        if let Some(conn) = conn {
            conn.fail_backend(&self.buffer_pool);
        }
        drop(requests);
        self.execute_pipelineable_commands_with_recorded_request_bytes_from(
            AccountedPipelineCommandIndex(start_index),
            params,
        )
        .await
    }

    async fn handle_window_lookup_refusal(
        &self,
        refusal: WindowLookupRefusal<'_>,
        params: &mut PipelineCommandParams<'_>,
    ) -> Result<WindowRefusalAction, SessionError> {
        let WindowLookupRefusal {
            backend_id,
            index,
            refused_conn,
            status_code,
            in_flight,
            requests,
        } = refusal;
        let retry_availability = {
            let ArticleWindowRequest::SendUpstream {
                availability,
                guard,
                ..
            } = &mut requests[index]
            else {
                unreachable!("lookup refusal can only occur on SendUpstream entries");
            };
            if let Some(active_guard) = guard.take() {
                active_guard.complete();
            }
            *availability
        };
        *in_flight -= 1;

        debug!(
            client = %self.client_addr,
            backend = backend_id.as_index(),
            index,
            status_code = status_code.as_u16(),
            conn_reusable = refused_conn.is_some(),
            "Windowed message-ID lookup refused before client delivery; suppressing backend for failover"
        );

        let mut initial_suppressed = crate::router::SuppressedBackends::empty();
        initial_suppressed.suppress(backend_id);
        let mut retry_lease = None;
        // Request bytes for the whole article window were already recorded in
        // `record_article_window_request_bytes`; pass a scratch counter so
        // sequential retry does not double-count this request.
        let mut already_recorded_c2b = ClientToBackendBytes::zero();
        let retry_result = self
            .execute_article_retry_loop_with_suppressed(
                params.router,
                params.batch.request_mut(index),
                Some(retry_availability),
                initial_suppressed,
                &mut super::article_retry::RequestExecutionIo {
                    client_writer: params.client_writer,
                    backend_connection: &mut retry_lease,
                    client_to_backend_bytes: &mut already_recorded_c2b,
                    backend_to_client_bytes: &mut params.state.backend_to_client_bytes,
                    transfer_mode: &mut params.state.transfer_mode,
                },
            )
            .await;
        super::release_backend_lease(&mut retry_lease);
        if let Err(err) = retry_result {
            if let Some(conn) = refused_conn {
                if *in_flight > 0 {
                    conn.fail_client();
                } else {
                    conn.complete_success();
                }
            }
            return Err(err);
        }

        if let Some(next_conn) = refused_conn {
            return Ok(WindowRefusalAction::ContinueWindow(next_conn));
        }

        let next_index = index + 1;
        let total = requests.len();
        self.charge_sent_unanswered_requests(backend_id, requests, params.batch, next_index);
        requests.clear();
        if next_index < total {
            self.execute_pipelineable_commands_with_recorded_request_bytes_from(
                AccountedPipelineCommandIndex(next_index),
                PipelineCommandParams {
                    router: params.router,
                    client_writer: params.client_writer,
                    state: params.state,
                    batch: params.batch,
                    backend_connection: params.backend_connection,
                },
            )
            .await?;
        }
        Ok(WindowRefusalAction::FinishedSequentially)
    }

    pub(super) fn batch_has_session_fatal(
        batch: &crate::session::handlers::pipeline::RequestBatch,
    ) -> bool {
        (0..batch.len()).any(|idx| {
            batch
                .context(idx)
                .request()
                .response_metadata()
                .is_some_and(|meta| meta.status().is_session_fatal())
        })
    }

    pub(super) fn window_reuse_policy(
        batch: &crate::session::handlers::pipeline::RequestBatch,
        in_flight: usize,
        completing_count: usize,
    ) -> crate::session::handlers::command_execution::PipelineReusePolicy {
        if Self::batch_has_session_fatal(batch) {
            crate::session::handlers::command_execution::PipelineReusePolicy::RetireSessionFatal
        } else if in_flight > completing_count {
            crate::session::handlers::command_execution::PipelineReusePolicy::MultipleInFlight
        } else {
            crate::session::handlers::command_execution::PipelineReusePolicy::SingleInFlight
        }
    }

    async fn forward_sent_article_window_responses(
        &self,
        sent: SentArticleWindow,
        mut params: PipelineCommandParams<'_>,
    ) -> Result<(), SessionError> {
        let SentArticleWindow {
            backend_id,
            mut requests,
            mut in_flight,
            conn,
        } = sent;
        let mut conn = Some(WindowConn::Guard(conn));
        const ARTICLE_WINDOW_COOP_YIELD_BYTES: u64 = 512 * 1024;
        let mut has_unflushed_known_missing = false;
        let mut bytes_forwarded_since_yield: u64 = 0;
        let mut i = 0;
        while i < requests.len() {
            let bytes_before_step = params.state.backend_to_client_bytes.as_u64();
            let (step, was_upstream) = match &requests[i] {
                ArticleWindowRequest::KnownMissing => {
                    if in_flight == 0
                        && let Some(finished_conn) = conn.take()
                    {
                        if Self::batch_has_session_fatal(params.batch) {
                            finished_conn.fail_backend(&self.buffer_pool);
                        } else {
                            match finished_conn.into_clean_guard(&self.buffer_pool) {
                                crate::session::multiline_framing::CleanGuardOutcome::Clean(
                                    mut guard,
                                ) => {
                                    if !guard.has_pending_bytes()
                                        && !guard.has_tls_buffered_plaintext()
                                    {
                                        guard.complete_success();
                                    } else {
                                        guard.fail_client();
                                    }
                                }
                                crate::session::multiline_framing::CleanGuardOutcome::Dirty(
                                    dirty,
                                ) => dirty.fail_client(&self.buffer_pool),
                            }
                        }
                    }
                    if let Err(err) = self
                        .send_430_to_client(
                            params.client_writer.get_mut(),
                            &mut params.state.backend_to_client_bytes,
                        )
                        .await
                    {
                        self.charge_sent_unanswered_requests(
                            backend_id,
                            &mut requests,
                            params.batch,
                            i + 1,
                        );
                        if let Some(live_conn) = conn.take() {
                            live_conn.fail_client(&self.buffer_pool);
                        }
                        return Err(crate::session::SessionError::ClientDisconnect(err));
                    }
                    self.record_user_command();
                    self.record_user_bytes_transferred(
                        params
                            .batch
                            .context(i)
                            .request()
                            .request_wire_len()
                            .as_u64(),
                        crate::protocol::NO_SUCH_ARTICLE.len() as u64,
                    );
                    has_unflushed_known_missing = true;
                    (1usize, false)
                }
                ArticleWindowRequest::SendUpstream { sent, .. } => {
                    if !*sent {
                        if Self::batch_has_session_fatal(params.batch) {
                            let error = std::io::Error::other(
                                "earlier batched response ended backend session",
                            );
                            return self
                                .retry_window_sequentially_from(
                                    WindowSequentialRetry {
                                        backend_id,
                                        start_index: i,
                                        conn: conn.take(),
                                        requests,
                                        reason: "Session-fatal reply ended batched connection; retrying remaining requests sequentially",
                                        error: &error,
                                    },
                                    params,
                                )
                                .await;
                        }
                        let request = params.batch.context(i).request();
                        let write_result = {
                            let connection = conn.as_mut().expect("backend connection is live");
                            request.write_wire_to(&mut connection.writer()).await
                        };
                        if let Err(error) = write_result {
                            return self
                                .retry_window_sequentially_from(
                                    WindowSequentialRetry {
                                        backend_id,
                                        start_index: i,
                                        conn: Some(conn.take().expect("backend connection is live")),
                                        requests,
                                        reason: "Unsent upstream window request write failed; retrying unread requests sequentially",
                                        error: &error,
                                    },
                                    params,
                                )
                                .await;
                        }
                        self.metrics.record_command(backend_id);
                        requests[i].mark_sent(Some(WindowGuardTarget {
                            router: params.router,
                            backend_id,
                        }));
                        in_flight += 1;
                        let flush_result = {
                            let connection = conn.as_mut().expect("backend connection is live");
                            connection.writer().flush().await
                        };
                        if let Err(error) = flush_result {
                            return self
                                .retry_window_sequentially_from(
                                    WindowSequentialRetry {
                                        backend_id,
                                        start_index: i,
                                        conn: Some(conn.take().expect("backend connection is live")),
                                        requests,
                                        reason: "Unsent upstream window request flush failed; retrying unread requests sequentially",
                                        error: &error,
                                    },
                                    params,
                                )
                                .await;
                        }
                    }
                    let response_conn = conn.take().expect("backend connection is live");
                    #[cfg(target_os = "linux")]
                    let response_conn = {
                        let splice_eligible = params.state.transfer_mode
                            == super::PassthroughTransferMode::SpliceLargeBodies
                            && !self.cache.stores_payload_responses()
                            && matches!(
                                params.batch.context(i).request().kind(),
                                RequestKind::Article | RequestKind::Body
                            );
                        match (splice_eligible, response_conn) {
                            (true, WindowConn::Spliced(spliced)) => WindowConn::Spliced(spliced),
                            (true, WindowConn::Guard(guard)) => {
                                match crate::session::multiline_framing::SplicedConnection::acquire(
                                    guard,
                                    &self.buffer_pool,
                                ) {
                                    crate::session::multiline_framing::SplicedAcquireOutcome::Acquired(spliced) => {
                                        WindowConn::Spliced(spliced)
                                    }
                                    crate::session::multiline_framing::SplicedAcquireOutcome::Buffered(guard) => {
                                        WindowConn::Guard(guard)
                                    }
                                }
                            }
                            (false, WindowConn::Guard(guard)) => WindowConn::Guard(guard),
                            (false, WindowConn::Spliced(spliced)) => {
                                match spliced.drain_into_guard(&self.buffer_pool) {
                                    Ok(guard) => WindowConn::Guard(guard),
                                    Err(error) => {
                                        return self
                                            .retry_window_sequentially_from(
                                                WindowSequentialRetry {
                                                    backend_id,
                                                    start_index: i,
                                                    conn: None,
                                                    requests,
                                                    reason: "Failed to drain splice cursor before buffered response; retrying sequentially",
                                                    error: &error,
                                                },
                                                params,
                                            )
                                            .await;
                                    }
                                }
                            }
                        }
                    };

                    #[cfg(target_os = "linux")]
                    let can_pack = matches!(response_conn, WindowConn::Guard(_))
                        && !self.cache.stores_payload_responses();
                    #[cfg(not(target_os = "linux"))]
                    let can_pack = !self.cache.stores_payload_responses();

                    let consecutive_sent = if can_pack {
                        requests[i..]
                            .iter()
                            .take(MAX_UPSTREAM_ARTICLE_WINDOW)
                            .take_while(|route| {
                                matches!(
                                    route,
                                    ArticleWindowRequest::SendUpstream { sent: true, .. }
                                )
                            })
                            .count()
                    } else {
                        1
                    };

                    if consecutive_sent >= 2 {
                        let WindowConn::Guard(response_conn) = response_conn else {
                            unreachable!("packed window only runs on buffered guard");
                        };
                        let (first_backend, mut first_availability) = match &requests[i] {
                            ArticleWindowRequest::SendUpstream {
                                backend,
                                availability,
                                ..
                            } => (*backend, *availability),
                            ArticleWindowRequest::KnownMissing => unreachable!("checked above"),
                        };
                        let packed_result = self
                            .forward_packed_window_responses(
                                response_conn,
                                params.client_writer.get_mut(),
                                crate::session::handlers::command_execution::PackedWindowForwardContext {
                                    backend: &first_backend,
                                    batch: params.batch,
                                    start_index: i,
                                    consecutive_sent,
                                    in_flight,
                                    first_availability: &mut first_availability,
                                    backend_to_client_bytes: &mut params.state.backend_to_client_bytes,
                                },
                            )
                            .await;
                        if let ArticleWindowRequest::SendUpstream { availability, .. } =
                            &mut requests[i]
                        {
                            *availability = first_availability;
                        }
                        match packed_result {
                            Ok((next_conn, completed_count)) => {
                                conn = Some(WindowConn::Guard(next_conn));
                                has_unflushed_known_missing = false;
                                for offset in 0..completed_count {
                                    let idx = i + offset;
                                    let completed_request = params.batch.context(idx).request();
                                    if let Some(meta) = completed_request.response_metadata() {
                                        params.state.transfer_mode.observe_passthrough_response(
                                            completed_request,
                                            meta.status(),
                                            meta.wire_len().get() as u64,
                                            self.cache.stores_payload_responses(),
                                        );
                                    }
                                    let ArticleWindowRequest::SendUpstream { guard, .. } =
                                        &mut requests[idx]
                                    else {
                                        unreachable!(
                                            "packed window covers only SendUpstream entries"
                                        );
                                    };
                                    guard
                                        .take()
                                        .expect("sent request retains its command guard")
                                        .complete();
                                }
                                in_flight -= completed_count;
                                self.record_user_commands(completed_count as u64);
                                (completed_count, true)
                            }
                            Err(
                                crate::session::handlers::command_execution::AlreadySentResponseError::Read(
                                    error,
                                ),
                            ) => {
                                return self
                                    .retry_window_sequentially_from(
                                        WindowSequentialRetry {
                                            backend_id,
                                            start_index: i,
                                            conn: None,
                                            requests,
                                            reason: "Upstream window response read failed; retrying unread requests sequentially",
                                            error: &error,
                                        },
                                        params,
                                    )
                                    .await;
                            }
                            Err(
                                crate::session::handlers::command_execution::AlreadySentResponseError::LookupRefused {
                                    conn: refused_conn,
                                    status_code,
                                },
                            ) => {
                                match self
                                    .handle_window_lookup_refusal(
                                        WindowLookupRefusal {
                                            backend_id,
                                            index: i,
                                            refused_conn,
                                            status_code,
                                            in_flight: &mut in_flight,
                                            requests: &mut requests,
                                        },
                                        &mut params,
                                    )
                                    .await?
                                {
                                    WindowRefusalAction::ContinueWindow(next_conn) => {
                                        conn = Some(WindowConn::Guard(*next_conn));
                                        has_unflushed_known_missing = false;
                                        (1usize, true)
                                    }
                                    WindowRefusalAction::FinishedSequentially => return Ok(()),
                                }
                            }
                            Err(
                                crate::session::handlers::command_execution::AlreadySentResponseError::Transfer(
                                    error,
                                ),
                            ) => {
                                return Err(error);
                            }
                        }
                    } else {
                        let reuse_policy = Self::window_reuse_policy(params.batch, in_flight, 1);
                        let ArticleWindowRequest::SendUpstream {
                            backend,
                            availability,
                            guard,
                            ..
                        } = &mut requests[i]
                        else {
                            unreachable!("matched SendUpstream above");
                        };
                        let context =
                            crate::session::handlers::command_execution::AlreadySentRequestContext {
                                backend,
                                request: params.batch.request_mut(i),
                                availability,
                                backend_to_client_bytes: &mut params.state.backend_to_client_bytes,
                                reuse_policy,
                            };
                        let result: Result<Option<WindowConn>, _> = match response_conn {
                            #[cfg(target_os = "linux")]
                            WindowConn::Spliced(spliced) => {
                                Box::pin(self.forward_spliced_response_for_already_sent_request(
                                    spliced,
                                    params.client_writer,
                                    context,
                                ))
                                .await
                                .map(|outcome| match outcome {
                                    crate::session::handlers::command_execution::AlreadySentSplicedOutcome::Spliced(spliced) => {
                                        // Release empty pipes immediately instead of retaining a pipe
                                        // pair across subsequent awaits.
                                        Some(match spliced.into_clean_guard(&self.buffer_pool) {
                                            crate::session::multiline_framing::CleanGuardOutcome::Clean(guard) => {
                                                WindowConn::Guard(guard)
                                            }
                                            crate::session::multiline_framing::CleanGuardOutcome::Dirty(spliced) => {
                                                WindowConn::Spliced(spliced)
                                            }
                                        })
                                    }
                                    crate::session::handlers::command_execution::AlreadySentSplicedOutcome::Buffered(opt_guard) => {
                                        opt_guard.map(WindowConn::Guard)
                                    }
                                })
                            }
                            WindowConn::Guard(response_conn) => self
                                .forward_response_for_already_sent_request(
                                    response_conn,
                                    params.client_writer.get_mut(),
                                    context,
                                )
                                .await
                                .map(|opt_guard| opt_guard.map(WindowConn::Guard)),
                        };
                        match result {
                            Ok(next_conn) => {
                                has_unflushed_known_missing = false;
                                let completed_request = params.batch.context(i).request();
                                if let Some(meta) = completed_request.response_metadata() {
                                    params.state.transfer_mode.observe_passthrough_response(
                                        completed_request,
                                        meta.status(),
                                        meta.wire_len().get() as u64,
                                        self.cache.stores_payload_responses(),
                                    );
                                }
                                guard
                                    .take()
                                    .expect("sent request retains its command guard")
                                    .complete();
                                in_flight -= 1;
                                self.record_user_command();
                                if let Some(next_conn) = next_conn {
                                    conn = Some(next_conn);
                                    (1usize, true)
                                } else {
                                    if i + 1 < requests.len() {
                                        let retired_err = anyhow::anyhow!(
                                            "TLS backend connection retired after authoritative 430"
                                        );
                                        return self
                                            .retry_window_sequentially_from(
                                                WindowSequentialRetry {
                                                    backend_id,
                                                    start_index: i + 1,
                                                    conn: None,
                                                    requests,
                                                    reason: "Upstream TLS connection retired after 430; retrying remaining requests sequentially",
                                                    error: &retired_err,
                                                },
                                                params,
                                            )
                                            .await;
                                    }
                                    return Ok(());
                                }
                            }
                            Err(
                                crate::session::handlers::command_execution::AlreadySentResponseError::Read(
                                    error,
                                ),
                            ) => {
                                return self
                                    .retry_window_sequentially_from(
                                        WindowSequentialRetry {
                                            backend_id,
                                            start_index: i,
                                            conn: None,
                                            requests,
                                            reason: "Upstream window response read failed; retrying unread requests sequentially",
                                            error: &error,
                                        },
                                        params,
                                    )
                                    .await;
                            }
                            Err(
                                crate::session::handlers::command_execution::AlreadySentResponseError::LookupRefused {
                                    conn: refused_conn,
                                    status_code,
                                },
                            ) => {
                                match self
                                    .handle_window_lookup_refusal(
                                        WindowLookupRefusal {
                                            backend_id,
                                            index: i,
                                            refused_conn,
                                            status_code,
                                            in_flight: &mut in_flight,
                                            requests: &mut requests,
                                        },
                                        &mut params,
                                    )
                                    .await?
                                {
                                    WindowRefusalAction::ContinueWindow(next_conn) => {
                                        conn = Some(WindowConn::Guard(*next_conn));
                                        has_unflushed_known_missing = false;
                                        (1usize, true)
                                    }
                                    WindowRefusalAction::FinishedSequentially => return Ok(()),
                                }
                            }
                            Err(
                                crate::session::handlers::command_execution::AlreadySentResponseError::Transfer(
                                    error,
                                ),
                            ) => {
                                return Err(error);
                            }
                        }
                    }
                }
            };

            if was_upstream
                && !Self::batch_has_session_fatal(params.batch)
                && in_flight < MAX_UPSTREAM_ARTICLE_WINDOW
                && requests[i + step..]
                    .iter()
                    .any(ArticleWindowRequest::needs_unsent_upstream_request)
            {
                let refill_result = write_coalesced_window_requests_from(
                    &mut conn.as_mut().expect("backend connection is live").writer(),
                    &mut requests,
                    i + step,
                    in_flight,
                    Some(WindowGuardTarget {
                        router: params.router,
                        backend_id,
                    }),
                    |idx| params.batch.context(idx).request(),
                    |count| {
                        self.metrics.record_commands(backend_id, count);
                    },
                )
                .await;
                if let Err(error) = refill_result {
                    return self
                        .retry_window_sequentially_from(
                            WindowSequentialRetry {
                                backend_id,
                                start_index: i + step,
                                conn: Some(conn.take().expect("backend connection is live")),
                                requests,
                                reason: "Upstream window refill write failed; retrying unread requests sequentially",
                                error: &error,
                            },
                            params,
                        )
                        .await;
                }
                in_flight = refill_result.expect("handled Err above");
            }
            bytes_forwarded_since_yield = bytes_forwarded_since_yield.saturating_add(
                params
                    .state
                    .backend_to_client_bytes
                    .as_u64()
                    .saturating_sub(bytes_before_step),
            );
            i += step;
            if i < requests.len() && bytes_forwarded_since_yield >= ARTICLE_WINDOW_COOP_YIELD_BYTES
            {
                bytes_forwarded_since_yield = 0;
                tokio::task::yield_now().await;
            }
        }
        if let Some(conn) = conn {
            if Self::batch_has_session_fatal(params.batch) {
                conn.fail_backend(&self.buffer_pool);
            } else {
                match conn.into_clean_guard(&self.buffer_pool) {
                    crate::session::multiline_framing::CleanGuardOutcome::Clean(mut conn) => {
                        if conn.has_pending_bytes() || conn.has_tls_buffered_plaintext() {
                            conn.fail_client();
                        } else if conn.is_borrowed_stateful() {
                            conn.complete_success();
                        } else {
                            *params.backend_connection.slot() =
                                Some(BackendLease::new(backend_id, conn));
                        }
                    }
                    crate::session::multiline_framing::CleanGuardOutcome::Dirty(dirty) => {
                        dirty.fail_client(&self.buffer_pool)
                    }
                }
            }
        }
        if has_unflushed_known_missing {
            params
                .client_writer
                .get_mut()
                .flush()
                .await
                .map_err(SessionError::from_client_io)?;
        }
        Ok(())
    }

    async fn handle_trailing_command(
        &self,
        router: &Arc<BackendSelector>,
        client_writer: &mut crate::session::ClientWriter,
        state: &mut PerCommandLoopState,
        batch: &mut crate::session::handlers::pipeline::RequestBatch,
        backend_connection: &mut BatchBackendConnection,
    ) -> Result<BatchLoopAction, SessionError> {
        if batch.is_trailing_oversized() {
            warn!(
                "Client {} sent oversized command ({} bytes), rejecting",
                self.client_addr,
                batch.trailing_wire_len()
            );
            backend_connection.complete_success();
            let client_write = client_writer.get_mut();
            client_write
                .write_all(crate::protocol::COMMAND_TOO_LONG)
                .await
                .map_err(|e| SessionError::from(anyhow::Error::from(e)))?;
            return Ok(BatchLoopAction::Continue);
        }
        if batch.is_trailing_invalid() {
            warn!(
                "Client {} sent invalid trailing command, rejecting",
                self.client_addr
            );
            backend_connection.complete_success();
            let client_write = client_writer.get_mut();
            client_write
                .write_all(crate::protocol::COMMAND_SYNTAX_ERROR_RESPONSE)
                .await
                .map_err(|e| SessionError::from(anyhow::Error::from(e)))?;
            return Ok(BatchLoopAction::Continue);
        }

        let Some(trailing_context) = batch.take_trailing_context() else {
            return Ok(BatchLoopAction::Continue);
        };
        if !matches!(trailing_context.kind(), RequestKind::AuthInfo) {
            debug!(
                "Client {} trailing non-pipelineable {}",
                self.client_addr,
                safe_command_log_label(&trailing_context)
            );
        }
        state.auth_access = self.authentication_access(state.auth_access);

        let trailing_plan = ExecutableCommandPlan::from(CommandHandler::classify_request(
            &trailing_context,
            state.auth_access,
            self.mode_state.routing_mode(),
        ));
        if matches!(trailing_plan, ExecutableCommandPlan::SwitchToStateful) {
            return Ok(BatchLoopAction::SwitchToStateful(
                crate::command::StatefulHandoff::new(trailing_context),
            ));
        }
        state.client_to_backend_bytes = state
            .client_to_backend_bytes
            .add(trailing_context.request_wire_len().get());
        let mut trailing_context = trailing_context;
        match self
            .process_single_command_with_plan(
                CommandExecutionParams {
                    request: &mut trailing_context,
                    auth_access: state.auth_access,
                    router,
                    client_writer,
                    backend_connection: backend_connection.slot(),
                    auth_username: &mut state.auth_username,
                    client_to_backend_bytes: state.client_to_backend_bytes,
                    backend_to_client_bytes: &mut state.backend_to_client_bytes,
                    transfer_mode: &mut state.transfer_mode,
                },
                trailing_plan,
            )
            .await?
        {
            SingleCommandResult::Continue => Ok(BatchLoopAction::Continue),
            SingleCommandResult::Quit => Ok(BatchLoopAction::Break),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::pool::DeadpoolConnectionProvider;
    use crate::protocol::{RequestContext, ResponseWireLen, StatusCode};
    use crate::types::BackendId;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::Duration;

    async fn spawn_greeting_server() -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&accept_count);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);

                    if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }

                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let cmd = line.trim().to_ascii_uppercase();
                                if cmd == "COMPRESS DEFLATE" {
                                    let _ = write_half.write_all(b"500 Not supported\r\n").await;
                                } else if cmd.starts_with("MODE") {
                                    let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                } else if cmd.starts_with("QUIT") {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                } else if cmd.starts_with("DATE") {
                                    let _ = write_half.write_all(b"111 20240101000000\r\n").await;
                                } else {
                                    let _ = write_half.write_all(b"200 OK\r\n").await;
                                }
                            }
                        }
                    }
                });
            }
        });

        (port, accept_count)
    }

    fn make_provider(port: u16) -> DeadpoolConnectionProvider {
        DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(5)
            .build()
            .unwrap()
    }

    #[test]
    fn local_response_records_typed_status_and_wire_len() {
        let mut request = RequestContext::parse(b"QUIT\r\n").expect("valid request line");

        super::record_local_response(
            &mut request,
            crate::protocol::codes::CONNECTION_CLOSING,
            crate::protocol::CONNECTION_CLOSING,
        );

        assert_eq!(request.backend_id(), None);
        assert_eq!(request.response_status(), Some(StatusCode::new(205)));
        assert_eq!(
            request.response_wire_len(),
            Some(ResponseWireLen::new(
                crate::protocol::CONNECTION_CLOSING.len()
            ))
        );
    }

    #[test]
    fn safe_command_log_label_formats_plain_verb() {
        let request = RequestContext::parse(b"GROUP alt.test\r\n").expect("valid request");

        assert_eq!(super::safe_command_log_label(&request), "GROUP");
    }

    #[tokio::test]
    async fn batch_connection_cancel_retirees_connection_on_drop() {
        let (port, accept_count) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        let handle = tokio::spawn(async move {
            let _batch = super::BatchBackendConnection {
                conn: Some(super::BackendLease::new(BackendId::from_index(0), conn)),
            };
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(_batch);
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        handle.abort();
        let _ = handle.await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let next = provider.checkout_connection_guard().await.unwrap();
        next.release();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "timeout/cancel cleanup must retire the batch connection instead of returning it to the pool"
        );
        assert_eq!(
            provider.status_counts().max_size,
            provider.max_size(),
            "batch drop of an incomplete connection must not shrink pool max_size with cooldown"
        );
    }

    #[tokio::test]
    async fn completed_batch_with_unclaimed_input_cannot_leak_into_the_next_checkout() {
        let (port, accepts) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let mut conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let (_, unexpected) = crate::session::multiline_framing::framing_pipeline_fixture(1, 1);
        conn.stream_mut().queue_pending_bytes(&unexpected).unwrap();
        conn.mark_response_complete();
        drop(super::BatchBackendConnection {
            conn: Some(super::BackendLease::new(BackendId::from_index(0), conn)),
        });
        let next = provider.checkout_connection_guard().await.unwrap();
        next.release();
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        assert_eq!(provider.slot_accounting().cooling, 0);
    }

    #[tokio::test]
    async fn batch_connection_drop_returns_clean_parked_lease_to_pool() {
        let (port, accept_count) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let mut conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let _ = conn.stream_mut();
        conn.mark_response_complete();
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        let batch = super::BatchBackendConnection {
            conn: Some(super::BackendLease::new(BackendId::from_index(0), conn)),
        };
        drop(batch);

        let next = provider.checkout_connection_guard().await.unwrap();
        next.release();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            1,
            "dropping a clean parked lease must return it to the pool without reconnecting"
        );
        assert_eq!(provider.status_counts().max_size, provider.max_size());
    }

    #[test]
    fn test_client_disconnect_is_detected() {
        use std::io::ErrorKind;

        // Broken pipe should be detected as client disconnect
        let broken_pipe = std::io::Error::new(ErrorKind::BrokenPipe, "broken pipe");
        let err: anyhow::Error = broken_pipe.into();
        assert!(
            matches!(
                crate::session::SessionError::from(err),
                crate::session::SessionError::ClientDisconnect(_)
            ),
            "BrokenPipe should be classified as client disconnect"
        );

        // Timeout is not a client disconnect
        let timeout = std::io::Error::new(ErrorKind::TimedOut, "timed out");
        let err: anyhow::Error = timeout.into();
        assert!(
            matches!(
                crate::session::SessionError::from(err),
                crate::session::SessionError::Backend(_)
            ),
            "TimedOut should NOT be classified as client disconnect"
        );

        // Other errors are not client disconnects
        let other = std::io::Error::other("other error");
        let err: anyhow::Error = other.into();
        assert!(
            matches!(
                crate::session::SessionError::from(err),
                crate::session::SessionError::Backend(_)
            ),
            "Other errors should NOT be classified as client disconnect"
        );
    }

    #[test]
    fn batch_backend_connection_size_stays_compact() {
        let size = std::mem::size_of::<super::BatchBackendConnection>();
        assert!(
            size <= 448,
            "BatchBackendConnection grew to {size} bytes; keep guarded connection compact"
        );
    }

    #[tokio::test]
    async fn retained_lease_releases_immediately_on_checkout_waiter_with_paused_time() {
        let (backend_port, _accept_count) = spawn_greeting_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", backend_port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let _ = conn.stream_mut();
        conn.mark_response_complete();
        assert_eq!(provider.status_counts().available, 0);

        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let (client_stream, server_stream) = tokio::join!(
            tokio::net::TcpStream::connect(client_addr),
            client_listener.accept(),
        );
        let _client_stream = client_stream.unwrap();
        let (server_stream, _) = server_stream.unwrap();
        let (read_half, _write_half) = server_stream.into_split();
        let mut client_reader = super::CommandReader::new(BufReader::new(read_half));

        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(client_addr),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 1),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(1),
        )
        .build();

        let mut batch_conn = super::BatchBackendConnection {
            conn: Some(super::BackendLease::new(BackendId::from_index(0), conn)),
        };

        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let metrics = crate::types::TransferMetrics::zero();

        let mut idle_timer = super::IdleLeaseTimer::default();
        let holder_fut = session.prepare_retained_lease_for_next_batch(
            &mut client_reader,
            metrics,
            &mut batch_conn,
            &mut idle_timer,
        );
        let waiter_fut = async {
            tokio::task::yield_now().await;
            provider.checkout_connection_guard().await.unwrap()
        };

        let (continue_loop, acquired) = tokio::join!(holder_fut, waiter_fut);
        assert!(continue_loop);
        assert_eq!(
            started.elapsed(),
            Duration::ZERO,
            "waiter notification must release retained lease immediately without advancing 20ms idle timer"
        );
        acquired.release();
    }

    #[tokio::test(start_paused = true)]
    async fn idle_lease_timer_releases_after_idle_and_extends_on_activity() {
        let mut timer = super::IdleLeaseTimer::default();
        timer.arm_if_needed();

        tokio::time::advance(Duration::from_millis(10)).await;
        timer.note_activity();
        tokio::time::advance(Duration::from_millis(10)).await;

        std::future::poll_fn(|cx| timer.poll_sleep(cx)).await;
        assert!(
            !timer.on_elapsed(),
            "activity within the first 20ms window must re-arm instead of releasing"
        );

        tokio::time::advance(Duration::from_millis(19)).await;
        let early_poll =
            std::future::poll_fn(|cx| std::task::Poll::Ready(timer.poll_sleep(cx).is_ready()))
                .await;
        assert!(!early_poll, "re-armed timer must not fire before 20ms");

        tokio::time::advance(Duration::from_millis(1)).await;
        std::future::poll_fn(|cx| timer.poll_sleep(cx)).await;
        assert!(
            timer.on_elapsed(),
            "subsequent idle 20ms window with no activity must release the lease"
        );
    }

    #[derive(Default)]
    struct ChunkRecordingWriter {
        chunks: Vec<Vec<u8>>,
        flushes: usize,
        fail_after_writes: Option<usize>,
    }

    impl tokio::io::AsyncWrite for ChunkRecordingWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if let Some(limit) = self.fail_after_writes
                && self.chunks.len() >= limit
            {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "simulated write failure",
                )));
            }
            self.chunks.push(buf.to_vec());
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.flushes += 1;
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn send_upstream_route() -> super::ArticleWindowRequest {
        let availability = crate::cache::ArticleAvailability::new();
        super::ArticleWindowRequest::SendUpstream {
            backend: crate::router::ArticleBackend::from_availability(
                BackendId::from_index(0),
                &availability,
            )
            .expect("empty availability allows backend 0"),
            availability,
            guard: None,
            sent: false,
        }
    }

    #[tokio::test]
    async fn window_burst_coalesces_up_to_limit_into_single_write_and_flush() {
        let requests: Vec<RequestContext> = (0..20)
            .map(|i| {
                RequestContext::parse(format!("ARTICLE <msg-{i}@example.com>\r\n").as_bytes())
                    .unwrap()
            })
            .collect();
        let mut routes = vec![
            send_upstream_route(),
            super::ArticleWindowRequest::KnownMissing,
        ];
        routes.extend((1..20).map(|_| send_upstream_route()));

        let mut writer = ChunkRecordingWriter::default();
        let mut recorded_commands = 0usize;
        let mut record_calls = 0usize;
        let in_flight = super::write_coalesced_window_requests(
            &mut writer,
            &mut routes,
            None,
            |idx| &requests[if idx == 0 { 0 } else { idx - 1 }],
            |count| {
                recorded_commands += count as usize;
                record_calls += 1;
            },
        )
        .await
        .unwrap();

        assert_eq!(in_flight, super::MAX_UPSTREAM_ARTICLE_WINDOW);
        assert_eq!(recorded_commands, super::MAX_UPSTREAM_ARTICLE_WINDOW);
        assert_eq!(record_calls, 1);
        assert_eq!(writer.flushes, 1);
        assert_eq!(
            writer.chunks.len(),
            1,
            "16 small commands must coalesce into one write_all"
        );

        let expected: Vec<u8> = (0..super::MAX_UPSTREAM_ARTICLE_WINDOW)
            .flat_map(|i| format!("ARTICLE <msg-{i}@example.com>\r\n").into_bytes())
            .collect();
        assert_eq!(writer.chunks[0], expected);

        let sent_count = routes
            .iter()
            .filter(|route| {
                matches!(
                    route,
                    super::ArticleWindowRequest::SendUpstream { sent: true, .. }
                )
            })
            .count();
        assert_eq!(sent_count, super::MAX_UPSTREAM_ARTICLE_WINDOW);
    }

    #[tokio::test]
    async fn window_burst_flushes_at_coalesce_boundary_and_handles_oversized_command() {
        let mid_arg = format!("<{}@example.com>", "a".repeat(380));
        let oversize_arg = format!("<{}@example.com>", "b".repeat(4200));

        // 10 * ~403 bytes = 4030 bytes (< 4096), 11th crosses 4096, 12th exceeds 4096 alone,
        // 13th coalesces cleanly afterwards.
        let mut requests = Vec::new();
        for _ in 0..11 {
            requests.push(RequestContext::from_verb_args(
                b"ARTICLE",
                mid_arg.as_bytes(),
            ));
        }
        requests.push(RequestContext::from_verb_args(
            b"ARTICLE",
            oversize_arg.as_bytes(),
        ));
        requests.push(RequestContext::parse(b"ARTICLE <tail@example.com>\r\n").unwrap());

        let mut routes: Vec<_> = (0..requests.len()).map(|_| send_upstream_route()).collect();
        let mut writer = ChunkRecordingWriter::default();
        let mut recorded_commands = 0usize;
        let mut record_calls = 0usize;

        let in_flight = super::write_coalesced_window_requests(
            &mut writer,
            &mut routes,
            None,
            |i| &requests[i],
            |count| {
                recorded_commands += count as usize;
                record_calls += 1;
            },
        )
        .await
        .unwrap();

        assert_eq!(in_flight, requests.len());
        assert_eq!(recorded_commands, requests.len());
        assert_eq!(record_calls, 1);
        assert_eq!(writer.flushes, 1);
        assert!(
            writer.chunks.len() >= 4,
            "expected chunk flush on boundary, oversized write, and trailing flush; got {}",
            writer.chunks.len()
        );

        let combined: Vec<u8> = writer.chunks.into_iter().flatten().collect();
        let mut expected = Vec::new();
        for req in &requests {
            req.write_wire_to(&mut expected).await.unwrap();
        }
        assert_eq!(combined, expected);
    }

    #[tokio::test]
    async fn window_burst_propagates_write_errors() {
        let requests = [
            RequestContext::parse(b"ARTICLE <err0@example.com>\r\n").unwrap(),
            RequestContext::parse(b"ARTICLE <err1@example.com>\r\n").unwrap(),
        ];
        let mut routes = vec![send_upstream_route(), send_upstream_route()];
        let mut writer = ChunkRecordingWriter {
            fail_after_writes: Some(0),
            ..Default::default()
        };
        let mut recorded_commands = 0usize;

        let err = super::write_coalesced_window_requests(
            &mut writer,
            &mut routes,
            None,
            |i| &requests[i],
            |count| recorded_commands += count as usize,
        )
        .await
        .expect_err("write failure must propagate");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(recorded_commands, 0);

        let mid_arg = format!("<{}@example.com>", "a".repeat(380));
        let boundary_requests: Vec<_> = (0..11)
            .map(|_| RequestContext::from_verb_args(b"ARTICLE", mid_arg.as_bytes()))
            .collect();
        let mut boundary_routes: Vec<_> = (0..boundary_requests.len())
            .map(|_| send_upstream_route())
            .collect();
        let mut boundary_writer = ChunkRecordingWriter {
            fail_after_writes: Some(1),
            ..Default::default()
        };
        let mut boundary_recorded = 0usize;

        let err = super::write_coalesced_window_requests(
            &mut boundary_writer,
            &mut boundary_routes,
            None,
            |i| &boundary_requests[i],
            |count| boundary_recorded += count as usize,
        )
        .await
        .expect_err("second chunk write failure must propagate");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(boundary_writer.chunks.len(), 1);
        assert_eq!(boundary_recorded, 10);
    }

    struct PartialWriteFailWriter {
        remaining_bytes: usize,
        written: Vec<u8>,
    }

    impl tokio::io::AsyncWrite for PartialWriteFailWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.remaining_bytes == 0 {
                return std::task::Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "simulated partial write failure",
                )));
            }
            let take = self.remaining_bytes.min(buf.len());
            self.remaining_bytes -= take;
            self.written.extend_from_slice(&buf[..take]);
            std::task::Poll::Ready(Ok(take))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn window_burst_partial_write_accounts_only_complete_commands() {
        let requests = [
            RequestContext::parse(b"ARTICLE <one@example.com>\r\n").unwrap(),
            RequestContext::parse(b"ARTICLE <two@example.com>\r\n").unwrap(),
        ];
        let cmd0_len = requests[0].request_wire_len().get();
        let mut routes = vec![send_upstream_route(), send_upstream_route()];
        let mut writer = PartialWriteFailWriter {
            remaining_bytes: cmd0_len + 5,
            written: Vec::new(),
        };
        let mut recorded_commands = 0usize;

        let err = super::write_coalesced_window_requests(
            &mut writer,
            &mut routes,
            None,
            |i| &requests[i],
            |count| recorded_commands += count as usize,
        )
        .await
        .expect_err("partial write followed by BrokenPipe must propagate");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(recorded_commands, 1);
        assert!(matches!(
            routes[0],
            super::ArticleWindowRequest::SendUpstream { sent: true, .. }
        ));
        assert!(matches!(
            routes[1],
            super::ArticleWindowRequest::SendUpstream { sent: false, .. }
        ));
    }

    #[tokio::test]
    async fn write_and_flush_article_window_requests_records_batched_command_totals() {
        let (port, _accept_count) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let mut conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut router = crate::router::BackendSelector::new();
        let backend_id = router.add_backend(
            crate::types::ServerName::try_new("primary").unwrap(),
            make_provider(port),
            0,
        );
        let router = Arc::new(router);

        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(client_addr),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 1),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(1),
        )
        .build();

        let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
        for i in 0..4 {
            batch.push_for_test(
                RequestContext::parse(format!("ARTICLE <batch-{i}@example.com>\r\n").as_bytes())
                    .unwrap(),
            );
        }
        let mut routes = vec![
            send_upstream_route(),
            super::ArticleWindowRequest::KnownMissing,
            send_upstream_route(),
            send_upstream_route(),
        ];

        let in_flight = session
            .write_and_flush_article_window_requests(
                &router,
                backend_id,
                &mut routes,
                &batch,
                &mut conn,
            )
            .await
            .unwrap();
        conn.fail_backend();

        assert_eq!(in_flight, 3);
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 3);
        drop(routes);
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 0);
        let snapshot = session.metrics.snapshot(None);
        assert_eq!(snapshot.backend_stats[0].total_commands.get(), 3);
        assert!(
            snapshot
                .user_stats
                .iter()
                .all(|u| u.total_commands.get() == 0),
            "upstream window dispatch must not count user commands before client delivery"
        );
    }

    struct PendingAfterFirstCommandWriter {
        remaining_bytes: usize,
    }

    impl tokio::io::AsyncWrite for PendingAfterFirstCommandWriter {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if self.remaining_bytes == 0 {
                return std::task::Poll::Pending;
            }
            let take = self.remaining_bytes.min(buf.len());
            self.remaining_bytes -= take;
            std::task::Poll::Ready(Ok(take))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn write_coalesced_window_requests_from_records_sent_command_on_cancellation() {
        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(client_addr),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 1),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(1),
        )
        .build();
        assert!(session.set_username("alice".to_string()).is_new());

        let requests = [
            RequestContext::parse(b"ARTICLE <cancel0@example.com>\r\n").unwrap(),
            RequestContext::parse(b"ARTICLE <cancel1@example.com>\r\n").unwrap(),
        ];
        let cmd0_len = requests[0].request_wire_len().get();
        let mut routes = vec![send_upstream_route(), send_upstream_route()];
        let mut writer = PendingAfterFirstCommandWriter {
            remaining_bytes: cmd0_len,
        };
        let backend_id = BackendId::from_index(0);

        {
            let write_fut = super::write_coalesced_window_requests_from(
                &mut writer,
                &mut routes,
                0,
                0,
                None,
                |idx| &requests[idx],
                |count| {
                    session.metrics.record_commands(backend_id, count);
                    session.record_user_commands(count);
                },
            );
            tokio::pin!(write_fut);
            assert!(futures::poll!(write_fut.as_mut()).is_pending());
        }

        assert!(matches!(
            routes[0],
            super::ArticleWindowRequest::SendUpstream { sent: true, .. }
        ));
        assert!(matches!(
            routes[1],
            super::ArticleWindowRequest::SendUpstream { sent: false, .. }
        ));

        let snapshot = session.metrics.snapshot(None);
        assert_eq!(snapshot.backend_stats[0].total_commands.get(), 1);
        let alice = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == "alice")
            .expect("authenticated user stats present");
        assert_eq!(alice.total_commands.get(), 1);
    }

    #[tokio::test]
    async fn write_coalesced_window_requests_from_attaches_guard_while_blocked_on_next_write() {
        let mut router = crate::router::BackendSelector::new();
        let backend_id = router.add_backend(
            crate::types::ServerName::try_new("primary").unwrap(),
            make_provider(0),
            0,
        );
        let router = Arc::new(router);

        let requests = [
            RequestContext::parse(b"ARTICLE <pending0@example.com>\r\n").unwrap(),
            RequestContext::parse(b"ARTICLE <pending1@example.com>\r\n").unwrap(),
        ];
        let cmd0_len = requests[0].request_wire_len().get();
        let mut routes = vec![send_upstream_route(), send_upstream_route()];
        let mut writer = PendingAfterFirstCommandWriter {
            remaining_bytes: cmd0_len,
        };

        {
            let write_fut = super::write_coalesced_window_requests_from(
                &mut writer,
                &mut routes,
                0,
                0,
                Some(super::WindowGuardTarget {
                    router: &router,
                    backend_id,
                }),
                |idx| &requests[idx],
                |_| {},
            );
            tokio::pin!(write_fut);
            assert!(futures::poll!(write_fut.as_mut()).is_pending());
            assert_eq!(
                router.backend_load(backend_id).unwrap().get(),
                1,
                "command written before blocking must already be tracked as pending load"
            );
        }

        assert!(matches!(
            routes[0],
            super::ArticleWindowRequest::SendUpstream {
                sent: true,
                guard: Some(_),
                ..
            }
        ));
        assert!(matches!(
            routes[1],
            super::ArticleWindowRequest::SendUpstream {
                sent: false,
                guard: None,
                ..
            }
        ));
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 1);
        drop(routes);
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn exhaustive_short_windows_preserve_order_and_retire_surplus_replies() {
        use crate::session::handlers::pipeline::RequestBatch;
        use crate::session::multiline_framing::framing_pipeline_fixture;
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpStream;

        async fn pair() -> (TcpStream, TcpStream) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            (client, listener.accept().await.unwrap().0)
        }

        let (port, _) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let mut router = crate::router::BackendSelector::new();
        let backend_id = router.add_backend(
            crate::types::ServerName::try_new("primary").unwrap(),
            provider.clone(),
            0,
        );
        let router = Arc::new(router);
        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:9999".parse::<std::net::SocketAddr>().unwrap(),
            ),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(1),
        )
        .build();
        assert!(!session.cache.stores_payload_responses());
        // Enumerate each three-slot window containing an upstream request.
        // 0 = ARTICLE, 1 = BODY, 2 = HEAD, 3 = a local known miss.
        for pattern in 0..63 {
            for surplus in [false, true] {
                let mut batch = RequestBatch::new();
                let mut requests = smallvec::SmallVec::new();
                let mut upstream = Vec::new();
                let mut expected = Vec::new();
                let mut in_flight = 0;
                for index in 0..3 {
                    let kind = (pattern >> (2 * index)) & 3usize;
                    let (command, wire) = framing_pipeline_fixture(kind.min(2), 1 + index);
                    batch.push_for_test(RequestContext::parse(&command).unwrap());
                    if kind == 3 {
                        requests.push(super::ArticleWindowRequest::KnownMissing);
                        expected.extend_from_slice(crate::protocol::NO_SUCH_ARTICLE);
                    } else {
                        let mut route = send_upstream_route();
                        route.mark_sent(Some(super::WindowGuardTarget {
                            router: &router,
                            backend_id,
                        }));
                        requests.push(route);
                        in_flight += 1;
                        upstream.extend_from_slice(&wire);
                        expected.extend_from_slice(&wire);
                    }
                }
                if surplus {
                    upstream.extend_from_slice(b"430 Unexpected\r\n");
                }
                let mut conn = provider
                    .checkout_connection_guard()
                    .await
                    .unwrap()
                    .activate();
                let (tcp, mut backend) = pair().await;
                *conn.stream_mut() = crate::stream::ConnectionStream::plain(tcp);
                backend.write_all(&upstream).await.unwrap();
                let (socket, mut peer) = pair().await;
                let mut client_writer = crate::session::ClientWriter::new(socket.into_split().1);
                let mut state = super::PerCommandLoopState::new(
                    super::AuthenticationAccess::from_auth_enabled(false),
                );
                state.transfer_mode =
                    crate::session::handlers::PassthroughTransferMode::SpliceLargeBodies;
                let mut lease = super::BatchBackendConnection::default();
                tokio::time::timeout(
                    Duration::from_secs(3),
                    session.forward_sent_article_window_responses(
                        super::SentArticleWindow {
                            backend_id,
                            requests,
                            in_flight,
                            conn,
                        },
                        super::PipelineCommandParams {
                            router: &router,
                            client_writer: &mut client_writer,
                            state: &mut state,
                            batch: &mut batch,
                            backend_connection: &mut lease,
                        },
                    ),
                )
                .await
                .unwrap()
                .unwrap();
                lease.complete_success();
                drop(client_writer);
                let mut delivered = vec![0; expected.len()];
                peer.read_exact(&mut delivered).await.unwrap();
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
                assert_eq!(delivered, expected, "pattern={pattern} surplus={surplus}");
                assert_eq!(
                    state.backend_to_client_bytes.as_u64(),
                    expected.len() as u64
                );
                assert_eq!(
                    provider.status_counts().available,
                    usize::from(!surplus),
                    "pattern={pattern} surplus={surplus}"
                );
                assert_eq!(router.backend_load(backend_id).unwrap().get(), 0);
            }
        }
    }

    #[tokio::test]
    async fn batched_window_ending_with_known_missing_retires_session_fatal_connection() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = backend_listener.accept().await {
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    if w.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        match RequestContext::parse(line.as_bytes()).map(|req| req.kind()) {
                            Some(crate::protocol::RequestKind::Quit) => {
                                let _ = w.write_all(b"205 Goodbye\r\n").await;
                                break;
                            }
                            Some(crate::protocol::RequestKind::Body) => {
                                let _ = w.write_all(b"480 Auth required\r\n").await;
                            }
                            _ => {
                                let _ = w.write_all(b"200 OK\r\n").await;
                            }
                        }
                        line.clear();
                    }
                });
            }
        });

        let cache = Arc::new(crate::cache::UnifiedCache::memory(
            1_000_000,
            std::time::Duration::from_secs(60),
        ));
        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", backend_port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut router = crate::router::BackendSelector::with_strategy(
            crate::config::BackendSelectionStrategy::WeightedRoundRobin,
        );
        router.add_backend_with_slot(
            crate::types::ServerName::try_new("b0".to_string()).unwrap(),
            provider.clone(),
            0,
            crate::cache::AvailabilitySlot::new(0).unwrap(),
        );
        let router = Arc::new(router);

        let missing_id =
            crate::types::MessageId::new("<known-miss@example.com>".to_string()).unwrap();
        cache
            .record_availability_missing(
                missing_id,
                crate::cache::AvailabilitySlot::new(0).unwrap(),
            )
            .await;
        cache.sync().await;

        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_port = client_listener.local_addr().unwrap().port();
        let client_stream = tokio::net::TcpStream::connect(("127.0.0.1", client_port))
            .await
            .unwrap();
        let (proxy_side, _) = client_listener.accept().await.unwrap();
        let (_pr, pw) = proxy_side.into_split();
        let (cr, _cw) = client_stream.into_split();
        let mut client_writer = crate::session::ClientWriter::new(pw);

        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:9999".parse::<std::net::SocketAddr>().unwrap(),
            ),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 8),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(1),
        )
        .with_cache(Arc::clone(&cache))
        .build();

        let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
        batch.push_for_test(
            crate::protocol::RequestContext::parse(b"BODY <fatal0@example.com>\r\n").unwrap(),
        );
        batch.push_for_test(
            crate::protocol::RequestContext::parse(b"BODY <known-miss@example.com>\r\n").unwrap(),
        );

        let mut state =
            super::PerCommandLoopState::new(super::AuthenticationAccess::from_auth_enabled(false));
        let mut backend_connection = super::BatchBackendConnection::default();
        session
            .execute_pipelineable_batch(
                &router,
                &mut client_writer,
                &mut state,
                &mut batch,
                &mut backend_connection,
            )
            .await
            .unwrap();
        backend_connection.complete_success();

        assert_eq!(
            provider.status_counts().size,
            0,
            "session-fatal 480 before KnownMissing in batch must retire backend connection"
        );
        drop(client_writer);
        let mut reader = BufReader::new(cr);
        let mut l1 = String::new();
        let mut l2 = String::new();
        reader.read_line(&mut l1).await.unwrap();
        reader.read_line(&mut l2).await.unwrap();
        assert_eq!(
            crate::protocol::StatusCode::parse(l1.as_bytes())
                .unwrap()
                .as_u16(),
            crate::protocol::codes::INTERNAL_FAULT
        );
        assert_eq!(
            crate::protocol::StatusCode::parse(l2.as_bytes())
                .unwrap()
                .as_u16(),
            430
        );
    }

    #[tokio::test]
    async fn pipelined_known_missing_and_mixed_window_conserve_user_and_backend_commands() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = listener.local_addr().unwrap().port();
        let backend_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let trimmed = line.trim();
                                if trimmed.eq_ignore_ascii_case("COMPRESS DEFLATE") {
                                    let _ = write_half.write_all(b"500 Not supported\r\n").await;
                                } else if trimmed.eq_ignore_ascii_case("MODE READER") {
                                    let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                } else if trimmed.eq_ignore_ascii_case("QUIT") {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                } else {
                                    let _ = write_half
                                        .write_all(b"222 0 <hit@example.com> body\r\nbody\r\n.\r\n")
                                        .await;
                                }
                            }
                        }
                    }
                });
            }
        });

        let mut router = crate::router::BackendSelector::new();
        let backend_id = router.add_backend(
            crate::types::ServerName::try_new("primary").unwrap(),
            make_provider(backend_port),
            0,
        );
        let slot = router.availability_slot(backend_id).unwrap();

        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_port = client_listener.local_addr().unwrap().port();
        let mut session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:42000".parse::<std::net::SocketAddr>().unwrap(),
            ),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(1),
        )
        .with_router(Arc::new(router))
        .with_routing_mode(crate::config::RoutingMode::PerCommand)
        .build();
        let metrics = session.metrics.clone();

        for missing_id in ["<miss0@example.com>", "<miss1@example.com>"] {
            session
                .cache
                .record_availability_missing(
                    crate::types::MessageId::from_borrowed(missing_id).unwrap(),
                    slot,
                )
                .await;
        }

        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", client_port))
            .await
            .unwrap();
        let (server_stream, _) = client_listener.accept().await.unwrap();
        let session_task =
            tokio::spawn(async move { session.handle_per_command_routing(server_stream).await });

        // Pipeline 1: AllKnownMissing (2 local 430s, 0 backend commands)
        // Pipeline 2: Mixed [KnownMissing, SendUpstream] (1 local 430, 1 backend command)
        let req_hit = b"BODY <hit@example.com>\r\n";
        let resp_hit = b"222 0 <hit@example.com> body\r\nbody\r\n.\r\n";
        client
            .write_all(b"BODY <miss0@example.com>\r\nBODY <miss1@example.com>\r\n")
            .await
            .unwrap();
        let mut reader = BufReader::new(&mut client);
        for _ in 0..2 {
            let mut reply = Vec::new();
            reader.read_until(b'\n', &mut reply).await.unwrap();
            assert_eq!(reply, crate::protocol::NO_SUCH_ARTICLE);
        }

        reader
            .get_mut()
            .write_all(b"BODY <miss0@example.com>\r\nBODY <hit@example.com>\r\nQUIT\r\n")
            .await
            .unwrap();
        let mut mixed_miss = Vec::new();
        reader.read_until(b'\n', &mut mixed_miss).await.unwrap();
        assert_eq!(mixed_miss, crate::protocol::NO_SUCH_ARTICLE);
        let mut got_hit = vec![0u8; resp_hit.len()];
        tokio::io::AsyncReadExt::read_exact(&mut reader, &mut got_hit)
            .await
            .unwrap();
        assert_eq!(got_hit, resp_hit);
        let mut quit_reply = Vec::new();
        reader.read_until(b'\n', &mut quit_reply).await.unwrap();
        assert_eq!(quit_reply, crate::protocol::CONNECTION_CLOSING);
        drop(reader);
        drop(client);

        session_task.await.unwrap().unwrap();
        backend_task.abort();

        let snapshot = metrics.snapshot(None);
        assert_eq!(snapshot.backend_stats[0].total_commands.get(), 1);
        assert_eq!(
            snapshot.backend_stats[0].bytes_sent.as_u64(),
            req_hit.len() as u64
        );
        assert_eq!(
            snapshot.backend_stats[0].bytes_received.as_u64(),
            resp_hit.len() as u64
        );
        assert_eq!(snapshot.backend_stats[0].errors.get(), 0);

        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        // 4 client article commands total (2 AllKnownMissing + 1 KnownMissing + 1 SendUpstream)
        assert_eq!(anon.total_commands.get(), 4);
    }

    #[tokio::test]
    async fn all_known_missing_window_write_failure_records_each_sent_reply() {
        struct FailAfterBytesWriter {
            allow_bytes: usize,
            written: usize,
        }

        impl tokio::io::AsyncWrite for FailAfterBytesWriter {
            fn poll_write(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                if self.written >= self.allow_bytes {
                    return std::task::Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "client disconnected on second reply",
                    )));
                }
                let take = (self.allow_bytes - self.written).min(buf.len());
                self.written += take;
                std::task::Poll::Ready(Ok(take))
            }

            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }

            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        let metrics = crate::metrics::MetricsCollector::new(1);
        let client_addr: std::net::SocketAddr = "127.0.0.1:41002".parse().unwrap();
        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(client_addr),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            metrics.clone(),
        )
        .build();

        let mut writer = FailAfterBytesWriter {
            allow_bytes: crate::protocol::NO_SUCH_ARTICLE.len(),
            written: 0,
        };
        let mut backend_to_client_bytes = super::BackendToClientBytes::zero();

        let first_cmd = b"BODY <missing-1@example.com>\r\n";
        let second_cmd = b"BODY <missing-2@example.com>\r\n";
        let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
        batch.push_for_test(RequestContext::parse(first_cmd).unwrap());
        batch.push_for_test(RequestContext::parse(second_cmd).unwrap());

        let err = session
            .write_known_missing_responses_to_writer(
                &mut writer,
                &mut backend_to_client_bytes,
                &batch,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            crate::session::SessionError::ClientDisconnect(_)
        ));
        assert_eq!(
            backend_to_client_bytes.as_u64(),
            crate::protocol::NO_SUCH_ARTICLE.len() as u64
        );

        let snapshot = metrics.snapshot(None);
        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        assert_eq!(
            anon.total_commands.get(),
            1,
            "first 430 written before disconnect on second 430 must count 1 command"
        );
        assert_eq!(anon.bytes_sent.as_u64(), first_cmd.len() as u64);
        assert_eq!(
            anon.bytes_received.as_u64(),
            crate::protocol::NO_SUCH_ARTICLE.len() as u64
        );
    }

    async fn read_nntp_response(
        reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    ) -> (u16, String) {
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        let code = StatusCode::parse(status_line.as_bytes()).unwrap().as_u16();
        let mut body = String::new();
        if matches!(code, 220..=222) {
            reader.read_line(&mut body).await.unwrap();
            let mut terminator = String::new();
            reader.read_line(&mut terminator).await.unwrap();
            assert_eq!(terminator.trim(), ".");
        }
        (code, body)
    }

    async fn spawn_window_script_server<F>(
        responder: F,
    ) -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>)
    where
        F: Fn(&str) -> &'static [u8] + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let body_cmds = Arc::new(AtomicUsize::new(0));
        let accepts_clone = Arc::clone(&accepts);
        let body_cmds_clone = Arc::clone(&body_cmds);
        let responder = Arc::new(responder);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepts_clone.fetch_add(1, Ordering::SeqCst);
                let body_cmds_clone = Arc::clone(&body_cmds_clone);
                let responder = Arc::clone(&responder);
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    if w.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let parsed = RequestContext::parse(line.as_bytes());
                        match parsed.as_ref().map(RequestContext::kind) {
                            Some(crate::protocol::RequestKind::Quit) => {
                                let _ = w.write_all(b"205 Goodbye\r\n").await;
                                break;
                            }
                            Some(
                                crate::protocol::RequestKind::Article
                                | crate::protocol::RequestKind::Body
                                | crate::protocol::RequestKind::Head
                                | crate::protocol::RequestKind::Stat,
                            ) => {
                                body_cmds_clone.fetch_add(1, Ordering::SeqCst);
                                let msg_id = parsed
                                    .as_ref()
                                    .and_then(RequestContext::message_id)
                                    .unwrap_or("");
                                let reply = responder(msg_id);
                                if w.write_all(reply).await.is_err() {
                                    break;
                                }
                            }
                            _ => {
                                if w.write_all(b"200 OK\r\n").await.is_err() {
                                    break;
                                }
                            }
                        }
                        line.clear();
                    }
                });
            }
        });

        (port, accepts, body_cmds)
    }

    #[tokio::test]
    async fn window_clean_refusal_single_backend_replies_503_in_order_and_reuses_conn() {
        let (port, accepts, _cmds) = spawn_window_script_server(|msg_id| match msg_id {
            "<w-refuse1@example.com>" => b"451 Local error in processing\r\n",
            "<w-ok0@example.com>" => b"222 0 <w-ok0@example.com> body\r\nok0\r\n.\r\n",
            "<w-ok2@example.com>" => b"222 0 <w-ok2@example.com> body\r\nok2\r\n.\r\n",
            "<w-ok3@example.com>" => b"222 0 <w-ok3@example.com> body\r\nok3\r\n.\r\n",
            "<w-ok4@example.com>" => b"222 0 <w-ok4@example.com> body\r\nok4\r\n.\r\n",
            "<w-ok5@example.com>" => b"222 0 <w-ok5@example.com> body\r\nok5\r\n.\r\n",
            _ => b"430 No such article\r\n",
        })
        .await;

        let cache = Arc::new(crate::cache::UnifiedCache::memory(
            1_000_000,
            Duration::from_secs(60),
        ));
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut router = crate::router::BackendSelector::with_strategy(
            crate::config::BackendSelectionStrategy::WeightedRoundRobin,
        );
        router.add_backend_with_slot(
            crate::types::ServerName::try_new("b0".to_string()).unwrap(),
            provider.clone(),
            0,
            crate::cache::AvailabilitySlot::new(0).unwrap(),
        );
        let router = Arc::new(router);

        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_stream = tokio::net::TcpStream::connect(client_listener.local_addr().unwrap())
            .await
            .unwrap();
        let (proxy_side, _) = client_listener.accept().await.unwrap();
        let (_pr, pw) = proxy_side.into_split();
        let (cr, _cw) = client_stream.into_split();
        let mut client_writer = crate::session::ClientWriter::new(pw);

        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:41010".parse::<std::net::SocketAddr>().unwrap(),
            ),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 8),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(1),
        )
        .with_cache(Arc::clone(&cache))
        .build();

        let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
        for cmd in [
            b"BODY <w-ok0@example.com>\r\n".as_slice(),
            b"BODY <w-refuse1@example.com>\r\n".as_slice(),
            b"BODY <w-ok2@example.com>\r\n".as_slice(),
            b"BODY <w-ok3@example.com>\r\n".as_slice(),
            b"BODY <w-ok4@example.com>\r\n".as_slice(),
            b"BODY <w-ok5@example.com>\r\n".as_slice(),
        ] {
            batch.push_for_test(RequestContext::parse(cmd).unwrap());
        }

        let mut state =
            super::PerCommandLoopState::new(super::AuthenticationAccess::from_auth_enabled(false));
        let mut backend_connection = super::BatchBackendConnection::default();
        session
            .execute_pipelineable_batch(
                &router,
                &mut client_writer,
                &mut state,
                &mut batch,
                &mut backend_connection,
            )
            .await
            .unwrap();
        backend_connection.complete_success();
        drop(client_writer);

        let mut reader = BufReader::new(cr);
        let expected = [
            (222, "ok0\r\n"),
            (crate::protocol::codes::INTERNAL_FAULT, ""),
            (222, "ok2\r\n"),
            (222, "ok3\r\n"),
            (222, "ok4\r\n"),
            (222, "ok5\r\n"),
        ];
        for (expected_code, expected_body) in expected {
            let (code, body) = read_nntp_response(&mut reader).await;
            assert_eq!(code, expected_code);
            assert_eq!(body, expected_body);
        }

        assert_eq!(
            accepts.load(Ordering::SeqCst),
            1,
            "clean 451 refusal mid-window must keep the healthy backend connection"
        );
        let snapshot = session.metrics.snapshot(None);
        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        assert_eq!(
            anon.total_commands.get(),
            6,
            "6-command window with mid-window 451 -> 503 must count exactly 6 user commands"
        );
        cache.sync().await;
        let refused_id =
            crate::types::MessageId::new("<w-refuse1@example.com>".to_string()).unwrap();
        let missing_bits = cache
            .get(&refused_id)
            .await
            .map_or(0usize, |e| e.availability().missing_bits());
        assert_eq!(
            missing_bits, 0,
            "window refusal must never record a 430 bit"
        );
    }

    #[tokio::test]
    async fn window_clean_refusal_fails_over_to_same_tier_peer_without_escalating() {
        let (p0, b0_accepts, _b0_cmds) = spawn_window_script_server(|msg_id| match msg_id {
            "<m-ok0@example.com>" => b"222 0 <m-ok0@example.com> body\r\nb0-ok0\r\n.\r\n",
            "<m-refuse1@example.com>" => b"451 Local error\r\n",
            "<m-block2@example.com>" => b"500 Backend error\r\n",
            "<m-ok3@example.com>" => b"222 0 <m-ok3@example.com> body\r\nb0-ok3\r\n.\r\n",
            "<m-ok4@example.com>" => b"222 0 <m-ok4@example.com> body\r\nb0-ok4\r\n.\r\n",
            _ => b"430 No such article\r\n",
        })
        .await;
        let (p1, _b1_accepts, _b1_cmds) = spawn_window_script_server(|msg_id| match msg_id {
            "<m-refuse1@example.com>" => b"222 0 <m-refuse1@example.com> body\r\nb1-hit1\r\n.\r\n",
            "<m-block2@example.com>" => b"430 No such article\r\n",
            _ => b"430 No such article\r\n",
        })
        .await;
        let (p2, _b2_accepts, b2_cmds) = spawn_window_script_server(|_| {
            b"222 0 <backup@example.com> body\r\nb2-backup\r\n.\r\n"
        })
        .await;

        let cache = Arc::new(crate::cache::UnifiedCache::memory(
            1_000_000,
            Duration::from_secs(60),
        ));
        let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
            .max_connections(1)
            .build()
            .unwrap();
        let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
            .max_connections(1)
            .build()
            .unwrap();
        let prov2 = DeadpoolConnectionProvider::builder("127.0.0.1", p2)
            .max_connections(1)
            .build()
            .unwrap();

        let mut router = crate::router::BackendSelector::with_strategy(
            crate::config::BackendSelectionStrategy::WeightedRoundRobin,
        );
        let b0_id = router.add_backend_with_slot(
            crate::types::ServerName::try_new("t0-window".to_string()).unwrap(),
            prov0.clone(),
            0,
            crate::cache::AvailabilitySlot::new(0).unwrap(),
        );
        router.add_backend_with_slot(
            crate::types::ServerName::try_new("t0-peer".to_string()).unwrap(),
            prov1,
            0,
            crate::cache::AvailabilitySlot::new(1).unwrap(),
        );
        router.add_backend_with_slot(
            crate::types::ServerName::try_new("t1-backup".to_string()).unwrap(),
            prov2,
            1,
            crate::cache::AvailabilitySlot::new(2).unwrap(),
        );
        let router = Arc::new(router);

        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_stream = tokio::net::TcpStream::connect(client_listener.local_addr().unwrap())
            .await
            .unwrap();
        let (proxy_side, _) = client_listener.accept().await.unwrap();
        let (_pr, pw) = proxy_side.into_split();
        let (cr, _cw) = client_stream.into_split();
        let mut client_writer = crate::session::ClientWriter::new(pw);

        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:41011".parse::<std::net::SocketAddr>().unwrap(),
            ),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 8),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(3),
        )
        .with_cache(Arc::clone(&cache))
        .build();

        let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
        for cmd in [
            b"BODY <m-ok0@example.com>\r\n".as_slice(),
            b"BODY <m-refuse1@example.com>\r\n".as_slice(),
            b"BODY <m-block2@example.com>\r\n".as_slice(),
            b"BODY <m-ok3@example.com>\r\n".as_slice(),
            b"BODY <m-ok4@example.com>\r\n".as_slice(),
        ] {
            batch.push_for_test(RequestContext::parse(cmd).unwrap());
        }

        let target = super::SingleBackendArticleWindow {
            backend_id: b0_id,
            availability_slot: crate::cache::AvailabilitySlot::new(0).unwrap(),
            provider: &prov0,
        };
        let mut state =
            super::PerCommandLoopState::new(super::AuthenticationAccess::from_auth_enabled(false));
        let mut backend_connection = super::BatchBackendConnection::default();
        session
            .forward_single_backend_article_window(
                target,
                super::PipelineCommandParams {
                    router: &router,
                    client_writer: &mut client_writer,
                    state: &mut state,
                    batch: &mut batch,
                    backend_connection: &mut backend_connection,
                },
            )
            .await
            .unwrap();
        backend_connection.complete_success();
        drop(client_writer);

        let mut reader = BufReader::new(cr);
        let expected = [
            (222, "b0-ok0\r\n"),
            (222, "b1-hit1\r\n"),
            (crate::protocol::codes::INTERNAL_FAULT, ""),
            (222, "b0-ok3\r\n"),
            (222, "b0-ok4\r\n"),
        ];
        for (expected_code, expected_body) in expected {
            let (code, body) = read_nntp_response(&mut reader).await;
            assert_eq!(code, expected_code);
            assert_eq!(body, expected_body);
        }

        assert_eq!(b0_accepts.load(Ordering::SeqCst), 1);
        assert_eq!(
            b2_cmds.load(Ordering::SeqCst),
            0,
            "tier-0 window refusal must never unlock tier 1"
        );
        cache.sync().await;
        let block_id = crate::types::MessageId::new("<m-block2@example.com>".to_string()).unwrap();
        let block_bits = cache
            .get(&block_id)
            .await
            .map_or(0usize, |e| e.availability().missing_bits());
        assert_eq!(
            block_bits & crate::cache::AvailabilitySlot::new(0).unwrap().bit(),
            0,
            "refusing window backend must not get a 430 bit"
        );
        assert_ne!(
            block_bits & crate::cache::AvailabilitySlot::new(1).unwrap().bit(),
            0,
            "same-tier peer returning 430 must record its 430 bit"
        );
    }

    #[tokio::test]
    async fn window_session_fatal_refusal_retires_conn_and_preserves_order_for_sent_and_unsent() {
        let (p0, b0_accepts, _b0_cmds) = spawn_window_script_server(|msg_id| match msg_id {
            "<f-ok0@example.com>" => b"222 0 <f-ok0@example.com> body\r\nb0-ok0\r\n.\r\n",
            "<f-fatal1@example.com>" => b"480 Authentication required\r\n",
            "<f-ok2@example.com>" => b"222 0 <f-ok2@example.com> body\r\nok2\r\n.\r\n",
            "<f-ok3@example.com>" => b"222 0 <f-ok3@example.com> body\r\nok3\r\n.\r\n",
            "<f-ok4@example.com>" => b"222 0 <f-ok4@example.com> body\r\nok4\r\n.\r\n",
            "<f-ok5@example.com>" => b"222 0 <f-ok5@example.com> body\r\nok5\r\n.\r\n",
            _ => b"430 No such article\r\n",
        })
        .await;
        let (p1, _b1_accepts, _b1_cmds) = spawn_window_script_server(|msg_id| match msg_id {
            "<f-fatal1@example.com>" => b"222 0 <f-fatal1@example.com> body\r\nb1-fatal1\r\n.\r\n",
            "<f-ok2@example.com>" => b"222 0 <f-ok2@example.com> body\r\nok2\r\n.\r\n",
            "<f-ok3@example.com>" => b"222 0 <f-ok3@example.com> body\r\nok3\r\n.\r\n",
            "<f-ok4@example.com>" => b"222 0 <f-ok4@example.com> body\r\nok4\r\n.\r\n",
            "<f-ok5@example.com>" => b"222 0 <f-ok5@example.com> body\r\nok5\r\n.\r\n",
            _ => b"430 No such article\r\n",
        })
        .await;

        let cache = Arc::new(crate::cache::UnifiedCache::memory(
            1_000_000,
            Duration::from_secs(60),
        ));
        let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
            .max_connections(1)
            .build()
            .unwrap();
        let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
            .max_connections(1)
            .build()
            .unwrap();

        let mut router = crate::router::BackendSelector::with_strategy(
            crate::config::BackendSelectionStrategy::WeightedRoundRobin,
        );
        let b0_id = router.add_backend_with_slot(
            crate::types::ServerName::try_new("t0-fatal".to_string()).unwrap(),
            prov0.clone(),
            0,
            crate::cache::AvailabilitySlot::new(0).unwrap(),
        );
        router.add_backend_with_slot(
            crate::types::ServerName::try_new("t0-peer".to_string()).unwrap(),
            prov1,
            0,
            crate::cache::AvailabilitySlot::new(1).unwrap(),
        );
        let router = Arc::new(router);

        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_stream = tokio::net::TcpStream::connect(client_listener.local_addr().unwrap())
            .await
            .unwrap();
        let (proxy_side, _) = client_listener.accept().await.unwrap();
        let (_pr, pw) = proxy_side.into_split();
        let (cr, _cw) = client_stream.into_split();
        let mut client_writer = crate::session::ClientWriter::new(pw);

        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:41012".parse::<std::net::SocketAddr>().unwrap(),
            ),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 8),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(2),
        )
        .with_cache(Arc::clone(&cache))
        .build();

        let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
        for cmd in [
            b"BODY <f-ok0@example.com>\r\n".as_slice(),
            b"BODY <f-fatal1@example.com>\r\n".as_slice(),
            b"BODY <f-ok2@example.com>\r\n".as_slice(),
            b"BODY <f-ok3@example.com>\r\n".as_slice(),
            b"BODY <f-ok4@example.com>\r\n".as_slice(),
            b"BODY <f-ok5@example.com>\r\n".as_slice(),
        ] {
            batch.push_for_test(RequestContext::parse(cmd).unwrap());
        }

        let target = super::SingleBackendArticleWindow {
            backend_id: b0_id,
            availability_slot: crate::cache::AvailabilitySlot::new(0).unwrap(),
            provider: &prov0,
        };
        let mut state =
            super::PerCommandLoopState::new(super::AuthenticationAccess::from_auth_enabled(false));
        let mut backend_connection = super::BatchBackendConnection::default();
        session
            .forward_single_backend_article_window(
                target,
                super::PipelineCommandParams {
                    router: &router,
                    client_writer: &mut client_writer,
                    state: &mut state,
                    batch: &mut batch,
                    backend_connection: &mut backend_connection,
                },
            )
            .await
            .unwrap();
        backend_connection.complete_success();
        drop(client_writer);

        let mut reader = BufReader::new(cr);
        let expected = [
            (222, "b0-ok0\r\n"),
            (222, "b1-fatal1\r\n"),
            (222, "ok2\r\n"),
            (222, "ok3\r\n"),
            (222, "ok4\r\n"),
            (222, "ok5\r\n"),
        ];
        for (expected_code, expected_body) in expected {
            let (code, body) = read_nntp_response(&mut reader).await;
            assert_eq!(code, expected_code);
            assert_eq!(body, expected_body);
        }

        // Verify the window connection on b0 was retired on 480 (next checkout dials fresh).
        prov0.checkout_connection_guard().await.unwrap().release();
        assert!(
            b0_accepts.load(Ordering::SeqCst) >= 2,
            "session-fatal 480 mid-window must retire the window connection"
        );
    }

    #[tokio::test]
    async fn window_dirty_single_in_flight_refusal_retires_conn_and_replies_503() {
        let (port, _accepts, _cmds) = spawn_window_script_server(|msg_id| match msg_id {
            "<d-ok0@example.com>" => b"222 0 <d-ok0@example.com> body\r\nok0\r\n.\r\n",
            "<d-dirty1@example.com>" => {
                b"451 Local error\r\n222 0 <stale@example.com> bogus\r\nstale\r\n.\r\n"
            }
            _ => b"430 No such article\r\n",
        })
        .await;

        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut router = crate::router::BackendSelector::with_strategy(
            crate::config::BackendSelectionStrategy::WeightedRoundRobin,
        );
        router.add_backend_with_slot(
            crate::types::ServerName::try_new("b0".to_string()).unwrap(),
            provider.clone(),
            0,
            crate::cache::AvailabilitySlot::new(0).unwrap(),
        );
        let router = Arc::new(router);

        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_stream = tokio::net::TcpStream::connect(client_listener.local_addr().unwrap())
            .await
            .unwrap();
        let (proxy_side, _) = client_listener.accept().await.unwrap();
        let (_pr, pw) = proxy_side.into_split();
        let (cr, _cw) = client_stream.into_split();
        let mut client_writer = crate::session::ClientWriter::new(pw);

        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:41013".parse::<std::net::SocketAddr>().unwrap(),
            ),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 8),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(1),
        )
        .build();

        let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
        batch.push_for_test(RequestContext::parse(b"BODY <d-ok0@example.com>\r\n").unwrap());
        batch.push_for_test(RequestContext::parse(b"BODY <d-dirty1@example.com>\r\n").unwrap());

        let mut state =
            super::PerCommandLoopState::new(super::AuthenticationAccess::from_auth_enabled(false));
        let mut backend_connection = super::BatchBackendConnection::default();
        session
            .execute_pipelineable_batch(
                &router,
                &mut client_writer,
                &mut state,
                &mut batch,
                &mut backend_connection,
            )
            .await
            .unwrap();
        backend_connection.complete_success();
        drop(client_writer);

        assert_eq!(
            provider.status_counts().size,
            0,
            "dirty single-in-flight refusal with trailing bytes must retire connection"
        );

        let mut reader = BufReader::new(cr);
        let (c0, b0) = read_nntp_response(&mut reader).await;
        let (c1, b1) = read_nntp_response(&mut reader).await;
        assert_eq!((c0, b0.as_str()), (222, "ok0\r\n"));
        assert_eq!(
            (c1, b1.as_str()),
            (crate::protocol::codes::INTERNAL_FAULT, "")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retained_lease_yields_to_waiting_client_on_current_thread_runtime() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = listener.local_addr().unwrap().port();
        let c1_in_flight = Arc::new(tokio::sync::Notify::new());
        let c2_waiting = Arc::new(tokio::sync::Notify::new());
        let served_order = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));

        let c1_in_flight_server = Arc::clone(&c1_in_flight);
        let c2_waiting_server = Arc::clone(&c2_waiting);
        let served_order_server = Arc::clone(&served_order);
        let backend_task = tokio::spawn(async move {
            let mut gated_first = false;
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                    continue;
                }
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let trimmed = line.trim();
                    let upper = trimmed.to_ascii_uppercase();
                    if upper == "COMPRESS DEFLATE" {
                        if write_half
                            .write_all(b"500 Not supported\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else if upper.get(..4) == Some("MODE") {
                        if write_half
                            .write_all(b"200 Posting allowed\r\n")
                            .await
                            .is_err()
                        {
                            break;
                        }
                    } else if upper == "QUIT" {
                        let _ = write_half.write_all(b"205 Bye\r\n").await;
                        break;
                    } else if let Some(msg_id) = trimmed.split_whitespace().nth(1) {
                        let client_tag = if msg_id.get(..4) == Some("<c1-") {
                            1
                        } else {
                            2
                        };
                        served_order_server.lock().unwrap().push(client_tag);
                        if !gated_first && client_tag == 1 {
                            gated_first = true;
                            c1_in_flight_server.notify_one();
                            c2_waiting_server.notified().await;
                        }
                        let resp = format!("222 0 {msg_id} body\r\nok-{client_tag}\r\n.\r\n");
                        if write_half.write_all(resp.as_bytes()).await.is_err() {
                            break;
                        }
                    } else if write_half.write_all(b"200 OK\r\n").await.is_err() {
                        break;
                    }
                    line.clear();
                }
            }
        });

        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", backend_port)
            .max_connections(1)
            .build()
            .unwrap();
        provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .release();

        let mut router = crate::router::BackendSelector::with_strategy(
            crate::config::BackendSelectionStrategy::WeightedRoundRobin,
        );
        router.add_backend_with_slot(
            crate::types::ServerName::try_new("b0".to_string()).unwrap(),
            provider.clone(),
            0,
            crate::cache::AvailabilitySlot::new(0).unwrap(),
        );
        let router = Arc::new(router);
        let buffer_pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 16);
        let auth = Arc::new(crate::auth::AuthHandler::new(None, None).unwrap());
        let metrics = crate::metrics::MetricsCollector::new(1);

        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_port = client_listener.local_addr().unwrap().port();

        let c1_stream = tokio::net::TcpStream::connect(("127.0.0.1", client_port))
            .await
            .unwrap();
        let (p1_stream, _) = client_listener.accept().await.unwrap();
        let c2_stream = tokio::net::TcpStream::connect(("127.0.0.1", client_port))
            .await
            .unwrap();
        let (p2_stream, _) = client_listener.accept().await.unwrap();

        let mut s1 = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:41031".parse::<std::net::SocketAddr>().unwrap(),
            ),
            buffer_pool.clone(),
            Arc::clone(&auth),
            metrics.clone(),
        )
        .with_router(Arc::clone(&router))
        .with_routing_mode(crate::config::RoutingMode::PerCommand)
        .build();
        let mut s2 = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:41032".parse::<std::net::SocketAddr>().unwrap(),
            ),
            buffer_pool,
            auth,
            metrics,
        )
        .with_router(Arc::clone(&router))
        .with_routing_mode(crate::config::RoutingMode::PerCommand)
        .build();

        let s1_task = tokio::spawn(async move { s1.handle_per_command_routing(p1_stream).await });
        let s2_task = tokio::spawn(async move { s2.handle_per_command_routing(p2_stream).await });

        let (c1_read, mut c1_write) = c1_stream.into_split();
        let (c2_read, mut c2_write) = c2_stream.into_split();

        // Queue two full 32-command batches for client 1 up front so client 1 always
        // has complete buffered commands ready when batch 1 finishes.
        let mut c1_cmds = String::new();
        for idx in 0..64 {
            c1_cmds.push_str(&format!("BODY <c1-{idx}@example.com>\r\n"));
        }
        c1_cmds.push_str("QUIT\r\n");
        c1_write.write_all(c1_cmds.as_bytes()).await.unwrap();

        c1_in_flight.notified().await;

        let mut c2_cmds = String::new();
        for idx in 0..4 {
            c2_cmds.push_str(&format!("BODY <c2-{idx}@example.com>\r\n"));
        }
        c2_cmds.push_str("QUIT\r\n");
        c2_write.write_all(c2_cmds.as_bytes()).await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while !provider.has_checkout_waiters() {
                provider.idle_lease_release_notified().await;
            }
        })
        .await
        .expect("client 2 must block waiting for the single backend slot");

        c2_waiting.notify_one();

        let c1_reader = tokio::spawn(async move {
            let mut reader = BufReader::new(c1_read);
            for _ in 0..64 {
                let (code, body) = read_nntp_response(&mut reader).await;
                assert_eq!((code, body.as_str()), (222, "ok-1\r\n"));
            }
            let (quit_code, _) = read_nntp_response(&mut reader).await;
            assert_eq!(quit_code, 205);
        });
        let c2_reader = tokio::spawn(async move {
            let mut reader = BufReader::new(c2_read);
            for _ in 0..4 {
                let (code, body) = read_nntp_response(&mut reader).await;
                assert_eq!((code, body.as_str()), (222, "ok-2\r\n"));
            }
            let (quit_code, _) = read_nntp_response(&mut reader).await;
            assert_eq!(quit_code, 205);
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            c1_reader.await.unwrap();
            c2_reader.await.unwrap();
            s1_task.await.unwrap().unwrap();
            s2_task.await.unwrap().unwrap();
        })
        .await
        .expect("both pipelined clients must complete without starvation");

        let order = served_order.lock().unwrap().clone();
        let first_c2 = order
            .iter()
            .position(|&tag| tag == 2)
            .expect("client 2 must have been served");
        let last_c1 = order
            .iter()
            .rposition(|&tag| tag == 1)
            .expect("client 1 must have been served");
        assert!(
            first_c2 < last_c1,
            "client 1 must yield its retained lease after batch 1 instead of monopolizing all batches (first_c2={first_c2}, last_c1={last_c1})"
        );

        backend_task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn single_backend_article_window_attaches_guards_only_for_sent_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = listener.local_addr().unwrap().port();
        let window_received = Arc::new(tokio::sync::Notify::new());
        let release_replies = Arc::new(tokio::sync::Notify::new());

        let window_received_server = Arc::clone(&window_received);
        let release_replies_server = Arc::clone(&release_replies);
        let backend_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            write_half.write_all(b"200 Ready\r\n").await.unwrap();

            let mut queued_ids = Vec::new();
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                let trimmed = line.trim();
                let upper = trimmed.to_ascii_uppercase();
                if upper == "COMPRESS DEFLATE" {
                    write_half
                        .write_all(b"500 Not supported\r\n")
                        .await
                        .unwrap();
                } else if upper.get(..4) == Some("MODE") {
                    write_half
                        .write_all(b"200 Posting allowed\r\n")
                        .await
                        .unwrap();
                } else if let Some(msg_id) = trimmed.split_whitespace().nth(1) {
                    queued_ids.push(msg_id.to_owned());
                    if queued_ids.len() == super::MAX_UPSTREAM_ARTICLE_WINDOW {
                        window_received_server.notify_one();
                        release_replies_server.notified().await;
                        for id in queued_ids.drain(..) {
                            let resp = format!("222 0 {id} body\r\nok\r\n.\r\n");
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                        }
                    } else if queued_ids.len() > super::MAX_UPSTREAM_ARTICLE_WINDOW
                        || queued_ids.iter().any(|id| id == "<g-23@example.com>")
                    {
                        for id in queued_ids.drain(..) {
                            let resp = format!("222 0 {id} body\r\nok\r\n.\r\n");
                            write_half.write_all(resp.as_bytes()).await.unwrap();
                        }
                    }
                } else {
                    write_half.write_all(b"200 OK\r\n").await.unwrap();
                }
                line.clear();
            }
        });

        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", backend_port)
            .max_connections(1)
            .build()
            .unwrap();
        let held_conn = provider.checkout_connection_guard().await.unwrap();

        let mut router = crate::router::BackendSelector::with_strategy(
            crate::config::BackendSelectionStrategy::WeightedRoundRobin,
        );
        let backend_id = router.add_backend_with_slot(
            crate::types::ServerName::try_new("b0".to_string()).unwrap(),
            provider.clone(),
            0,
            crate::cache::AvailabilitySlot::new(0).unwrap(),
        );
        let router = Arc::new(router);

        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_stream = tokio::net::TcpStream::connect(client_listener.local_addr().unwrap())
            .await
            .unwrap();
        let (proxy_side, _) = client_listener.accept().await.unwrap();
        let (_pr, pw) = proxy_side.into_split();
        let (cr, _cw) = client_stream.into_split();
        let mut client_writer = crate::session::ClientWriter::new(pw);

        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:41033".parse::<std::net::SocketAddr>().unwrap(),
            ),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 8),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(1),
        )
        .build();

        let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
        for idx in 0..24 {
            let cmd = format!("BODY <g-{idx}@example.com>\r\n");
            batch.push_for_test(RequestContext::parse(cmd.as_bytes()).unwrap());
        }

        let router_task = Arc::clone(&router);
        let provider_task = provider.clone();
        let window_task = tokio::spawn(async move {
            let target = super::SingleBackendArticleWindow {
                backend_id,
                availability_slot: crate::cache::AvailabilitySlot::new(0).unwrap(),
                provider: &provider_task,
            };
            let mut state = super::PerCommandLoopState::new(
                super::AuthenticationAccess::from_auth_enabled(false),
            );
            let mut backend_connection = super::BatchBackendConnection::default();
            session
                .forward_single_backend_article_window(
                    target,
                    super::PipelineCommandParams {
                        router: &router_task,
                        client_writer: &mut client_writer,
                        state: &mut state,
                        batch: &mut batch,
                        backend_connection: &mut backend_connection,
                    },
                )
                .await
                .unwrap();
            backend_connection.complete_success();
            drop(client_writer);
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while !provider.has_checkout_waiters() {
                provider.idle_lease_release_notified().await;
            }
        })
        .await
        .expect("window task must wait for the held backend connection");

        assert_eq!(
            router.backend_load(backend_id).unwrap().get(),
            0,
            "checkout waiter must not inflate pending load before sending upstream requests"
        );

        held_conn.release();

        tokio::time::timeout(Duration::from_secs(2), window_received.notified())
            .await
            .expect("backend must receive initial pipelined window");

        assert_eq!(
            router.backend_load(backend_id).unwrap().get(),
            super::MAX_UPSTREAM_ARTICLE_WINDOW,
            "pending load must reflect only sent in-flight window requests"
        );

        release_replies.notify_one();

        let mut reader = BufReader::new(cr);
        for _ in 0..24 {
            let (code, body) = read_nntp_response(&mut reader).await;
            assert_eq!((code, body.as_str()), (222, "ok\r\n"));
        }

        window_task.await.unwrap();
        assert_eq!(router.backend_load(backend_id).unwrap().get(), 0);
        backend_task.abort();
    }

    mod prop_window_refusal_tests {
        use super::{read_nntp_response, spawn_window_script_server};
        use crate::pool::DeadpoolConnectionProvider;
        use crate::protocol::RequestContext;
        use proptest::prelude::*;
        use std::sync::Arc;
        use std::sync::atomic::Ordering;
        use tokio::io::BufReader;
        use tokio::net::TcpListener;
        use tokio::time::Duration;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum WindowPrimaryOutcome {
            Hit222,
            Missing430,
            KnownMissing,
            CleanRefusal451,
            CleanRefusal500,
            SessionFatal480,
            SessionFatal502,
        }

        impl WindowPrimaryOutcome {
            const fn is_refusal(self) -> bool {
                matches!(
                    self,
                    Self::CleanRefusal451
                        | Self::CleanRefusal500
                        | Self::SessionFatal480
                        | Self::SessionFatal502
                )
            }

            const fn is_session_fatal(self) -> bool {
                matches!(self, Self::SessionFatal480 | Self::SessionFatal502)
            }
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum PeerOutcome {
            Hit222,
            Missing430,
            Refusal451,
        }

        fn primary_outcome_strategy() -> impl Strategy<Value = WindowPrimaryOutcome> {
            prop_oneof![
                Just(WindowPrimaryOutcome::Hit222),
                Just(WindowPrimaryOutcome::Missing430),
                Just(WindowPrimaryOutcome::KnownMissing),
                Just(WindowPrimaryOutcome::CleanRefusal451),
                Just(WindowPrimaryOutcome::CleanRefusal500),
                Just(WindowPrimaryOutcome::SessionFatal480),
                Just(WindowPrimaryOutcome::SessionFatal502),
            ]
        }

        fn peer_outcome_strategy() -> impl Strategy<Value = PeerOutcome> {
            prop_oneof![
                Just(PeerOutcome::Hit222),
                Just(PeerOutcome::Missing430),
                Just(PeerOutcome::Refusal451),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                failure_persistence: None,
                ..ProptestConfig::with_cases(48)
            })]

            #[test]
            fn prop_article_window_refusal_ordering_failover_and_conn_lifecycle(
                items in prop::collection::vec((primary_outcome_strategy(), peer_outcome_strategy()), 2..=7),
                has_peer in any::<bool>(),
                seed in 0usize..10_000usize,
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();

                rt.block_on(async move {
                    let b0_outcomes: Arc<Vec<WindowPrimaryOutcome>> =
                        Arc::new(items.iter().map(|(p, _)| *p).collect());
                    let b1_outcomes: Arc<Vec<PeerOutcome>> =
                        Arc::new(items.iter().map(|(_, peer)| *peer).collect());

                    let b0_map = Arc::clone(&b0_outcomes);
                    let (p0, b0_accepts, _b0_cmds) = spawn_window_script_server(move |msg_id| {
                        let idx = msg_id
                            .split('-')
                            .nth(1)
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(0);
                        match b0_map.get(idx).copied().unwrap_or(WindowPrimaryOutcome::Missing430) {
                            WindowPrimaryOutcome::Hit222 => match idx {
                                0 => b"222 0 <w-0> body\r\nb0-0\r\n.\r\n",
                                1 => b"222 0 <w-1> body\r\nb0-1\r\n.\r\n",
                                2 => b"222 0 <w-2> body\r\nb0-2\r\n.\r\n",
                                3 => b"222 0 <w-3> body\r\nb0-3\r\n.\r\n",
                                4 => b"222 0 <w-4> body\r\nb0-4\r\n.\r\n",
                                5 => b"222 0 <w-5> body\r\nb0-5\r\n.\r\n",
                                _ => b"222 0 <w-6> body\r\nb0-6\r\n.\r\n",
                            },
                            WindowPrimaryOutcome::Missing430 | WindowPrimaryOutcome::KnownMissing => {
                                b"430 No such article\r\n"
                            }
                            WindowPrimaryOutcome::CleanRefusal451 => {
                                b"451 Local error in processing\r\n"
                            }
                            WindowPrimaryOutcome::CleanRefusal500 => b"500 Temporary error\r\n",
                            WindowPrimaryOutcome::SessionFatal480 => {
                                b"480 Authentication required\r\n"
                            }
                            WindowPrimaryOutcome::SessionFatal502 => b"502 Access denied\r\n",
                        }
                    })
                    .await;

                    let b1_map = Arc::clone(&b1_outcomes);
                    let (p1, _b1_accepts, _b1_cmds) = spawn_window_script_server(move |msg_id| {
                        let idx = msg_id
                            .split('-')
                            .nth(1)
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(0);
                        match b1_map.get(idx).copied().unwrap_or(PeerOutcome::Missing430) {
                            PeerOutcome::Hit222 => match idx {
                                0 => b"222 0 <w-0> body\r\nb1-0\r\n.\r\n",
                                1 => b"222 0 <w-1> body\r\nb1-1\r\n.\r\n",
                                2 => b"222 0 <w-2> body\r\nb1-2\r\n.\r\n",
                                3 => b"222 0 <w-3> body\r\nb1-3\r\n.\r\n",
                                4 => b"222 0 <w-4> body\r\nb1-4\r\n.\r\n",
                                5 => b"222 0 <w-5> body\r\nb1-5\r\n.\r\n",
                                _ => b"222 0 <w-6> body\r\nb1-6\r\n.\r\n",
                            },
                            PeerOutcome::Missing430 => b"430 No such article\r\n",
                            PeerOutcome::Refusal451 => b"451 Peer refused\r\n",
                        }
                    })
                    .await;

                    let (p2, _b2_accepts, b2_cmds) = spawn_window_script_server(|_| {
                        b"222 0 <backup> body\r\nb2-backup\r\n.\r\n"
                    })
                    .await;

                    let cache = Arc::new(crate::cache::UnifiedCache::memory(
                        1_000_000,
                        Duration::from_secs(60),
                    ));
                    let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                        .max_connections(1)
                        .build()
                        .unwrap();
                    prov0.checkout_connection_guard().await.unwrap().release();
                    assert_eq!(b0_accepts.load(Ordering::SeqCst), 1);

                    let mut router = crate::router::BackendSelector::with_strategy(
                        crate::config::BackendSelectionStrategy::WeightedRoundRobin,
                    );
                    let b0_id = router.add_backend_with_slot(
                        crate::types::ServerName::try_new("t0-window".to_string()).unwrap(),
                        prov0.clone(),
                        0,
                        crate::cache::AvailabilitySlot::new(0).unwrap(),
                    );
                    let next_slot = if has_peer {
                        router.add_backend_with_slot(
                            crate::types::ServerName::try_new("t0-peer".to_string()).unwrap(),
                            DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                                .max_connections(1)
                                .build()
                                .unwrap(),
                            0,
                            crate::cache::AvailabilitySlot::new(1).unwrap(),
                        );
                        2
                    } else {
                        1
                    };
                    router.add_backend_with_slot(
                        crate::types::ServerName::try_new("t1-backup".to_string()).unwrap(),
                        DeadpoolConnectionProvider::builder("127.0.0.1", p2)
                            .max_connections(1)
                            .build()
                            .unwrap(),
                        1,
                        crate::cache::AvailabilitySlot::new(next_slot).unwrap(),
                    );
                    let router = Arc::new(router);

                    let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
                    for (idx, (primary, _)) in items.iter().enumerate() {
                        let msg_str = format!("<pw-{idx}-{seed}@example.com>");
                        if *primary == WindowPrimaryOutcome::KnownMissing {
                            cache
                                .record_availability_missing(
                                    crate::types::MessageId::new(msg_str.clone()).unwrap(),
                                    crate::cache::AvailabilitySlot::new(0).unwrap(),
                                )
                                .await;
                        }
                        let raw = format!("BODY {msg_str}\r\n");
                        batch.push_for_test(RequestContext::parse(raw.as_bytes()).unwrap());
                    }
                    cache.sync().await;

                    let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let client_stream =
                        tokio::net::TcpStream::connect(client_listener.local_addr().unwrap())
                            .await
                            .unwrap();
                    let (proxy_side, _) = client_listener.accept().await.unwrap();
                    let (_pr, pw) = proxy_side.into_split();
                    let (cr, _cw) = client_stream.into_split();
                    let mut client_writer = crate::session::ClientWriter::new(pw);

                    let session = crate::session::ClientSession::builder(
                        crate::types::ClientAddress::from(
                            "127.0.0.1:41020".parse::<std::net::SocketAddr>().unwrap(),
                        ),
                        crate::pool::BufferPool::new(
                            crate::types::BufferSize::try_new(8192).unwrap(),
                            8,
                        ),
                        Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
                        crate::metrics::MetricsCollector::new(next_slot + 1),
                    )
                    .with_cache(Arc::clone(&cache))
                    .build();

                    let target = super::super::SingleBackendArticleWindow {
                        backend_id: b0_id,
                        availability_slot: crate::cache::AvailabilitySlot::new(0).unwrap(),
                        provider: &prov0,
                    };
                    let mut state = super::super::PerCommandLoopState::new(
                        super::super::AuthenticationAccess::from_auth_enabled(false),
                    );
                    let mut backend_connection = super::super::BatchBackendConnection::default();
                    session
                        .forward_single_backend_article_window(
                            target,
                            super::super::PipelineCommandParams {
                                router: &router,
                                client_writer: &mut client_writer,
                                state: &mut state,
                                batch: &mut batch,
                                backend_connection: &mut backend_connection,
                            },
                        )
                        .await
                        .unwrap();
                    backend_connection.complete_success();
                    drop(client_writer);

                    let first_fatal_idx = items.iter().position(|(p, _)| p.is_session_fatal());
                    let mut reader = BufReader::new(cr);
                    let mut any_legit_tier1_escalation = false;

                    for (idx, &(primary, peer)) in items.iter().enumerate() {
                        let (code, body) = read_nntp_response(&mut reader).await;

                        assert!(
                            matches!(
                                code,
                                222 | 430 | crate::protocol::codes::INTERNAL_FAULT
                            ),
                            "item {idx} leaked unexpected status {code} (items={items:?}, has_peer={has_peer})"
                        );

                        let in_sequential_tail =
                            first_fatal_idx.is_some_and(|fatal_idx| idx > fatal_idx);

                        if !in_sequential_tail {
                            match primary {
                                WindowPrimaryOutcome::Hit222 => {
                                    assert_eq!(code, 222);
                                    assert_eq!(body, format!("b0-{idx}\r\n"));
                                }
                                WindowPrimaryOutcome::KnownMissing
                                | WindowPrimaryOutcome::Missing430 => {
                                    assert_eq!(code, 430);
                                }
                                _ if primary.is_refusal() => {
                                    if has_peer && peer == PeerOutcome::Hit222 {
                                        assert_eq!(code, 222);
                                        assert_eq!(body, format!("b1-{idx}\r\n"));
                                    } else {
                                        assert_eq!(
                                            code,
                                            crate::protocol::codes::INTERNAL_FAULT,
                                            "refusal without hitting peer must reply 503"
                                        );
                                    }
                                }
                                _ => unreachable!(),
                            }
                        } else {
                            let b0_is_missing = matches!(
                                primary,
                                WindowPrimaryOutcome::Missing430
                                    | WindowPrimaryOutcome::KnownMissing
                            );
                            let b0_is_hit = primary == WindowPrimaryOutcome::Hit222;
                            let b1_is_hit = has_peer && peer == PeerOutcome::Hit222;
                            let b1_is_missing = !has_peer || peer == PeerOutcome::Missing430;
                            if b0_is_hit || b1_is_hit {
                                assert_eq!(code, 222);
                            } else if b0_is_missing && b1_is_missing {
                                any_legit_tier1_escalation = true;
                                assert_eq!(code, 222);
                                assert_eq!(body, "b2-backup\r\n");
                            } else {
                                assert_eq!(code, crate::protocol::codes::INTERNAL_FAULT);
                            }
                        }
                    }

                    if !any_legit_tier1_escalation {
                        assert_eq!(
                            b2_cmds.load(Ordering::SeqCst),
                            0,
                            "tier-1 backup must never be contacted when tier 0 did not confirm all 430"
                        );
                    }

                    cache.sync().await;
                    let slot0_bit = crate::cache::AvailabilitySlot::new(0).unwrap().bit();
                    for (idx, &(primary, _)) in items.iter().enumerate() {
                        if primary.is_refusal() {
                            let msg_id = crate::types::MessageId::new(format!(
                                "<pw-{idx}-{seed}@example.com>"
                            ))
                            .unwrap();
                            let bits = cache
                                .get(&msg_id)
                                .await
                                .map_or(0usize, |e| e.availability().missing_bits());
                            assert_eq!(
                                bits & slot0_bit,
                                0,
                                "refusal {:?} at index {idx} must never record 430 bit on b0",
                                primary
                            );
                        }
                    }

                    prov0.checkout_connection_guard().await.unwrap().release();
                    if first_fatal_idx.is_none() {
                        assert_eq!(
                            b0_accepts.load(Ordering::SeqCst),
                            1,
                            "non-fatal window must reuse warmed b0 connection (items={items:?})"
                        );
                    } else {
                        assert!(
                            b0_accepts.load(Ordering::SeqCst) >= 2,
                            "session-fatal window must retire b0 connection (items={items:?})"
                        );
                    }
                });
            }
        }
    }

    #[tokio::test]
    async fn resolve_hybrid_extension_caps_probes_concurrently_with_bounded_wait() {
        let mut selector = crate::router::BackendSelector::new();
        // Saturate both single-connection pools so each checkout hits PROBE_POOL_WAIT (500ms).
        let mut held = Vec::new();
        for idx in 0..2 {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let (read_half, mut write_half) = stream.into_split();
                        let mut reader = BufReader::new(read_half);
                        if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                            return;
                        }
                        let mut line = Vec::new();
                        while let Ok(n) = reader.read_until(b'\n', &mut line).await {
                            if n == 0 {
                                break;
                            }
                            let reply = match RequestContext::parse(&line).map(|r| r.kind()) {
                                Some(crate::protocol::RequestKind::Compress) => {
                                    b"500 unsupported\r\n".as_slice()
                                }
                                Some(crate::protocol::RequestKind::Date) => {
                                    b"111 20260526120000\r\n".as_slice()
                                }
                                _ => b"200 OK\r\n".as_slice(),
                            };
                            if write_half.write_all(reply).await.is_err() {
                                break;
                            }
                            line.clear();
                        }
                    });
                }
            });
            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(1)
                .build()
                .unwrap();
            held.push(provider.checkout_connection_guard().await.unwrap());
            selector.add_backend(
                crate::types::ServerName::try_new(format!("b{idx}")).unwrap(),
                provider,
                0,
            );
        }
        let router = Arc::new(selector);
        let session = crate::session::ClientSession::builder(
            crate::types::ClientAddress::from(
                "127.0.0.1:12345".parse::<std::net::SocketAddr>().unwrap(),
            ),
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 1),
            Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
            crate::metrics::MetricsCollector::new(2),
        )
        .build();

        let started = tokio::time::Instant::now();
        let caps = session.resolve_hybrid_extension_caps(&router).await;
        let elapsed = started.elapsed();

        assert_eq!(caps, crate::session::backend::ExtensionCaps::NONE);
        assert!(
            elapsed < crate::constants::timeout::PROBE_POOL_WAIT + Duration::from_millis(400),
            "concurrent bounded hybrid CAPABILITIES probes must not serialize 10s waits, elapsed={elapsed:?}"
        );
        drop(held);
    }
}
