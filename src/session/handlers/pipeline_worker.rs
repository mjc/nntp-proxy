//! Sliding-window cross-client backend pipeline worker.
//!
//! Multiplexes non-pipelining client article lookups onto shared pooled backend
//! connections while keeping responses strictly zero-copy on the pass-through
//! hot path: borrowed slices from the backend's pooled read buffer are streamed
//! directly into each client's [`crate::session::ClientWriter`] via
//! [`crate::session::multiline_framing::BackendResponseExchange`].

use smallvec::SmallVec;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tracing::{debug, warn};

use crate::cache::UnifiedCache;
use crate::cache::ttl::CacheTier;
use crate::command::CommandHandler;
use crate::metrics::MetricsCollector;
use crate::pool::{BufferPool, ConnectionGuard, DeadpoolConnectionProvider};
use crate::protocol::RequestKind;
use crate::router::BackendSelector;
use crate::router::backend_queue::{BackendQueue, InFlightCounterGuard, QueuedPipelineRequest};
use crate::session::backend::BackendResponseExchange;
use crate::session::handlers::PassthroughTransferMode;
use crate::session::handlers::cache_operations::{CacheActionTarget, apply_article_cache_action};
use crate::session::handlers::record_backend_response_metrics;
#[cfg(target_os = "linux")]
use crate::session::multiline_framing::{
    SplicedBackendCursor, SplicedForwardError, SplicedForwardOutcome, SplicedForwardRequest,
    forward_spliced_with_policy,
};
use crate::session::multiline_framing::{
    StatusLineDeadline, TlsForwardError, TlsForwardOutcome, TlsForwardRequest,
    forward_tls_passthrough_response, take_queued_input_or_acquire_empty,
};
use crate::session::response_transfer::ResponseTransferError;
use crate::session::routing::{CacheAction, determine_cache_action_for_request};
use crate::stream::write_idle::PipelineWriter;
use crate::types::BackendId;

/// Shared dependencies for one backend's cross-client pipeline workers.
#[derive(Clone)]
pub(crate) struct PipelineWorkerContext {
    pub(crate) router: Arc<BackendSelector>,
    pub(crate) backend_id: BackendId,
    pub(crate) tier: CacheTier,
    pub(crate) queue: Arc<BackendQueue>,
    pub(crate) provider: DeadpoolConnectionProvider,
    pub(crate) metrics: MetricsCollector,
    pub(crate) buffer_pool: BufferPool,
    pub(crate) cache: Arc<UnifiedCache>,
}

struct WorkerSlotGuard {
    queue: Arc<BackendQueue>,
}

impl Drop for WorkerSlotGuard {
    fn drop(&mut self) {
        self.queue.release_worker_slot();
    }
}

struct InFlightPipelineRequest {
    queued: QueuedPipelineRequest,
    sent_wire_len: u64,
}

enum BurstDisposition {
    Continue,
    RetireAfterFront,
}

#[derive(Clone, Copy)]
enum PipelineWriteDeadline {
    Lookup(tokio::time::Instant),
    BackendRead(tokio::time::Instant),
}

impl PipelineWriteDeadline {
    const fn instant(self) -> tokio::time::Instant {
        match self {
            Self::Lookup(deadline) | Self::BackendRead(deadline) => deadline,
        }
    }
}

#[derive(Clone, Copy)]
enum WriteRequestsOutcome {
    Sent,
    Empty,
    Deadline,
    Failed,
}

#[derive(Clone, Copy)]
enum PipelineReadFailure {
    LookupDeadline,
    Backend(&'static str),
}

/// Spawn one lazy backend pipeline worker on the current Tokio runtime.
///
/// The caller must already have reserved a worker slot via
/// [`BackendQueue::try_enqueue`]. If no Tokio runtime is active, the reserved
/// slot is released immediately.
pub(crate) fn spawn_backend_pipeline_worker(ctx: PipelineWorkerContext) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        ctx.queue.release_worker_slot();
        return;
    };

    handle.spawn(backend_pipeline_worker(ctx));
}

struct WorkerScratch {
    in_flight: VecDeque<InFlightPipelineRequest>,
    write_buf: SmallVec<[u8; 512]>,
    transfer_mode: PassthroughTransferMode,
}

async fn backend_pipeline_worker(ctx: PipelineWorkerContext) {
    let _slot_guard = WorkerSlotGuard {
        queue: Arc::clone(&ctx.queue),
    };
    let max_batch_size = ctx.queue.max_batch_size();
    let mut scratch = WorkerScratch {
        in_flight: VecDeque::with_capacity(max_batch_size),
        write_buf: SmallVec::new(),
        transfer_mode: PassthroughTransferMode::default(),
    };

    debug!(
        backend = ctx.backend_id.as_index(),
        max_batch_size, "Started cross-client backend pipeline worker"
    );

    loop {
        let Some(first_req) = ctx.queue.pop_for_idle_worker().await else {
            break;
        };
        if !first_req.is_client_waiting() {
            continue;
        }

        let _busy_guard = ctx.queue.enter_busy();

        let slot_wait_deadline = first_req
            .lookup
            .deadline
            .min(tokio::time::Instant::now() + crate::constants::timeout::ARTICLE_POOL_WAIT);
        let conn = match ctx
            .provider
            .checkout_connection_guard_for_request_with_wait_deadline(
                &first_req.lookup.request,
                Some(slot_wait_deadline),
            )
            .await
        {
            Ok(idle_conn) => idle_conn.activate(),
            Err(error) => {
                use crate::connection_error::ConnectionError;
                let (record_failure, reason) = match &error {
                    ConnectionError::PoolExhausted { .. } => {
                        (false, "backend connection pool exhausted")
                    }
                    ConnectionError::PoolClosed { .. } => (false, "backend connection pool closed"),
                    ConnectionError::ConnectionLimitExceeded { .. } => {
                        (true, "backend connection limit exceeded")
                    }
                    ConnectionError::SetupTimeout { .. } => {
                        (true, "backend connection setup timed out")
                    }
                    ConnectionError::AuthenticationFailed { .. }
                    | ConnectionError::PasswordRequired { .. }
                    | ConnectionError::UnexpectedAuthResponse { .. } => {
                        (true, "backend authentication failed")
                    }
                    ConnectionError::ServiceUnavailable { .. } => {
                        (true, "backend service unavailable")
                    }
                    ConnectionError::SetupRejected { .. }
                    | ConnectionError::InvalidGreeting { .. } => {
                        (true, "backend connection setup rejected")
                    }
                    _ => (true, "backend connection acquisition failed"),
                };
                warn!(
                    backend = ctx.backend_id.as_index(),
                    error = %error,
                    "Backend pipeline worker failed to acquire pooled connection"
                );
                if record_failure {
                    ctx.metrics.record_connection_failure(ctx.backend_id);
                }
                first_req.fail_backend_retryable(0, reason);
                continue;
            }
        };

        let effective_max_window = if conn.is_borrowed_stateful() {
            1
        } else {
            max_batch_size
        };

        if let Some(mut clean_conn) =
            run_active_burst(&ctx, conn, first_req, effective_max_window, &mut scratch).await
        {
            if clean_conn.pending_bytes_len() > 0 || clean_conn.has_tls_buffered_plaintext() {
                warn!(
                    backend = ctx.backend_id.as_index(),
                    "Backend pipeline burst ended with trailing buffered bytes; retiring connection"
                );
                clean_conn.fail_client();
            } else {
                clean_conn.complete_success();
            }
        }
    }

    debug!(
        backend = ctx.backend_id.as_index(),
        "Stopped cross-client backend pipeline worker"
    );
}

struct ActiveBurstState<'a> {
    ctx: &'a PipelineWorkerContext,
    effective_max_window: usize,
    disposition: BurstDisposition,
    refill_until: tokio::time::Instant,
    in_flight: &'a mut VecDeque<InFlightPipelineRequest>,
    write_buf: &'a mut SmallVec<[u8; 512]>,
    transfer_mode: &'a mut PassthroughTransferMode,
    #[cfg(target_os = "linux")]
    splice_cursor: Option<SplicedBackendCursor>,
    in_flight_counter: InFlightCounterGuard<'a>,
    burst_pipelined_responses: u64,
    saw_multi_in_flight: bool,
    /// Timestamp of the last burst start or response completion on this
    /// connection, used to measure per-article marginal service time without
    /// counting upstream queue wait or earlier pipelined transfers.
    last_activity_at: std::time::Instant,
}

impl ActiveBurstState<'_> {
    fn record_batch_if_pipelined(&mut self) {
        if self.saw_multi_in_flight && self.burst_pipelined_responses > 1 {
            self.ctx
                .metrics
                .record_pipeline_batch(self.burst_pipelined_responses);
        }
        self.burst_pipelined_responses = 0;
        self.saw_multi_in_flight = false;
    }

    fn retire_for_client(&mut self, conn: ConnectionGuard) {
        conn.fail_client();
        self.interrupt_siblings();
    }

    fn interrupt_siblings(&mut self) {
        // Only the front request has lent its writer. The others can safely
        // retry on a fresh socket with their original deadlines.
        while let Some(item) = self.in_flight.pop_front() {
            if item.sent_wire_len > 0 {
                self.ctx.metrics.record_backend_transfer_bytes(
                    self.ctx.backend_id,
                    item.sent_wire_len,
                    0,
                );
            }
            self.in_flight_counter.resolve(1);
            item.queued.interrupt(
                item.sent_wire_len,
                crate::router::backend_queue::PipelineInterruption::OtherClient,
            );
        }
    }

    fn fail_before_response(
        &mut self,
        conn: ConnectionGuard,
        front: InFlightPipelineRequest,
        failure: PipelineReadFailure,
    ) {
        if front.sent_wire_len > 0 {
            self.ctx.metrics.record_backend_transfer_bytes(
                self.ctx.backend_id,
                front.sent_wire_len,
                0,
            );
        }
        self.in_flight_counter.resolve(1);
        match failure {
            PipelineReadFailure::LookupDeadline => {
                front.queued.fail_backend_retryable(
                    front.sent_wire_len,
                    "pipeline lookup expired while waiting to read",
                );
                self.retire_for_client(conn);
            }
            PipelineReadFailure::Backend(reason) => {
                conn.fail_backend();
                front
                    .queued
                    .fail_backend_retryable(front.sent_wire_len, reason);
            }
        }
    }

    fn fail_all_in_flight(&mut self, reason: &'static str) {
        while let Some(item) = self.in_flight.pop_front() {
            if item.sent_wire_len > 0 {
                self.ctx.metrics.record_backend_transfer_bytes(
                    self.ctx.backend_id,
                    item.sent_wire_len,
                    0,
                );
            }
            self.in_flight_counter.resolve(1);
            item.queued
                .fail_backend_retryable(item.sent_wire_len, reason);
        }
    }

    #[cfg(target_os = "linux")]
    fn release_empty_splice_cursor(&mut self) {
        if let Some(cursor) = self.splice_cursor.take() {
            cursor.release_or_drop(&self.ctx.buffer_pool);
        }
    }
}

#[cfg(target_os = "linux")]
const fn is_splice_article_or_body(kind: RequestKind) -> bool {
    kind as u8 == RequestKind::Article as u8 || kind as u8 == RequestKind::Body as u8
}

async fn run_active_burst(
    ctx: &PipelineWorkerContext,
    mut conn: ConnectionGuard,
    first_req: QueuedPipelineRequest,
    effective_max_window: usize,
    scratch: &mut WorkerScratch,
) -> Option<ConnectionGuard> {
    scratch.in_flight.clear();
    let mut state = ActiveBurstState {
        ctx,
        effective_max_window,
        disposition: BurstDisposition::Continue,
        refill_until: tokio::time::Instant::now(),
        in_flight: &mut scratch.in_flight,
        write_buf: &mut scratch.write_buf,
        transfer_mode: &mut scratch.transfer_mode,
        #[cfg(target_os = "linux")]
        splice_cursor: None,
        in_flight_counter: InFlightCounterGuard::new(&ctx.queue),
        burst_pipelined_responses: 0,
        saw_multi_in_flight: false,
        last_activity_at: std::time::Instant::now(),
    };

    match write_initial_requests(&mut state, &mut conn, first_req).await {
        WriteRequestsOutcome::Sent => {}
        WriteRequestsOutcome::Empty => {
            conn.release_idle();
            return None;
        }
        WriteRequestsOutcome::Deadline => {
            conn.fail_client();
            return None;
        }
        WriteRequestsOutcome::Failed => {
            state.fail_all_in_flight("backend pipeline initial write failed");
            return None;
        }
    }

    while let Some(mut front) = state.in_flight.pop_front() {
        if tokio::time::Instant::now() >= front.queued.lookup.deadline
            || !front.queued.claim_writer()
        {
            if front.sent_wire_len > 0 {
                state.ctx.metrics.record_backend_transfer_bytes(
                    state.ctx.backend_id,
                    front.sent_wire_len,
                    0,
                );
            }
            state.in_flight_counter.resolve(1);
            front
                .queued
                .fail_backend_retryable(front.sent_wire_len, "pipeline lookup expired");
            state.retire_for_client(conn);
            return None;
        }

        // Include upstream write stalls in the same grace period as the first read.
        state.refill_until = tokio::time::Instant::now() + PIPELINE_SILENCE_GRACE;
        // Refill at most one extra request per turn when all connections are busy
        // and level-balanced depth permits stacking onto this connection.
        let worker_in_flight = state.in_flight_counter.current();
        if worker_in_flight < state.effective_max_window
            && !ctx.queue.is_shutdown()
            && ctx.queue.can_busy_worker_pipeline(worker_in_flight)
            && let Some(extra) = ctx.queue.try_pop_for_busy_worker(worker_in_flight)
        {
            let refill = write_queued_request(
                &mut state,
                &mut conn,
                extra,
                PipelineWriteDeadline::Lookup(front.queued.lookup.deadline),
            )
            .await;
            if matches_write_failed(refill) {
                #[cfg(target_os = "linux")]
                state.release_empty_splice_cursor();
                if front.sent_wire_len > 0 {
                    state.ctx.metrics.record_backend_transfer_bytes(
                        state.ctx.backend_id,
                        front.sent_wire_len,
                        0,
                    );
                }
                state.in_flight_counter.resolve(1);
                front.queued.fail_backend_retryable(
                    front.sent_wire_len,
                    "backend pipeline refill write failed",
                );
                if matches!(refill, WriteRequestsOutcome::Deadline) {
                    state.retire_for_client(conn);
                } else {
                    state.fail_all_in_flight("backend pipeline refill write failed");
                }
                return None;
            }
        }

        let tls_passthrough_eligible = !ctx.cache.stores_payload_responses()
            && front.queued.is_client_waiting()
            && conn.get().as_tls_stream().is_some()
            && conn.pending_bytes_len() == 0
            && !conn.is_borrowed_stateful();

        #[cfg(target_os = "linux")]
        let next_conn = {
            let splice_eligible = *state.transfer_mode
                == PassthroughTransferMode::SpliceLargeBodies
                && !ctx.cache.stores_payload_responses()
                && front.queued.is_client_waiting()
                && is_splice_article_or_body(front.queued.lookup.request.kind())
                && conn.get().as_tcp_stream().is_some()
                && conn.pending_bytes_len() == 0;

            if splice_eligible {
                let maybe_cursor = state.splice_cursor.take().or_else(|| {
                    ctx.buffer_pool
                        .acquire_splice_pipe()
                        .map(SplicedBackendCursor::new)
                });
                if let Some(cursor) = maybe_cursor {
                    complete_spliced_in_flight_response(&mut state, conn, front, cursor).await
                } else {
                    complete_buffered_in_flight_response(&mut state, conn, front).await
                }
            } else {
                if let Some(cursor) = state.splice_cursor.take() {
                    if cursor.is_empty() {
                        cursor.release_or_drop(&ctx.buffer_pool);
                    } else if let Err(error) =
                        cursor.drain_into_pending(conn.stream_mut(), &ctx.buffer_pool)
                    {
                        debug!(
                            backend = ctx.backend_id.as_index(),
                            error = %error,
                            "Failed to drain splice cursor before buffered pipeline response"
                        );
                        conn.fail_client();
                        state.in_flight_counter.resolve(1);
                        front.queued.fail_backend_retryable(
                            front.sent_wire_len,
                            "backend splice cursor drain failed",
                        );
                        state.fail_all_in_flight("backend splice cursor drain failed");
                        return None;
                    }
                }
                if tls_passthrough_eligible {
                    complete_tls_in_flight_response(&mut state, conn, front).await
                } else {
                    complete_buffered_in_flight_response(&mut state, conn, front).await
                }
            }
        };

        #[cfg(not(target_os = "linux"))]
        let next_conn = if tls_passthrough_eligible {
            complete_tls_in_flight_response(&mut state, conn, front).await
        } else {
            complete_buffered_in_flight_response(&mut state, conn, front).await
        };

        conn = match next_conn {
            Some(next_conn) => next_conn,
            None => {
                #[cfg(target_os = "linux")]
                state.release_empty_splice_cursor();
                state.fail_all_in_flight("backend connection lost mid-pipeline");
                return None;
            }
        };

        if let BurstDisposition::RetireAfterFront = state.disposition {
            // Replies for the interrupted commands can still arrive. They must
            // never be delivered to a new client or returned to the pool.
            #[cfg(target_os = "linux")]
            state.release_empty_splice_cursor();
            conn.fail_client();
            state.record_batch_if_pipelined();
            return None;
        }

        // If this burst drained its in-flight window and more work is already queued,
        // keep using this warm connection without a deadpool round-trip.
        if state.in_flight.is_empty()
            && !conn.is_borrowed_stateful()
            && !ctx.queue.is_shutdown()
            && let Some(next_req) = pop_next_live_request(&ctx.queue)
        {
            state.record_batch_if_pipelined();
            match write_initial_requests(&mut state, &mut conn, next_req).await {
                WriteRequestsOutcome::Sent | WriteRequestsOutcome::Empty => {}
                WriteRequestsOutcome::Deadline => {
                    #[cfg(target_os = "linux")]
                    state.release_empty_splice_cursor();
                    conn.fail_client();
                    return None;
                }
                WriteRequestsOutcome::Failed => {
                    #[cfg(target_os = "linux")]
                    state.release_empty_splice_cursor();
                    state.fail_all_in_flight("backend pipeline continuation write failed");
                    return None;
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    if let Some(cursor) = state.splice_cursor.take() {
        if cursor.is_empty() {
            cursor.release_or_drop(&ctx.buffer_pool);
        } else {
            warn!(
                backend = ctx.backend_id.as_index(),
                "Backend pipeline burst ended with trailing splice cursor bytes; retiring connection"
            );
            drop(cursor);
            conn.fail_client();
            state.record_batch_if_pipelined();
            return None;
        }
    }

    state.record_batch_if_pipelined();
    Some(conn)
}

async fn complete_buffered_in_flight_response(
    state: &mut ActiveBurstState<'_>,
    mut conn: ConnectionGuard,
    front: InFlightPipelineRequest,
) -> Option<ConnectionGuard> {
    let mut status_deadline =
        StatusLineDeadline::from_now_within(Some(front.queued.lookup.deadline));
    let mut buffer = take_queued_input_or_acquire_empty(conn.stream_mut(), &state.ctx.buffer_pool);
    if buffer.initialized() == 0
        && let Err(failure) = wait_for_pipeline_input(
            state,
            &mut conn,
            &mut status_deadline,
            PipelineInput::Buffered(&mut buffer),
        )
        .await
    {
        state.fail_before_response(conn, front, failure);
        return None;
    }

    let exchange = match BackendResponseExchange::read_with_status_deadline(
        conn,
        &front.queued.lookup.request,
        buffer,
        &state.ctx.buffer_pool,
        state.ctx.backend_id,
        &mut status_deadline,
    )
    .await
    {
        Ok(exchange) => exchange,
        Err(error) => {
            debug!(
                backend = state.ctx.backend_id.as_index(),
                error = %error,
                "Backend pipeline response framing failed"
            );
            state.in_flight_counter.resolve(1);
            front
                .queued
                .fail_backend_retryable(front.sent_wire_len, "backend pipeline read failed");
            return None;
        }
    };

    complete_in_flight_response(state, front, exchange).await
}

/// Keep a silent front lookup on its original budget, but give other clients
/// time to retry elsewhere. This only covers silence before the first read,
/// never a body in progress or a slow downstream write.
const PIPELINE_SILENCE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

enum PipelineInput<'a> {
    Buffered(&'a mut crate::pool::PooledBuffer),
    Passthrough,
}

impl PipelineInput<'_> {
    async fn wait(&mut self, conn: &mut ConnectionGuard) -> Result<(), PipelineReadFailure> {
        match self {
            Self::Buffered(buffer) => match buffer.read_from(conn.stream_mut()).await {
                Ok(0) => Err(PipelineReadFailure::Backend(
                    "backend closed connection unexpectedly",
                )),
                Ok(_) => Ok(()),
                Err(_) => Err(PipelineReadFailure::Backend("backend read error")),
            },
            Self::Passthrough if conn.has_tls_buffered_plaintext() => Ok(()),
            // Readiness can still be set from the preceding reply. Confirm that
            // input is present without consuming bytes needed by TLS or splice.
            Self::Passthrough => conn
                .get()
                .underlying_tcp_stream()
                .peek(&mut [0; 1])
                .await
                .map(|_| ())
                .map_err(|_| PipelineReadFailure::Backend("backend read readiness failed")),
        }
    }
}

async fn wait_for_pipeline_input(
    state: &mut ActiveBurstState<'_>,
    conn: &mut ConnectionGuard,
    status_deadline: &mut StatusLineDeadline,
    mut input: PipelineInput<'_>,
) -> Result<(), PipelineReadFailure> {
    let deadline = status_deadline.resolve();
    let refill_until = deadline.min(state.refill_until);
    while matches!(state.disposition, BurstDisposition::Continue) {
        let depth = state.in_flight_counter.current();
        let can_refill = tokio::time::Instant::now() < refill_until
            && depth < state.effective_max_window
            && !state.ctx.queue.is_shutdown()
            && state.ctx.queue.can_accept_depth(depth);
        let notified = state.ctx.queue.pipeline_notified();
        tokio::pin!(notified);
        if can_refill {
            notified.as_mut().enable();
            if let Some(extra) = state.ctx.queue.try_pop_for_busy_worker(depth) {
                match write_queued_request(
                    state,
                    conn,
                    extra,
                    status_line_write_deadline(status_deadline),
                )
                .await
                {
                    WriteRequestsOutcome::Sent | WriteRequestsOutcome::Empty => {}
                    WriteRequestsOutcome::Deadline => {
                        return Err(PipelineReadFailure::LookupDeadline);
                    }
                    WriteRequestsOutcome::Failed => {
                        return Err(PipelineReadFailure::Backend(
                            "backend pipeline refill write failed",
                        ));
                    }
                }
                continue;
            }
        }

        // Keep the same cutoff across queue notifications and refills, including
        // when the last refill filled the window and notifications are disabled.
        if !can_refill && state.in_flight.is_empty() {
            break;
        }
        tokio::select! {
            biased;
            result = input.wait(conn) => return result,
            () = tokio::time::sleep_until(refill_until) => {
                if refill_until < deadline && !state.in_flight.is_empty() {
                    state.interrupt_siblings();
                    state.disposition = BurstDisposition::RetireAfterFront;
                }
                break;
            }
            () = notified, if can_refill => {}
        }
    }
    // Drop the queue notification before waiting exclusively for the front.
    if let Ok(result) = tokio::time::timeout_at(deadline, input.wait(conn)).await {
        return result;
    }
    if status_deadline.is_limited_by_outer_deadline() {
        Err(PipelineReadFailure::LookupDeadline)
    } else {
        Err(PipelineReadFailure::Backend(
            "backend timed out waiting for status line",
        ))
    }
}

async fn wait_readable_or_refill_tcp(
    state: &mut ActiveBurstState<'_>,
    conn: &mut ConnectionGuard,
    status_deadline: &mut StatusLineDeadline,
) -> Result<(), PipelineReadFailure> {
    if conn.has_tls_buffered_plaintext() || state.effective_max_window == 1 {
        return Ok(());
    }
    wait_for_pipeline_input(state, conn, status_deadline, PipelineInput::Passthrough).await
}

fn finalize_passthrough_forwarded_response(
    state: &mut ActiveBurstState<'_>,
    front: InFlightPipelineRequest,
    status_code: crate::protocol::StatusCode,
    bytes_received: crate::session::response_transfer::BackendBytesRead,
    bytes_written: crate::session::response_transfer::ClientBytesWritten,
) {
    let article_request = CommandHandler::article_lookup_request(&front.queued.lookup.request);
    let cache_action = determine_cache_action_for_request(
        article_request,
        status_code,
        state.ctx.cache.payload_policy(),
    );
    apply_article_cache_action(
        CacheActionTarget {
            cache: &state.ctx.cache,
            backend_id: state.ctx.backend_id,
            tier: state.ctx.tier,
        },
        cache_action,
        &front.queued.lookup.request,
        article_request,
        status_code,
        None,
    );
    finish_delivered_response(state, front, status_code, bytes_received, bytes_written);
}

async fn complete_tls_in_flight_response(
    state: &mut ActiveBurstState<'_>,
    mut conn: ConnectionGuard,
    mut front: InFlightPipelineRequest,
) -> Option<ConnectionGuard> {
    let mut status_deadline =
        StatusLineDeadline::from_now_within(Some(front.queued.lookup.deadline));
    if let Err(failure) = wait_readable_or_refill_tcp(state, &mut conn, &mut status_deadline).await
    {
        state.fail_before_response(conn, front, failure);
        return None;
    }

    let backend_id = state.ctx.backend_id;
    let mut writer = PipelineWriter::new(front.queued.client_writer.get_mut());
    let outcome = forward_tls_passthrough_response(TlsForwardRequest {
        conn,
        writer: &mut writer,
        request: &front.queued.lookup.request,
        pool: &state.ctx.buffer_pool,
        backend_id,
        sample_timing: false,
        status_deadline,
    })
    .await;

    match outcome {
        Ok(TlsForwardOutcome::Forwarded {
            conn: next_conn,
            status_code,
            bytes_written,
            ..
        }) => {
            if let Err(io_err) = writer.flush().await {
                state.ctx.metrics.record_backend_transfer_bytes(
                    backend_id,
                    front.sent_wire_len,
                    bytes_written,
                );
                state.in_flight_counter.resolve(1);
                state.ctx.metrics.record_pipeline_complete();
                state.burst_pipelined_responses += 1;
                front.queued.complete_transfer_error(
                    ResponseTransferError::from_client_write(io_err),
                    front.sent_wire_len,
                    crate::session::response_transfer::ClientBytesWritten::new(bytes_written),
                );
                return retire_if_session_fatal(next_conn, status_code);
            }
            finalize_passthrough_forwarded_response(
                state,
                front,
                status_code,
                crate::session::response_transfer::BackendBytesRead::new(bytes_written),
                crate::session::response_transfer::ClientBytesWritten::new(bytes_written),
            );
            retire_if_session_fatal(next_conn, status_code)
        }
        Ok(TlsForwardOutcome::ArticleNotFound {
            conn: next_conn,
            status_code,
            bytes_read,
        }) => {
            state.last_activity_at = std::time::Instant::now();
            state.ctx.metrics.record_backend_transfer_bytes(
                backend_id,
                front.sent_wire_len,
                bytes_read,
            );
            record_pipeline_article_not_found(state.ctx, &front.queued.lookup.request).await;
            state.in_flight_counter.resolve(1);
            state.ctx.metrics.record_pipeline_complete();
            state.burst_pipelined_responses += 1;
            front
                .queued
                .complete_article_not_found(status_code, front.sent_wire_len);
            next_conn.and_then(|conn| retire_if_session_fatal(conn, status_code))
        }
        Ok(TlsForwardOutcome::FallbackExchange(exchange)) => {
            complete_in_flight_response(state, front, exchange).await
        }
        Err(err) => match *err {
            TlsForwardError::BeforeClientDelivery {
                conn,
                error,
                progress,
            } => {
                debug!(
                    backend = backend_id.as_index(),
                    error = %error,
                    "Backend pipeline TLS passthrough failed before client delivery"
                );
                state.ctx.metrics.record_backend_transfer_bytes(
                    backend_id,
                    front.sent_wire_len,
                    progress.backend_bytes_read.as_u64(),
                );
                if let Some(conn) = conn {
                    conn.fail_backend();
                }
                state.in_flight_counter.resolve(1);
                front.queued.fail_backend_retryable(
                    front.sent_wire_len,
                    "backend pipeline TLS read failed",
                );
                None
            }
            TlsForwardError::AfterClientDelivery {
                conn,
                error,
                progress,
            } => {
                state.ctx.metrics.record_backend_transfer_bytes(
                    backend_id,
                    front.sent_wire_len,
                    progress.backend_bytes_read.as_u64(),
                );
                let is_client_error = error.is_client_write_error();
                let keep_conn = match &error {
                    ResponseTransferError::ClientDisconnect(_)
                    | ResponseTransferError::ClientWrite(_) => conn.response_is_complete(),
                    ResponseTransferError::ClientWriteUnpreserved(_)
                    | ResponseTransferError::DeliveredPrefix(_)
                    | ResponseTransferError::BackendEof { .. }
                    | ResponseTransferError::LocalPipe(_)
                    | ResponseTransferError::Io(_) => false,
                };
                state.in_flight_counter.resolve(1);
                front.queued.complete_transfer_error(
                    error,
                    front.sent_wire_len,
                    progress.client_bytes_written,
                );
                if keep_conn {
                    state.ctx.metrics.record_pipeline_complete();
                    state.burst_pipelined_responses += 1;
                    return Some(conn);
                }
                if is_client_error {
                    state.retire_for_client(conn);
                } else {
                    conn.fail_backend();
                }
                None
            }
        },
    }
}

#[cfg(target_os = "linux")]
async fn complete_spliced_in_flight_response(
    state: &mut ActiveBurstState<'_>,
    mut conn: ConnectionGuard,
    front: InFlightPipelineRequest,
    cursor: SplicedBackendCursor,
) -> Option<ConnectionGuard> {
    let mut status_deadline =
        StatusLineDeadline::from_now_within(Some(front.queued.lookup.deadline));
    if cursor.is_empty()
        && let Err(failure) =
            wait_readable_or_refill_tcp(state, &mut conn, &mut status_deadline).await
    {
        cursor.release_or_drop(&state.ctx.buffer_pool);
        state.fail_before_response(conn, front, failure);
        return None;
    }

    let backend_id = state.ctx.backend_id;
    let outcome = forward_spliced_with_policy(
        SplicedForwardRequest {
            conn,
            client_tcp: front.queued.client_writer.as_tcp_stream(),
            request: &front.queued.lookup.request,
            pool: &state.ctx.buffer_pool,
            backend_id,
            cursor,
            sample_timing: false,
            status_deadline,
        },
        crate::stream::write_idle::WritePolicy::Pipeline,
    )
    .await;

    match outcome {
        Ok(SplicedForwardOutcome::Forwarded {
            conn: next_conn,
            cursor,
            status_code,
            bytes_written,
            bytes_received,
            ..
        }) => {
            state.splice_cursor = Some(cursor);
            finalize_passthrough_forwarded_response(
                state,
                front,
                status_code,
                bytes_received,
                bytes_written,
            );
            if status_code.is_session_fatal() {
                state.release_empty_splice_cursor();
                next_conn.fail_backend();
                return None;
            }
            Some(next_conn)
        }
        Ok(SplicedForwardOutcome::FallbackExchange(exchange)) => {
            complete_in_flight_response(state, front, exchange).await
        }
        Err(err) => match *err {
            SplicedForwardError::BeforeClientDelivery {
                conn,
                error,
                progress,
            } => {
                debug!(
                    backend = backend_id.as_index(),
                    error = %error,
                    "Backend pipeline spliced forward failed before client delivery"
                );
                state.ctx.metrics.record_backend_transfer_bytes(
                    backend_id,
                    front.sent_wire_len,
                    progress.backend_bytes_read.as_u64(),
                );
                if let Some(conn) = conn {
                    conn.fail_backend();
                }
                state.in_flight_counter.resolve(1);
                front.queued.fail_backend_retryable(
                    front.sent_wire_len,
                    "backend pipeline spliced read failed",
                );
                None
            }
            SplicedForwardError::AfterClientDelivery {
                conn,
                error,
                progress,
            } => {
                state.ctx.metrics.record_backend_transfer_bytes(
                    backend_id,
                    front.sent_wire_len,
                    progress.backend_bytes_read.as_u64(),
                );
                if error.is_client_write_error() || error.is_local_pipe_error() {
                    state.retire_for_client(conn);
                } else {
                    conn.fail_backend();
                }
                state.in_flight_counter.resolve(1);
                front.queued.complete_transfer_error(
                    error,
                    front.sent_wire_len,
                    progress.client_bytes_written,
                );
                None
            }
        },
    }
}

fn matches_write_failed(outcome: WriteRequestsOutcome) -> bool {
    match outcome {
        WriteRequestsOutcome::Sent | WriteRequestsOutcome::Empty => false,
        WriteRequestsOutcome::Deadline | WriteRequestsOutcome::Failed => true,
    }
}

fn status_line_write_deadline(status_deadline: &mut StatusLineDeadline) -> PipelineWriteDeadline {
    let deadline = status_deadline.resolve();
    if status_deadline.is_limited_by_outer_deadline() {
        PipelineWriteDeadline::Lookup(deadline)
    } else {
        PipelineWriteDeadline::BackendRead(deadline)
    }
}

fn pop_next_live_request(queue: &BackendQueue) -> Option<QueuedPipelineRequest> {
    while let Some(req) = queue.try_pop() {
        if req.is_client_waiting() {
            return Some(req);
        }
    }
    None
}

async fn write_initial_requests(
    state: &mut ActiveBurstState<'_>,
    conn: &mut ConnectionGuard,
    first_req: QueuedPipelineRequest,
) -> WriteRequestsOutcome {
    state.last_activity_at = std::time::Instant::now();
    let mut pending_batch: SmallVec<[QueuedPipelineRequest; 2]> = SmallVec::new();
    pending_batch.push(first_req);

    if state.effective_max_window > 1
        && !state.ctx.queue.is_shutdown()
        && state.ctx.queue.can_busy_worker_pipeline(1)
        && let Some(extra) = state.ctx.queue.try_pop_for_busy_worker(1)
        && extra.is_client_waiting()
    {
        pending_batch.push(extra);
    }

    write_coalesced_requests(state, conn, &mut pending_batch, None).await
}

async fn write_queued_request(
    state: &mut ActiveBurstState<'_>,
    conn: &mut ConnectionGuard,
    req: QueuedPipelineRequest,
    deadline: PipelineWriteDeadline,
) -> WriteRequestsOutcome {
    if !req.is_client_waiting() {
        return WriteRequestsOutcome::Sent;
    }
    let mut single: SmallVec<[QueuedPipelineRequest; 2]> = SmallVec::new();
    single.push(req);
    let capped = state.refill_until < deadline.instant();
    let limit = if capped {
        PipelineWriteDeadline::Lookup(state.refill_until)
    } else {
        deadline
    };
    let result = write_coalesced_requests(state, conn, &mut single, Some(limit)).await;
    if capped && matches!(result, WriteRequestsOutcome::Deadline) {
        // The refill may be partially written. The front can still receive its
        // reply, but no further commands may be written on this socket.
        state.interrupt_siblings();
        state.disposition = BurstDisposition::RetireAfterFront;
        return WriteRequestsOutcome::Empty;
    }
    result
}

async fn write_coalesced_requests(
    state: &mut ActiveBurstState<'_>,
    conn: &mut ConnectionGuard,
    requests: &mut SmallVec<[QueuedPipelineRequest; 2]>,
    deadline: Option<PipelineWriteDeadline>,
) -> WriteRequestsOutcome {
    for index in (0..requests.len()).rev() {
        if tokio::time::Instant::now() >= requests[index].lookup.deadline
            || !requests[index].is_client_waiting()
        {
            requests
                .remove(index)
                .fail_backend_retryable(0, "pipeline lookup expired before send");
        }
    }
    if requests.is_empty() {
        return WriteRequestsOutcome::Empty;
    }

    let deadline = deadline.unwrap_or_else(|| {
        PipelineWriteDeadline::Lookup(
            requests
                .iter()
                .map(|request| request.lookup.deadline)
                .min()
                .expect("non-empty pipeline batch has a deadline"),
        )
    });
    let deadline_at = deadline.instant();

    state.write_buf.clear();
    let mut sent_count = 0usize;
    for req in requests.iter() {
        let wire_len = req.lookup.request.request_wire_len().get();
        let start = state.write_buf.len();
        state.write_buf.resize(start + wire_len, 0);
        let written = req
            .lookup
            .request
            .write_wire_into(&mut state.write_buf[start..]);
        state.write_buf.truncate(start + written);
        sent_count += 1;
    }

    // A refill shares the front request's status budget. A partial upstream
    // write makes the connection unusable, just like any other write error.
    let write_result = tokio::time::timeout_at(deadline_at, async {
        match crate::session::response_transfer::write_all_counting(
            conn.stream_mut(),
            state.write_buf.as_slice(),
        )
        .await
        {
            Ok(written) => match conn.stream_mut().flush().await {
                Ok(()) => Ok(written),
                Err(err) => Err((written, err)),
            },
            Err(err) => Err(err),
        }
    })
    .await
    .unwrap_or_else(|_| Err((0, std::io::ErrorKind::TimedOut.into())));

    if let Err((written, error)) = write_result {
        if written > 0 {
            state.ctx.metrics.record_backend_transfer_bytes(
                state.ctx.backend_id,
                written as u64,
                0,
            );
        }
        debug!(
            backend = state.ctx.backend_id.as_index(),
            count = sent_count,
            error = %error,
            "Backend pipeline upstream write failed"
        );
        let deadline_elapsed = tokio::time::Instant::now() >= deadline_at;
        let lookup_expired =
            deadline_elapsed && matches!(deadline, PipelineWriteDeadline::Lookup(_));
        for req in requests.drain(..) {
            if lookup_expired {
                req.interrupt(
                    0,
                    crate::router::backend_queue::PipelineInterruption::OtherClient,
                );
            } else {
                req.fail_backend_retryable(0, "backend pipeline write failed");
            }
        }
        return if lookup_expired {
            WriteRequestsOutcome::Deadline
        } else {
            WriteRequestsOutcome::Failed
        };
    }

    state
        .ctx
        .metrics
        .record_commands(state.ctx.backend_id, sent_count as u64);
    state.in_flight_counter.add(sent_count);

    for req in requests.drain(..) {
        let sent_wire_len = req.lookup.request.request_wire_len().as_u64();
        state.in_flight.push_back(InFlightPipelineRequest {
            queued: req,
            sent_wire_len,
        });
    }

    if state.in_flight_counter.current() > 1 {
        state.saw_multi_in_flight = true;
    }

    WriteRequestsOutcome::Sent
}

async fn complete_in_flight_response(
    state: &mut ActiveBurstState<'_>,
    mut front: InFlightPipelineRequest,
    mut exchange: BackendResponseExchange<'_>,
) -> Option<ConnectionGuard> {
    let backend_id = state.ctx.backend_id;
    let Some(status_code) = exchange.status_code() else {
        state.ctx.metrics.record_backend_transfer_bytes(
            backend_id,
            front.sent_wire_len,
            exchange.received_len() as u64,
        );
        exchange.log_warnings(front.queued.client_addr);
        exchange.fail_backend();
        state.in_flight_counter.resolve(1);
        front
            .queued
            .fail_backend_retryable(front.sent_wire_len, "backend returned invalid response");
        return None;
    };

    // If the client disconnected while its command was already in flight, drain
    // the response off the backend stream so subsequent pipelined requests stay aligned.
    if !front.queued.is_client_waiting() {
        let initial_bytes = exchange.received_len() as u64;
        let Ok(receiving) = exchange.receiving() else {
            state.ctx.metrics.record_backend_transfer_bytes(
                backend_id,
                front.sent_wire_len,
                initial_bytes,
            );
            state.in_flight_counter.resolve(1);
            return None;
        };
        let Ok(reply_bytes) = receiving.observe().await else {
            state.ctx.metrics.record_backend_transfer_bytes(
                backend_id,
                front.sent_wire_len,
                initial_bytes,
            );
            state.in_flight_counter.resolve(1);
            return None;
        };
        let next_conn = exchange.into_connection();
        state.last_activity_at = std::time::Instant::now();
        record_backend_response_metrics(
            &state.ctx.metrics,
            backend_id,
            &front.queued.lookup.request,
            status_code,
            front.sent_wire_len,
            reply_bytes,
        );
        if status_code.as_u16() == crate::protocol::codes::NO_SUCH_ARTICLE_ID {
            record_pipeline_article_not_found(state.ctx, &front.queued.lookup.request).await;
        }
        state.in_flight_counter.resolve(1);
        state.ctx.metrics.record_pipeline_complete();
        state.burst_pipelined_responses += 1;
        return retire_if_session_fatal(next_conn, status_code);
    }

    // Authoritative 430: consume from backend without writing to client_writer so
    // the client session's retry loop can try the next backend or lower tier.
    if status_code.as_u16() == crate::protocol::codes::NO_SUCH_ARTICLE_ID {
        let initial_bytes = exchange.received_len() as u64;
        let Ok(receiving) = exchange.receiving() else {
            state.ctx.metrics.record_backend_transfer_bytes(
                backend_id,
                front.sent_wire_len,
                initial_bytes,
            );
            state.in_flight_counter.resolve(1);
            front
                .queued
                .fail_backend_retryable(front.sent_wire_len, "backend 430 receive failed");
            return None;
        };
        let Ok(reply_bytes) = receiving.observe().await else {
            state.ctx.metrics.record_backend_transfer_bytes(
                backend_id,
                front.sent_wire_len,
                initial_bytes,
            );
            state.in_flight_counter.resolve(1);
            front
                .queued
                .fail_backend_retryable(front.sent_wire_len, "backend 430 observe failed");
            return None;
        };
        let next_conn = exchange.into_connection();
        state.last_activity_at = std::time::Instant::now();
        state.ctx.metrics.record_backend_transfer_bytes(
            backend_id,
            front.sent_wire_len,
            reply_bytes,
        );
        record_pipeline_article_not_found(state.ctx, &front.queued.lookup.request).await;
        state.in_flight_counter.resolve(1);
        state.ctx.metrics.record_pipeline_complete();
        state.burst_pipelined_responses += 1;
        front
            .queued
            .complete_article_not_found(status_code, front.sent_wire_len);
        return retire_if_session_fatal(next_conn, status_code);
    }

    let article_request = CommandHandler::article_lookup_request(&front.queued.lookup.request);

    // Well-formed non-430 4xx/5xx refusal on a message-ID lookup: consume from
    // backend without writing to client_writer so the client session suppresses
    // only this backend and fails over within the tier (or replies 503).
    if article_request.is_some() && status_code.is_lookup_refusal() {
        let initial_bytes = exchange.received_len() as u64;
        let Ok(receiving) = exchange.receiving() else {
            state.ctx.metrics.record_backend_transfer_bytes(
                backend_id,
                front.sent_wire_len,
                initial_bytes,
            );
            state.in_flight_counter.resolve(1);
            front.queued.fail_backend_retryable(
                front.sent_wire_len,
                "backend lookup refusal receive failed",
            );
            return None;
        };
        let Ok(received_len) = receiving.observe().await else {
            state.ctx.metrics.record_backend_transfer_bytes(
                backend_id,
                front.sent_wire_len,
                initial_bytes,
            );
            exchange.into_connection_after_failure().fail_backend();
            state.in_flight_counter.resolve(1);
            front.queued.fail_backend_retryable(
                front.sent_wire_len,
                "backend lookup refusal observe failed",
            );
            return None;
        };
        let mut next_conn = exchange.into_connection();
        state.last_activity_at = std::time::Instant::now();
        record_backend_response_metrics(
            &state.ctx.metrics,
            backend_id,
            &front.queued.lookup.request,
            status_code,
            front.sent_wire_len,
            received_len,
        );
        state.in_flight_counter.resolve(1);
        state.ctx.metrics.record_pipeline_complete();
        state.burst_pipelined_responses += 1;
        front
            .queued
            .complete_lookup_refused(status_code, front.sent_wire_len);
        if status_code.is_session_fatal() {
            next_conn.fail_backend();
            return None;
        }
        if state.in_flight.is_empty()
            && (next_conn.has_pending_bytes() || next_conn.has_tls_buffered_plaintext())
        {
            next_conn.fail_client();
            return None;
        }
        return Some(next_conn);
    }

    let cache_action = determine_cache_action_for_request(
        article_request,
        status_code,
        state.ctx.cache.payload_policy(),
    );
    let retain_for_cache = cache_action == CacheAction::CaptureArticle;

    let Ok(receiving) = exchange.receiving() else {
        state.in_flight_counter.resolve(1);
        front
            .queued
            .fail_backend_retryable(front.sent_wire_len, "backend receive state error");
        return None;
    };

    let mut writer = PipelineWriter::new(front.queued.client_writer.get_mut());
    let mut progress = crate::session::response_transfer::TransferProgress::default();
    let write_outcome = if retain_for_cache {
        let mut captured = crate::pool::ChunkedResponse::default();
        receiving
            .capture_and_write_with_progress(&mut writer, &mut captured, &mut progress)
            .await
    } else {
        receiving
            .write_with_progress(&mut writer, &mut progress)
            .await
            .map(|bytes| (bytes, None))
    };

    let (bytes_written, captured) = match write_outcome {
        Ok(result) => result,
        Err(transfer_err) => {
            state.ctx.metrics.record_backend_transfer_bytes(
                backend_id,
                front.sent_wire_len,
                progress.backend_bytes_read.as_u64(),
            );
            let conn_after = exchange.into_connection_after_failure();
            let (keep_conn, is_client_error) = match &transfer_err {
                ResponseTransferError::ClientDisconnect(_)
                | ResponseTransferError::ClientWrite(_) => {
                    (conn_after.response_is_complete(), true)
                }
                ResponseTransferError::ClientWriteUnpreserved(_) => (false, true),
                _ => (false, false),
            };
            state.in_flight_counter.resolve(1);
            front.queued.complete_transfer_error(
                transfer_err,
                front.sent_wire_len,
                progress.client_bytes_written,
            );
            if keep_conn {
                state.ctx.metrics.record_pipeline_complete();
                state.burst_pipelined_responses += 1;
                return retire_if_session_fatal(conn_after, status_code);
            }
            if is_client_error {
                state.retire_for_client(conn_after);
            } else {
                conn_after.fail_backend();
            }
            return None;
        }
    };

    // Backend response is completely framed and consumed; the backend connection
    // remains clean even if flushing the client socket fails below.
    let next_conn = exchange.into_connection();

    apply_article_cache_action(
        CacheActionTarget {
            cache: &state.ctx.cache,
            backend_id,
            tier: state.ctx.tier,
        },
        cache_action,
        &front.queued.lookup.request,
        article_request,
        status_code,
        captured,
    );

    if let Err(io_err) = writer.flush().await {
        state.ctx.metrics.record_backend_transfer_bytes(
            backend_id,
            front.sent_wire_len,
            progress.backend_bytes_read.as_u64().max(bytes_written),
        );
        state.in_flight_counter.resolve(1);
        state.ctx.metrics.record_pipeline_complete();
        state.burst_pipelined_responses += 1;
        front.queued.complete_transfer_error(
            ResponseTransferError::from_client_write(io_err),
            front.sent_wire_len,
            crate::session::response_transfer::ClientBytesWritten::new(bytes_written),
        );
        return retire_if_session_fatal(next_conn, status_code);
    }

    finish_delivered_response(
        state,
        front,
        status_code,
        progress
            .backend_bytes_read
            .max(crate::session::response_transfer::BackendBytesRead::new(
                bytes_written,
            )),
        crate::session::response_transfer::ClientBytesWritten::new(bytes_written),
    );
    retire_if_session_fatal(next_conn, status_code)
}

async fn record_pipeline_article_not_found(
    ctx: &PipelineWorkerContext,
    request: &crate::protocol::RequestContext,
) {
    if let Some(article_request) = CommandHandler::article_lookup_request(request)
        && let Some(slot) = ctx.router.availability_slot(ctx.backend_id)
    {
        ctx.cache
            .record_availability_missing(article_request.message_id(), slot)
            .await;
    }
}

#[inline]
fn retire_if_session_fatal(
    conn: ConnectionGuard,
    status_code: crate::protocol::StatusCode,
) -> Option<ConnectionGuard> {
    if status_code.is_session_fatal() {
        conn.fail_backend();
        None
    } else {
        Some(conn)
    }
}

fn finish_delivered_response(
    state: &mut ActiveBurstState<'_>,
    front: InFlightPipelineRequest,
    status_code: crate::protocol::StatusCode,
    bytes_received: crate::session::response_transfer::BackendBytesRead,
    bytes_written: crate::session::response_transfer::ClientBytesWritten,
) {
    let client_bytes_written = bytes_written.as_u64();
    let now = std::time::Instant::now();
    let elapsed = now.saturating_duration_since(state.last_activity_at);
    state.last_activity_at = now;
    if matches!(
        front.queued.lookup.request.kind(),
        RequestKind::Article | RequestKind::Body
    ) && status_code.is_success()
    {
        state
            .ctx
            .router
            .record_backend_service_time(state.ctx.backend_id, elapsed);
    }
    state.transfer_mode.observe_passthrough_response(
        &front.queued.lookup.request,
        status_code,
        client_bytes_written,
        state.ctx.cache.stores_payload_responses(),
    );
    record_backend_response_metrics(
        &state.ctx.metrics,
        state.ctx.backend_id,
        &front.queued.lookup.request,
        status_code,
        front.sent_wire_len,
        bytes_received.as_u64(),
    );
    state.in_flight_counter.resolve(1);
    state.ctx.metrics.record_pipeline_complete();
    state.burst_pipelined_responses += 1;
    front.queued.complete_success(
        status_code,
        usize::try_from(client_bytes_written).unwrap_or(usize::MAX),
        front.sent_wire_len,
    );
}

#[cfg(test)]
mod tests;
