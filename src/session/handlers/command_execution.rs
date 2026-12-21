//! Backend command execution and response writing
//!
//! Handles executing commands on individual backends, including connection retry,
//! response validation, and writing backend responses to clients.

use super::{BackendLease, release_backend_lease};

use crate::protocol::{
    RequestContext, RequestKind, RequestResponseMetadata, ResponseWireLen, StatusCode,
};
use crate::router::{ArticleBackend, BackendSelector, SuppressedBackends};
use crate::session::SessionError;
use crate::session::response_transfer::{
    BackendConnectionOutcome, ResponseConnectionReuse, ResponseTransferError,
};
use crate::session::retry::retry_once_if;
use crate::session::routing::{
    CacheAction, MetricsAction, determine_cache_action_for_request,
    determine_metrics_action_for_request,
};
use crate::session::{ClientSession, backend};
use crate::types::{BackendId, BackendToClientBytes, ClientToBackendBytes};
use anyhow::Result;
use futures::FutureExt;
use futures::stream::{FuturesUnordered, StreamExt};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tracing::{debug, trace, warn};

const BACKEND_TIMING_SAMPLE_MASK: u64 = 0x0f;

thread_local! {
    static BACKEND_TIMING_SAMPLE_COUNTER: Cell<u64> = const { Cell::new(0) };
}

#[inline]
pub(crate) fn should_sample_backend_timing() -> bool {
    BACKEND_TIMING_SAMPLE_COUNTER.with(|counter| {
        let current = counter.get();
        counter.set(current.wrapping_add(1));
        current & BACKEND_TIMING_SAMPLE_MASK == 0
    })
}

/// Result of attempting to execute a routed lookup on one backend.
pub(super) enum BackendAttemptResult {
    /// Backend response was accepted and written successfully.
    Success,
    /// Backend returned authoritative article-missing status (430).
    ///
    /// The response has been read and drained; retry may continue only within
    /// tier and availability constraints.
    ArticleNotFound {
        missing: AuthoritativeArticleMissing,
    },
    /// Backend was unavailable or returned an error that allows another attempt.
    BackendUnavailable,
    /// No backend is retryable without violating tier or availability rules.
    NoRetryableBackend,
}

/// Shared pre-delivery deadline for one message-ID lookup across dispatch
/// waits, backpressure delays, retries, and status-line reads.
#[derive(Debug, Clone, Copy)]
pub(super) struct ArticleLookupBudget {
    deadline: tokio::time::Instant,
}

impl ArticleLookupBudget {
    pub(super) fn start() -> Self {
        Self::from_duration(crate::constants::timeout::ARTICLE_LOOKUP)
    }

    pub(super) fn from_duration(duration: std::time::Duration) -> Self {
        Self {
            deadline: tokio::time::Instant::now() + duration,
        }
    }

    pub(super) const fn deadline(self) -> tokio::time::Instant {
        self.deadline
    }

    pub(super) fn remaining(self) -> std::time::Duration {
        self.deadline
            .saturating_duration_since(tokio::time::Instant::now())
    }

    pub(super) fn is_exhausted(self) -> bool {
        tokio::time::Instant::now() >= self.deadline
    }

    pub(super) fn allows_fresh_retry(self) -> bool {
        self.remaining() >= crate::constants::timeout::MIN_FRESH_RETRY_BUDGET
    }

    /// Sleep up to `delay`, clamped by the remaining lookup budget.
    /// Returns `false` if the budget has elapsed.
    pub(super) async fn sleep_capped(self, delay: std::time::Duration) -> bool {
        let remaining = self.remaining();
        if remaining.is_zero() {
            return false;
        }
        tokio::time::sleep(delay.min(remaining)).await;
        !self.is_exhausted()
    }
}

fn bounded_slot_wait_deadline(
    budget: Option<ArticleLookupBudget>,
    max_wait: std::time::Duration,
) -> tokio::time::Instant {
    let local = tokio::time::Instant::now() + max_wait;
    match budget {
        Some(budget) => budget.deadline().min(local),
        None => local,
    }
}

fn should_retry_same_backend(
    error: &anyhow::Error,
    lookup_budget: Option<ArticleLookupBudget>,
) -> bool {
    crate::session::session_error::same_backend_retry_for_anyhow(error)
        == crate::connection_error::SameBackendRetry::RetryOnce
        && lookup_budget.is_none_or(ArticleLookupBudget::allows_fresh_retry)
}

/// Mutable state for an article backend attempt loop
///
/// Groups the mutable parameters that track retry state across
/// multiple `try_backend_for_article` calls.
pub(super) struct ArticleAttemptState<'a> {
    pub availability: &'a mut crate::cache::ArticleAvailability,
    pub client_to_backend_bytes: &'a mut ClientToBackendBytes,
    pub backend_connection: &'a mut Option<BackendLease>,
    pub unavailable_backends: &'a mut SuppressedBackends,
    pub lookup_budget: Option<ArticleLookupBudget>,
}

#[derive(Clone, Copy)]
pub(super) enum RetryAttemptKind {
    Direct,
}

impl RetryAttemptKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct retry",
        }
    }
}

pub(super) struct AuthoritativeArticleMissing {
    backend_id: BackendId,
    availability_slot: crate::cache::AvailabilitySlot,
}

impl AuthoritativeArticleMissing {
    pub(super) fn from_status_code(
        backend: ArticleBackend,
        status_code: StatusCode,
    ) -> Result<Self, ArticleBackend> {
        if status_code.as_u16() == 430 {
            Ok(Self {
                backend_id: backend.backend_id(),
                availability_slot: backend.availability_slot(),
            })
        } else {
            Err(backend)
        }
    }

    pub(super) const fn backend_id(&self) -> BackendId {
        self.backend_id
    }

    pub(super) const fn availability_slot(&self) -> crate::cache::AvailabilitySlot {
        self.availability_slot
    }
}

type BackendTimings = (u64, u64, u64);

/// Parameters describing the response to write to the client
#[derive(Clone, Copy)]
pub(super) struct ResponseWriteParams<'a> {
    pub(super) request: &'a RequestContext,
    pub(super) article_request: Option<crate::command::ArticleLookupRequest<'a>>,
    pub(super) status_code: StatusCode,
}

/// Request-side context for writing a response whose status is owned by the
/// framed response operation. Keeping status out of this context prevents a
/// caller from pairing a response with an independently supplied status.
#[derive(Clone, Copy)]
pub(super) struct ResponseWriteContext<'a> {
    request: &'a RequestContext,
    article_request: Option<crate::command::ArticleLookupRequest<'a>>,
}

/// Result of consuming one backend response for the client.
///
/// Returning the status with the byte count keeps the response metadata tied
/// to the same operation that consumed the framed response.
struct ResponseWriteResult {
    status_code: StatusCode,
    bytes_written: u64,
}

struct InvalidBackendResponseContext<'a> {
    provider: &'a crate::pool::DeadpoolConnectionProvider,
    request: &'a RequestContext,
    response: crate::session::multiline_framing::InvalidBackendResponse,
}

/// A successfully classified response together with the guard that owns its
/// backend exchange. Keeping these fields in one state object prevents status,
/// bytes, and connection ownership from being accidentally mixed at a call
/// site.
pub(super) struct PreparedBackendAttempt<'pool> {
    exchange: crate::session::backend::BackendResponseExchange<'pool>,
    timings: Option<BackendTimings>,
    service_start: std::time::Instant,
}

impl PreparedBackendAttempt<'_> {
    fn status_code(&self) -> StatusCode {
        self.exchange
            .status_code()
            .expect("prepared backend attempts contain a classified response")
    }

    async fn observe(self) -> Result<crate::session::backend::ObservedExchange, SessionError> {
        let Self { exchange, .. } = self;
        exchange
            .observe_and_reuse()
            .await
            .map_err(SessionError::from)
    }

    #[cfg(test)]
    fn for_test(
        conn: crate::pool::ConnectionGuard,
        response: crate::session::backend::ClassifiedResponse,
        pool: &crate::pool::BufferPool,
        backend_id: BackendId,
    ) -> PreparedBackendAttempt<'_> {
        PreparedBackendAttempt {
            exchange: crate::session::backend::BackendResponseExchange::new_for_test(
                conn, response, pool, backend_id,
            ),
            timings: None,
            service_start: std::time::Instant::now(),
        }
    }
}

enum PassthroughDirectOutcome<'pool> {
    AlreadyForwarded {
        response: RequestResponseMetadata,
        service_duration: std::time::Duration,
    },
    ArticleNotFound(StatusCode),
    FallbackAttempt(Box<PreparedBackendAttempt<'pool>>),
    BackendUnavailable,
}

enum PassthroughAttemptResult<'pool> {
    Forwarded {
        response: RequestResponseMetadata,
        service_duration: std::time::Duration,
    },
    ArticleNotFound(StatusCode),
    FallbackAttempt(Box<PreparedBackendAttempt<'pool>>),
}

fn compute_timings(
    start: std::time::Instant,
    after_send: std::time::Instant,
    after_recv: std::time::Instant,
) -> (u64, u64, u64) {
    let to_us = |d: std::time::Duration| u64::try_from(d.as_micros()).unwrap_or(u64::MAX);
    (
        to_us(after_recv.saturating_duration_since(start)),
        to_us(after_send.saturating_duration_since(start)),
        to_us(after_recv.saturating_duration_since(after_send)),
    )
}

enum BackendReadAttemptError {
    Backend(anyhow::Error),
}

pub(super) enum AlreadySentResponseError {
    Read(anyhow::Error),
    Transfer(SessionError),
    /// A message-ID lookup in an already-sent window returned a well-formed
    /// non-430 4xx/5xx refusal before any bytes reached the client.
    ///
    /// `conn` is `Some` when the refusal was observed cleanly on a non-fatal
    /// connection that remains aligned for subsequent already-sent replies, or
    /// `None` when the connection was session-fatal or dirty and was retired.
    LookupRefused {
        conn: Option<Box<crate::pool::ConnectionGuard>>,
        status_code: StatusCode,
    },
}

impl From<SessionError> for BackendReadAttemptError {
    fn from(err: SessionError) -> Self {
        Self::Backend(anyhow::Error::new(err))
    }
}

enum RetryStatProbeOutcome {
    Missing,
    Fetch,
    Inconclusive,
    Unavailable,
}

enum StatProbeCheckoutPolicy {
    WaitWithinBudget(Option<tokio::sync::watch::Sender<()>>),
    SpareIdleOnly,
    RetryIdle(tokio::sync::watch::Receiver<()>),
}

struct StatProbeStart<'a> {
    router: &'a Arc<BackendSelector>,
    id: BackendId,
    stat: &'a RequestContext,
    budget: Option<ArticleLookupBudget>,
    transport_failure: RetryStatProbeOutcome,
    checkout_policy: StatProbeCheckoutPolicy,
}

/// Foreground `STAT` probe task that aborts on drop so abandoned probes release
/// guards and buffers immediately while detached lower-tier prefetches keep running.
struct StatProbeTask {
    id: BackendId,
    handle: tokio::task::JoinHandle<(BackendId, RetryStatProbeOutcome)>,
}

impl StatProbeTask {
    #[cfg(test)]
    fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
}

impl std::future::Future for StatProbeTask {
    type Output = (
        BackendId,
        Result<RetryStatProbeOutcome, tokio::task::JoinError>,
    );

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.handle)
            .poll(cx)
            .map(|res| match res {
                Ok((id, outcome)) => (id, Ok(outcome)),
                Err(err) => (self.id, Err(err)),
            })
    }
}

impl Drop for StatProbeTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// One bounded task per targeted backend. Dropping aborts still-pending
/// foreground probes in `tasks`; non-foreground lower-tier prefetches stay
/// detached so spare-idle probing continues as designed.
#[derive(Default)]
pub(super) struct StatPrefetch {
    // Only checkout failures before any command reached the server can be retried.
    skipped: Option<Arc<AtomicUsize>>,
    // Authoritative 430 slot bits confirmed by detached probes for this request.
    // Keeps this request immune to cache eviction or zero-TTL retention.
    detached_missing: Option<Arc<AtomicUsize>>,
    pending: usize,
    pub(super) targeted: usize,
    tasks: FuturesUnordered<StatProbeTask>,
    #[cfg(test)]
    detached_tasks: Vec<tokio::task::JoinHandle<(BackendId, RetryStatProbeOutcome)>>,
}

impl StatPrefetch {
    pub(super) const fn has_pending(&self) -> bool {
        self.pending != 0
    }

    pub(super) fn detached_missing_mask(&self) -> Option<&AtomicUsize> {
        self.detached_missing.as_deref()
    }

    // Only a tier exhausted by authoritative misses permits looking at the next
    // tier. A transiently blocked tier must still stop routing with a 503.
    fn waiting_on_current_tier(
        &self,
        router: &BackendSelector,
        state: &ArticleAttemptState<'_>,
    ) -> bool {
        for tier in router.tiers() {
            let mut active = false;
            let mut waiting = false;
            for id in router.backend_ids_in_tier(tier) {
                if !router
                    .availability_slot(id)
                    .is_some_and(|slot| state.availability.should_try_slot(slot))
                {
                    continue;
                }
                active = true;
                if state.unavailable_backends.contains(id) {
                    continue;
                }
                if self.pending & id.availability_bit() == 0 {
                    return false;
                }
                waiting = true;
            }
            if active {
                return waiting;
            }
        }
        false
    }

    async fn settle_one(&mut self, router: &BackendSelector, state: &mut ArticleAttemptState<'_>) {
        let Some((id, result)) = self.tasks.next().await else {
            self.pending = 0;
            return;
        };
        self.pending &= !id.availability_bit();
        let Ok(outcome) = result else {
            // A lost task is not evidence of a miss. Fall back to direct routing.
            if self.tasks.is_empty() {
                self.pending = 0;
            }
            return;
        };
        match outcome {
            RetryStatProbeOutcome::Missing => {
                state
                    .availability
                    .record_missing_slot(router.availability_slot(id).expect("registered backend"));
            }
            RetryStatProbeOutcome::Unavailable => state.unavailable_backends.suppress(id),
            RetryStatProbeOutcome::Fetch | RetryStatProbeOutcome::Inconclusive => {}
        }
    }

    pub(super) async fn wait_for_eligible(
        &mut self,
        router: &BackendSelector,
        state: &mut ArticleAttemptState<'_>,
    ) -> usize {
        while self.pending != 0 {
            // An eligible peer can still be under backpressure. Include every
            // completed probe on each dispatch, even when we need not wait.
            if self.settle_one(router, state).now_or_never().is_some() {
                continue;
            }
            if !self.waiting_on_current_tier(router, state) {
                break;
            }
            if let Some(budget) = state.lookup_budget {
                if tokio::time::timeout_at(budget.deadline(), self.settle_one(router, state))
                    .await
                    .is_err()
                {
                    break;
                }
            } else {
                self.settle_one(router, state).await;
            }
        }
        self.pending
    }

    #[cfg(test)]
    async fn finish(mut self) -> Result<(), tokio::task::JoinError> {
        while let Some((_id, task)) = self.tasks.next().await {
            task?;
        }
        for task in self.detached_tasks {
            task.await?;
        }
        Ok(())
    }
}

const MAX_CONCURRENT_SALVAGE_TASKS: usize = 16;

static SALVAGE_SEMAPHORE: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_SALVAGE_TASKS);

fn spawn_salvage_with_limit(
    semaphore: &'static tokio::sync::Semaphore,
    backend_id: BackendId,
    request_kind: RequestKind,
    conn_for_salvage: crate::pool::deadpool_connection::PooledConnection,
    provider: &crate::pool::DeadpoolConnectionProvider,
) {
    match semaphore.try_acquire() {
        Ok(permit) => {
            let provider_for_salvage = provider.clone();
            tokio::spawn(async move {
                let _permit = permit;
                tracing::debug!(
                    backend = ?backend_id,
                    request_kind = ?request_kind,
                    "Attempting to salvage connection after Invalid response"
                );
                crate::pool::salvage_with_health_check(conn_for_salvage, provider_for_salvage)
                    .await;
            });
        }
        Err(_) => {
            tracing::debug!(
                backend = ?backend_id,
                request_kind = ?request_kind,
                "Salvage concurrency limit reached; retiring connection with cooldown"
            );
            provider.remove_with_cooldown(conn_for_salvage);
        }
    }
}

pub(super) enum BackendAttemptOutcome<'pool> {
    Prepared(Box<PreparedBackendAttempt<'pool>>),
    StatProbeMissing(AuthoritativeArticleMissing),
}

/// Classify a client write failure after the backend response is owned.
///
/// A disconnect can leave a fully read backend connection reusable. Any other
/// write failure retires that connection.
fn classify_response_write_err(e: std::io::Error) -> ResponseTransferError {
    ResponseTransferError::from_client_write(e)
}

const fn can_discard_response_after_write(
    request: &RequestContext,
    cache_action: CacheAction,
) -> bool {
    matches!(
        request.kind(),
        RequestKind::Article | RequestKind::Body | RequestKind::Head
    ) && matches!(
        cache_action,
        CacheAction::TrackAvailability | CacheAction::None
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResponseRetention {
    DiscardAfterWrite,
    RetainAfterWrite,
}

impl ResponseRetention {
    const fn for_request(request: &RequestContext, cache_action: CacheAction) -> Self {
        match can_discard_response_after_write(request, cache_action) {
            true => Self::DiscardAfterWrite,
            false => Self::RetainAfterWrite,
        }
    }
}

pub(super) struct AttemptDispatchOptions<'a> {
    pub(super) is_retry_attempt: bool,
    pub(super) transfer_mode: super::PassthroughTransferMode,
    pub(super) detached_missing: Option<&'a AtomicUsize>,
}

impl ClientSession {
    fn cached_batch_connection_is_healthy(
        &self,
        guard: &mut crate::pool::ConnectionGuard,
        backend_id: BackendId,
        request: &RequestContext,
    ) -> bool {
        match crate::pool::health_check::check_tcp_alive(guard.health_check_stream_mut()) {
            Ok(()) => true,
            Err(err) => {
                warn!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    command_verb = ?request.verb(),
                    msg_id = ?request.message_id_value(),
                    connection_type = guard.connection_type(),
                    pending_bytes = guard.pending_bytes_len(),
                    error = %err,
                    "Cached batch connection failed pre-reuse health check; retiring it"
                );
                false
            }
        }
    }

    pub(super) fn retry_backend_provider<'a>(
        &self,
        router: &'a BackendSelector,
        backend: &ArticleBackend,
        request: &RequestContext,
        attempt: RetryAttemptKind,
    ) -> Option<&'a crate::pool::DeadpoolConnectionProvider> {
        let backend_id = backend.backend_id();
        let provider = router.backend_provider(backend_id);
        if provider.is_none() {
            trace!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?request.verb(),
                msg_id = ?request.message_id_value(),
                attempt = attempt.as_str(),
                "Selected backend had no provider; treating backend as unavailable"
            );
        }
        provider
    }

    /// Try executing command on next available backend
    ///
    /// If the pooled connection is stale (connection error), automatically retries
    /// with a fresh connection before returning an error.
    #[cfg(test)]
    pub(super) async fn try_backend_for_article(
        &self,
        router: &Arc<BackendSelector>,
        request: &mut RequestContext,
        client_writer: &mut crate::session::ClientWriter,
        state: &mut ArticleAttemptState<'_>,
        is_retry_attempt: bool,
    ) -> Result<BackendAttemptResult, SessionError> {
        self.try_backend_for_article_with_options(
            router,
            request,
            client_writer,
            state,
            AttemptDispatchOptions {
                is_retry_attempt,
                transfer_mode: super::PassthroughTransferMode::Buffered,
                detached_missing: None,
            },
        )
        .await
    }

    #[cfg(test)]
    pub(super) async fn try_backend_for_article_with_transfer_mode(
        &self,
        router: &Arc<BackendSelector>,
        request: &mut RequestContext,
        client_writer: &mut crate::session::ClientWriter,
        state: &mut ArticleAttemptState<'_>,
        is_retry_attempt: bool,
        transfer_mode: super::PassthroughTransferMode,
    ) -> Result<BackendAttemptResult, SessionError> {
        self.try_backend_for_article_with_options(
            router,
            request,
            client_writer,
            state,
            AttemptDispatchOptions {
                is_retry_attempt,
                transfer_mode,
                detached_missing: None,
            },
        )
        .await
    }

    pub(super) async fn try_backend_for_article_with_options(
        &self,
        router: &Arc<BackendSelector>,
        request: &mut RequestContext,
        client_writer: &mut crate::session::ClientWriter,
        state: &mut ArticleAttemptState<'_>,
        options: AttemptDispatchOptions<'_>,
    ) -> Result<BackendAttemptResult, SessionError> {
        let AttemptDispatchOptions {
            is_retry_attempt,
            transfer_mode,
            detached_missing,
        } = options;
        let route_request = crate::router::RouteRequest::new(self.client_id)
            .with_availability(state.availability)
            .suppressing_backends(*state.unavailable_backends);
        let backend = match router.route_article_or_wait(&route_request) {
            Ok(crate::router::ArticleDispatchDecision::Selected(backend)) => backend,
            Ok(crate::router::ArticleDispatchDecision::WaitForTierSlot) => {
                release_backend_lease(state.backend_connection);
                let local_deadline =
                    tokio::time::Instant::now() + crate::constants::timeout::CONNECTION;
                let wait_deadline = match state.lookup_budget {
                    Some(budget) => local_deadline.min(budget.deadline()),
                    None => local_deadline,
                };
                loop {
                    if state
                        .lookup_budget
                        .is_some_and(ArticleLookupBudget::is_exhausted)
                    {
                        return Ok(BackendAttemptResult::NoRetryableBackend);
                    }
                    self.refresh_request_availability_with_detached(
                        request,
                        detached_missing,
                        state.availability,
                    );
                    if state.availability.all_exhausted(router.availability_mask()) {
                        return Ok(BackendAttemptResult::BackendUnavailable);
                    }
                    let route_request = crate::router::RouteRequest::new(self.client_id)
                        .with_availability(state.availability)
                        .suppressing_backends(*state.unavailable_backends);
                    let wait_tier = router.active_tier_for_request(&route_request);
                    let notified =
                        wait_tier.and_then(|tier| router.slot_available_notified_for_tier(tier));
                    tokio::pin!(notified);
                    if let Some(notified) = notified.as_mut().as_pin_mut() {
                        notified.enable();
                    }
                    match router.route_article_or_wait(&route_request) {
                        Ok(crate::router::ArticleDispatchDecision::Selected(backend)) => {
                            break backend;
                        }
                        Ok(crate::router::ArticleDispatchDecision::WaitForTierSlot) => {
                            let now = tokio::time::Instant::now();
                            if now >= wait_deadline {
                                if state
                                    .lookup_budget
                                    .is_some_and(ArticleLookupBudget::is_exhausted)
                                {
                                    return Ok(BackendAttemptResult::NoRetryableBackend);
                                }
                                match router.route(route_request) {
                                    Ok(backend) => break backend,
                                    Err(err) => {
                                        debug!(
                                            client = %self.client_addr,
                                            error = %err,
                                            "No eligible backend available for article retry"
                                        );
                                        return Ok(BackendAttemptResult::NoRetryableBackend);
                                    }
                                }
                            }
                            let slice =
                                (wait_deadline - now).min(std::time::Duration::from_millis(25));
                            let _backpressure_wait = router.enter_backpressure_wait(&route_request);
                            if let Some(notified) = notified.as_pin_mut() {
                                let _ = tokio::time::timeout(slice, notified).await;
                            } else {
                                tokio::time::sleep(slice).await;
                            }
                        }
                        Ok(crate::router::ArticleDispatchDecision::BackpressureDelay(delay)) => {
                            {
                                let _backpressure_wait =
                                    router.enter_backpressure_wait(&route_request);
                                if let Some(budget) = state.lookup_budget {
                                    if !budget.sleep_capped(delay).await {
                                        return Ok(BackendAttemptResult::NoRetryableBackend);
                                    }
                                } else {
                                    tokio::time::sleep(delay).await;
                                }
                            }
                            let before_bits = state.availability.missing_bits();
                            self.refresh_request_availability_with_detached(
                                request,
                                detached_missing,
                                state.availability,
                            );
                            if state.availability.missing_bits() != before_bits {
                                // Restart admission in the retry loop so a newly active tier
                                // honors WaitForTierSlot/pipeline policy or exits on 430.
                                return Ok(BackendAttemptResult::BackendUnavailable);
                            }
                            let route_request = crate::router::RouteRequest::new(self.client_id)
                                .with_availability(state.availability)
                                .suppressing_backends(*state.unavailable_backends);
                            match router.route(route_request) {
                                Ok(backend) => break backend,
                                Err(err) => {
                                    debug!(
                                        client = %self.client_addr,
                                        error = %err,
                                        "No eligible backend available for article retry"
                                    );
                                    return Ok(BackendAttemptResult::NoRetryableBackend);
                                }
                            }
                        }
                        Err(err) => {
                            debug!(
                                client = %self.client_addr,
                                error = %err,
                                "No eligible backend available for article retry"
                            );
                            return Ok(BackendAttemptResult::NoRetryableBackend);
                        }
                    }
                }
            }
            Ok(crate::router::ArticleDispatchDecision::BackpressureDelay(delay)) => {
                release_backend_lease(state.backend_connection);
                {
                    let _backpressure_wait = router.enter_backpressure_wait(&route_request);
                    if let Some(budget) = state.lookup_budget {
                        if !budget.sleep_capped(delay).await {
                            return Ok(BackendAttemptResult::NoRetryableBackend);
                        }
                    } else {
                        tokio::time::sleep(delay).await;
                    }
                }
                let before_bits = state.availability.missing_bits();
                self.refresh_request_availability_with_detached(
                    request,
                    detached_missing,
                    state.availability,
                );
                if state.availability.missing_bits() != before_bits {
                    // Restart admission in the retry loop so a newly active tier
                    // honors WaitForTierSlot/pipeline policy or exits on 430.
                    return Ok(BackendAttemptResult::BackendUnavailable);
                }
                let route_request = crate::router::RouteRequest::new(self.client_id)
                    .with_availability(state.availability)
                    .suppressing_backends(*state.unavailable_backends);
                match router.route(route_request) {
                    Ok(backend) => backend,
                    Err(err) => {
                        debug!(
                            client = %self.client_addr,
                            error = %err,
                            "No eligible backend available for article retry"
                        );
                        return Ok(BackendAttemptResult::NoRetryableBackend);
                    }
                }
            }
            Err(err) => {
                debug!(
                    client = %self.client_addr,
                    error = %err,
                    "No eligible backend available for article retry"
                );
                return Ok(BackendAttemptResult::NoRetryableBackend);
            }
        };
        let backend_id = backend.backend_id();
        trace!(
            client = %self.client_addr,
            backend = backend_id.as_index(),
            command_verb = ?request.verb(),
            msg_id = ?request.message_id_value(),
            missing_bits = format_args!("{:08b}", state.availability.missing_bits()),
            "Article retry selected backend for direct attempt"
        );
        let guard = BackendSelector::guard_for_routed_backend(router.clone(), backend_id);
        let Some(provider) =
            self.retry_backend_provider(router, &backend, request, RetryAttemptKind::Direct)
        else {
            return Ok(BackendAttemptResult::BackendUnavailable);
        };

        let is_article_or_body =
            request.kind() == RequestKind::Article || request.kind() == RequestKind::Body;
        let is_tls_multiline_article = is_article_or_body || request.kind() == RequestKind::Head;
        let can_bypass_stat_probe =
            !Self::should_use_stat_missing_probe(provider, request, is_retry_attempt);
        let passthrough_outcome = if !self.cache.stores_payload_responses() && can_bypass_stat_probe
        {
            #[cfg(target_os = "linux")]
            let use_splice = transfer_mode == super::PassthroughTransferMode::SpliceLargeBodies
                && is_article_or_body
                && provider.is_plain_tcp();
            #[cfg(not(target_os = "linux"))]
            let use_splice = {
                let _ = transfer_mode;
                false
            };

            if use_splice {
                #[cfg(target_os = "linux")]
                {
                    Some(
                        Box::pin(self.try_spliced_backend_for_article(
                            provider,
                            &backend,
                            request,
                            client_writer,
                            state,
                        ))
                        .await?,
                    )
                }
                #[cfg(not(target_os = "linux"))]
                {
                    None
                }
            } else if !provider.is_plain_tcp() && is_tls_multiline_article {
                Some(
                    Box::pin(self.try_tls_backend_for_article(
                        provider,
                        &backend,
                        request,
                        client_writer,
                        state,
                    ))
                    .await?,
                )
            } else {
                None
            }
        } else {
            None
        };

        let attempt = match passthrough_outcome {
            Some(PassthroughDirectOutcome::AlreadyForwarded {
                response,
                service_duration,
            }) => {
                if is_article_or_body {
                    router.record_backend_service_time(backend_id, service_duration);
                }
                guard.complete();
                request.record_backend_response(backend_id, response);
                return Ok(BackendAttemptResult::Success);
            }
            Some(PassthroughDirectOutcome::ArticleNotFound(status_code)) => {
                let missing = AuthoritativeArticleMissing::from_status_code(backend, status_code)
                    .expect("TLS passthrough ArticleNotFound only returns status 430");
                trace!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    command_verb = ?request.verb(),
                    msg_id = ?request.message_id_value(),
                    "Direct backend attempt returned 430 before writing response"
                );
                self.record_authoritative_missing_for_request(
                    &missing,
                    request,
                    state.availability,
                )
                .await;
                return Ok(BackendAttemptResult::ArticleNotFound { missing });
            }
            Some(PassthroughDirectOutcome::FallbackAttempt(attempt)) => {
                let Some(attempt) = self.finalize_prepared_backend_attempt(
                    provider, backend_id, request, state, *attempt,
                ) else {
                    return Ok(BackendAttemptResult::BackendUnavailable);
                };
                attempt
            }
            Some(PassthroughDirectOutcome::BackendUnavailable) => {
                return Ok(BackendAttemptResult::BackendUnavailable);
            }
            None => {
                let Some(outcome) = self
                    .prepare_backend_attempt(provider, &backend, request, state, is_retry_attempt)
                    .await?
                else {
                    return Ok(BackendAttemptResult::BackendUnavailable);
                };
                match outcome {
                    BackendAttemptOutcome::Prepared(attempt) => *attempt,
                    BackendAttemptOutcome::StatProbeMissing(missing) => {
                        self.record_authoritative_missing_for_request(
                            &missing,
                            request,
                            state.availability,
                        )
                        .await;
                        return Ok(BackendAttemptResult::ArticleNotFound { missing });
                    }
                }
            }
        };

        let status_code = attempt.status_code();

        if crate::command::CommandHandler::article_lookup_request(request).is_some()
            && let Ok(missing) = AuthoritativeArticleMissing::from_status_code(backend, status_code)
        {
            trace!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?request.verb(),
                msg_id = ?request.message_id_value(),
                "Direct backend attempt returned 430 before writing response"
            );
            let observed = match attempt.observe().await {
                Ok(observed) => observed,
                Err(error) => {
                    state.unavailable_backends.suppress(backend_id);
                    return Err(error);
                }
            };
            self.metrics.record_backend_transfer_bytes(
                backend_id,
                request.request_wire_len().as_u64(),
                observed.wire_len,
            );
            self.record_authoritative_missing_for_request(&missing, request, state.availability)
                .await;
            self.release_or_reuse_connection(
                observed.conn,
                backend_id,
                request,
                Some(state.backend_connection),
            );
            return Ok(BackendAttemptResult::ArticleNotFound { missing });
        }

        if crate::command::CommandHandler::article_lookup_request(request).is_some()
            && status_code.is_lookup_refusal()
        {
            debug!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?request.verb(),
                msg_id = ?request.message_id_value(),
                status_code = status_code.as_u16(),
                "Direct message-ID lookup received refusal before client delivery; suppressing backend"
            );
            state.unavailable_backends.suppress(backend_id);
            let observed = attempt.observe().await?;
            super::record_backend_response_metrics(
                &self.metrics,
                backend_id,
                request,
                status_code,
                request.request_wire_len().as_u64(),
                observed.wire_len,
            );
            self.release_or_reuse_connection_for_status(
                observed.conn,
                backend_id,
                request,
                status_code,
                None,
            );
            return Ok(BackendAttemptResult::BackendUnavailable);
        }

        let service_start = attempt.service_start;
        let response = match self
            .write_successful_retry_response(
                attempt,
                client_writer,
                ResponseWriteContext {
                    request,
                    article_request: crate::command::CommandHandler::article_lookup_request(
                        request,
                    ),
                },
                state.backend_connection,
            )
            .await
        {
            Ok(response) => response,
            Err(e) if e.is_client_error() || e.is_local_pipe_error() => {
                return Err(e);
            }
            Err(e) => {
                state.unavailable_backends.suppress(backend_id);
                return Err(e);
            }
        };
        if is_article_or_body && status_code.is_success() {
            router.record_backend_service_time(backend_id, service_start.elapsed());
        }
        guard.complete();
        request.record_backend_response(backend_id, response);
        Ok(BackendAttemptResult::Success)
    }

    fn stat_candidates<'a>(
        router: &'a BackendSelector,
        availability: &'a crate::cache::ArticleAvailability,
        unavailable: SuppressedBackends,
        tiers: impl Iterator<Item = u8> + 'a,
    ) -> impl Iterator<Item = BackendId> + 'a {
        tiers
            .flat_map(|tier| router.backend_ids_in_tier(tier))
            .filter(move |&id| {
                !unavailable.contains(id)
                    && router
                        .availability_slot(id)
                        .is_some_and(|slot| availability.should_try_slot(slot))
                    && router
                        .backend_provider(id)
                        .is_some_and(|p| p.stat_missing_enabled())
            })
    }

    pub(super) fn parallel_retry_stat_sweep(
        &self,
        router: &Arc<BackendSelector>,
        request: &RequestContext,
        state: &mut ArticleAttemptState<'_>,
        prefetch: Option<StatPrefetch>,
    ) -> Option<StatPrefetch> {
        if !matches!(
            request.kind(),
            RequestKind::Article | RequestKind::Body | RequestKind::Head
        ) {
            return None;
        }
        let stat = Self::stat_probe_request(request)?;
        let targeted = prefetch.as_ref().map_or(0, |p| p.targeted);
        let mut candidates = Self::stat_candidates(
            router,
            state.availability,
            *state.unavailable_backends,
            router.tiers(),
        )
        .filter(|id| targeted & id.availability_bit() == 0);
        // A single unprobed candidate can still use the direct STAT + fetch
        // exchange without releasing and reacquiring a pool slot.
        let first = candidates.next();
        let second = candidates.next();
        if prefetch.is_none() && second.is_none() {
            return None;
        }
        release_backend_lease(state.backend_connection);
        let mut probes = prefetch.unwrap_or_default();
        // A retry can overlap an idle backup with a queued primary checkout.
        // Dropping the last sender ends that opportunity before the primary
        // response arrives. No foreground request joins a backup task.
        let skipped = probes
            .skipped
            .take()
            .map_or(0, |mask| mask.load(Ordering::Relaxed));
        let window = (skipped != 0).then(|| tokio::sync::watch::channel(()).0);
        for id in first.into_iter().chain(second).chain(candidates) {
            self.start_stat_probe(
                &mut probes,
                StatProbeStart {
                    router,
                    id,
                    stat: &stat,
                    budget: state.lookup_budget,
                    transport_failure: RetryStatProbeOutcome::Unavailable,
                    checkout_policy: StatProbeCheckoutPolicy::WaitWithinBudget(window.clone()),
                },
            );
        }
        if probes.pending != 0
            && let Some(window) = window
        {
            for id in Self::stat_candidates(
                router,
                state.availability,
                *state.unavailable_backends,
                router.tiers().filter(|t| *t > 0),
            ) {
                if skipped & id.availability_bit() == 0
                    || router
                        .backend_provider(id)
                        .expect("registered backend")
                        .max_size()
                        < 2
                {
                    continue;
                }
                self.start_stat_probe(
                    &mut probes,
                    StatProbeStart {
                        router,
                        id,
                        stat: &stat,
                        budget: state.lookup_budget,
                        transport_failure: RetryStatProbeOutcome::Inconclusive,
                        checkout_policy: StatProbeCheckoutPolicy::RetryIdle(window.subscribe()),
                    },
                );
            }
        }
        Some(probes)
    }

    pub(super) fn spawn_non_primary_tier_stat_prefetch(
        &self,
        router: &Arc<BackendSelector>,
        request: &RequestContext,
        availability: &crate::cache::ArticleAvailability,
        unavailable_backends: SuppressedBackends,
        budget: Option<ArticleLookupBudget>,
    ) -> Option<StatPrefetch> {
        if !router.has_non_primary_tiers()
            || !matches!(request.kind(), RequestKind::Article | RequestKind::Body)
        {
            return None;
        }
        let mut candidates = Self::stat_candidates(
            router,
            availability,
            unavailable_backends,
            router.tiers().filter(|tier| *tier > 0),
        )
        .peekable();
        candidates.peek()?;
        let stat = Self::stat_probe_request(request)?;
        let mut probes = StatPrefetch::default();
        for id in candidates {
            // A speculative connection failure may be stale by the time the
            // primary misses. Allow a direct fetch without repeating STAT.
            self.start_stat_probe(
                &mut probes,
                StatProbeStart {
                    router,
                    id,
                    stat: &stat,
                    budget,
                    transport_failure: RetryStatProbeOutcome::Inconclusive,
                    checkout_policy: StatProbeCheckoutPolicy::SpareIdleOnly,
                },
            );
        }
        Some(probes)
    }

    fn start_stat_probe(&self, probes: &mut StatPrefetch, start: StatProbeStart<'_>) {
        let StatProbeStart {
            router,
            id,
            stat,
            budget,
            transport_failure,
            checkout_policy,
        } = start;
        let router = Arc::clone(router);
        let cache = Arc::clone(&self.cache);
        let buffer_pool = self.buffer_pool.clone();
        let metrics = self.metrics.clone();
        let stat = stat.clone_for_background_probe();
        let backend_bit = id.availability_bit();
        probes.targeted |= backend_bit;
        let skipped = match checkout_policy {
            StatProbeCheckoutPolicy::SpareIdleOnly => {
                Some(probes.skipped.get_or_insert_with(Default::default).clone())
            }
            _ => None,
        };
        let foreground = matches!(
            checkout_policy,
            StatProbeCheckoutPolicy::WaitWithinBudget(_)
        );
        let detached_missing = (!foreground).then(|| {
            probes
                .detached_missing
                .get_or_insert_with(Default::default)
                .clone()
        });
        let task = tokio::spawn(async move {
            let outcome = async {
                use RetryStatProbeOutcome as Probe;
                let pending = foreground
                    .then(|| BackendSelector::guard_for_manual_backend(router.clone(), id));
                let provider = router.backend_provider(id).expect("registered backend");
                let connection = match checkout_policy {
                    StatProbeCheckoutPolicy::SpareIdleOnly => {
                        provider.try_checkout_spare_connection_guard(1).await
                    }
                    StatProbeCheckoutPolicy::RetryIdle(mut window) => loop {
                        if window.has_changed().is_err() {
                            return Probe::Inconclusive;
                        }
                        let status = provider.status_counts();
                        if status.size < 2 {
                            return Probe::Inconclusive;
                        }
                        if !provider.has_checkout_waiters() && status.available > 0 {
                            match provider.try_checkout_spare_connection_guard(0).await {
                                Err(crate::connection_error::ConnectionError::PoolExhausted {
                                    ..
                                }) => {}
                                Ok(idle) if window.has_changed().is_err() => {
                                    idle.release();
                                    return Probe::Inconclusive;
                                }
                                result => break result,
                            }
                        }
                        tokio::select! {
                            biased;
                            _ = window.changed() => return Probe::Inconclusive,
                            () = provider.slot_available() => {}
                        }
                    },
                    StatProbeCheckoutPolicy::WaitWithinBudget(window) => {
                        let checkout_deadline = Some(bounded_slot_wait_deadline(
                            budget,
                            crate::constants::timeout::PROBE_POOL_WAIT,
                        ));
                        let result = provider
                            .checkout_connection_guard_for_request_with_wait_deadline(
                                &stat,
                                checkout_deadline,
                            )
                            .await;
                        drop(window);
                        result
                    }
                };
                let conn = match connection {
                    Ok(conn) => conn,
                    Err(crate::connection_error::ConnectionError::PoolExhausted { .. }) => {
                        if let Some(skipped) = skipped {
                            skipped.fetch_or(backend_bit, Ordering::Relaxed);
                        }
                        return Probe::Inconclusive;
                    }
                    Err(_) => return transport_failure,
                };
                if budget.is_some_and(ArticleLookupBudget::is_exhausted) {
                    conn.release();
                    return Probe::Inconclusive;
                }
                let _guard = pending.unwrap_or_else(|| {
                    BackendSelector::guard_for_manual_backend(router.clone(), id)
                });
                let conn = conn.activate();
                let exchange_deadline =
                    bounded_slot_wait_deadline(budget, crate::constants::timeout::PRECHECK_QUERY);
                let status_deadline =
                    crate::session::multiline_framing::StatusLineDeadline::from_now_within(Some(
                        exchange_deadline,
                    ));
                let exchange = match tokio::time::timeout_at(
                    exchange_deadline,
                    backend::execute_request_exchange_with_deadline(
                        conn,
                        &stat,
                        buffer_pool.acquire(),
                        &buffer_pool,
                        id,
                        status_deadline,
                    ),
                )
                .await
                {
                    Ok(Ok(exchange)) => exchange,
                    Ok(Err(err)) => {
                        let bytes_read =
                            crate::session::multiline_framing::status_line_bytes_read(&err);
                        if bytes_read > 0 {
                            metrics.record_backend_transfer_bytes(
                                id,
                                stat.request_wire_len().as_u64(),
                                bytes_read,
                            );
                        }
                        if crate::session::multiline_framing::find_status_line_timeout(&err)
                            .is_some()
                            || tokio::time::Instant::now() >= exchange_deadline
                        {
                            return Probe::Inconclusive;
                        }
                        return transport_failure;
                    }
                    Err(_) => return Probe::Inconclusive,
                };
                let stat_initial_bytes = exchange.received_len() as u64;
                let completion = complete_stat_probe(exchange).await;
                if matches!(completion, StatProbeCompletion::Failed) {
                    metrics.record_backend_transfer_bytes(
                        id,
                        stat.request_wire_len().as_u64(),
                        stat_initial_bytes,
                    );
                } else {
                    completion.record_backend_metrics(&metrics, id, &stat);
                }
                if completion.authoritative_missing_status().is_some() {
                    let slot = router.availability_slot(id).expect("registered backend");
                    if let Some(detached_missing) = &detached_missing {
                        detached_missing.fetch_or(slot.bit(), Ordering::Release);
                    }
                    metrics.record_error_4xx(id);
                    if let Some(msg_id) = stat.message_id_value() {
                        cache.record_availability_missing(msg_id, slot).await;
                    }
                    Probe::Missing
                } else if completion.clean_status().is_some() {
                    Probe::Fetch
                } else {
                    transport_failure
                }
            }
            .await;
            (id, outcome)
        });
        if foreground {
            probes.pending |= backend_bit;
            probes.tasks.push(StatProbeTask { id, handle: task });
        } else {
            #[cfg(test)]
            probes.detached_tasks.push(task);
            #[cfg(not(test))]
            drop(task);
        }
    }

    #[cfg(test)]
    pub(super) async fn drain_retry_stat_sweep(
        &self,
        router: &Arc<BackendSelector>,
        request: &RequestContext,
        state: &mut ArticleAttemptState<'_>,
    ) -> Result<(), SessionError> {
        if let Some(mut probes) = self.parallel_retry_stat_sweep(router, request, state, None) {
            while !probes.tasks.is_empty() {
                probes.settle_one(router, state).await;
            }
        }
        Ok(())
    }

    async fn write_successful_retry_response(
        &self,
        attempt: PreparedBackendAttempt<'_>,
        client_writer: &mut crate::session::ClientWriter,
        context: ResponseWriteContext<'_>,
        backend_connection: &mut Option<BackendLease>,
    ) -> Result<RequestResponseMetadata, SessionError> {
        let client_write = client_writer.get_mut();
        self.write_successful_backend_response(
            attempt,
            client_write,
            context,
            Some(backend_connection),
        )
        .await
    }

    fn finish_passthrough_direct_attempt<'pool>(
        &self,
        backend_id: BackendId,
        request: &RequestContext,
        state: &mut ArticleAttemptState<'_>,
        retry_result: Result<Result<PassthroughAttemptResult<'pool>, SessionError>>,
        label: &'static str,
    ) -> Result<PassthroughDirectOutcome<'pool>, SessionError> {
        let outcome = match retry_result {
            Ok(outcome) => outcome,
            Err(err) => {
                state.unavailable_backends.suppress(backend_id);
                debug!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    unavailable_backends = format_args!("{:08b}", state.unavailable_backends.bits()),
                    command_verb = ?request.verb(),
                    msg_id = ?request.message_id_value(),
                    error = %err,
                    "{label} backend attempt failed before client delivery; suppressing backend"
                );
                return Ok(PassthroughDirectOutcome::BackendUnavailable);
            }
        };

        *state.client_to_backend_bytes = state
            .client_to_backend_bytes
            .add(request.request_wire_len().get());
        match outcome {
            Ok(PassthroughAttemptResult::Forwarded {
                response,
                service_duration,
            }) => Ok(PassthroughDirectOutcome::AlreadyForwarded {
                response,
                service_duration,
            }),
            Ok(PassthroughAttemptResult::ArticleNotFound(status_code)) => {
                Ok(PassthroughDirectOutcome::ArticleNotFound(status_code))
            }
            Ok(PassthroughAttemptResult::FallbackAttempt(attempt)) => {
                Ok(PassthroughDirectOutcome::FallbackAttempt(attempt))
            }
            Err(error) => {
                match error {
                    SessionError::ClientDisconnect(_) => {}
                    SessionError::Backend(_)
                        if error.is_client_error() || error.is_local_pipe_error() => {}
                    SessionError::Backend(_) => state.unavailable_backends.suppress(backend_id),
                }
                Err(error)
            }
        }
    }

    async fn try_tls_backend_for_article(
        &self,
        provider: &crate::pool::DeadpoolConnectionProvider,
        backend: &ArticleBackend,
        request: &RequestContext,
        client_writer: &mut crate::session::ClientWriter,
        state: &mut ArticleAttemptState<'_>,
    ) -> Result<PassthroughDirectOutcome<'_>, SessionError> {
        let backend_id = backend.backend_id();
        let lookup_budget = state.lookup_budget;
        let retry_result = retry_once_if!(
            self.execute_tls_backend_attempt(
                provider,
                backend,
                request,
                client_writer.get_mut(),
                state.backend_connection,
                lookup_budget,
            )
            .await,
            |err| should_retry_same_backend(err, lookup_budget),
            client = self.client_addr,
            backend = backend_id.as_index()
        );
        self.finish_passthrough_direct_attempt(
            backend_id,
            request,
            state,
            retry_result,
            "TLS passthrough",
        )
    }

    async fn execute_tls_backend_attempt<W: AsyncWrite + Unpin>(
        &self,
        provider: &crate::pool::DeadpoolConnectionProvider,
        backend: &ArticleBackend,
        request: &RequestContext,
        client_write: &mut W,
        backend_connection: &mut Option<BackendLease>,
        lookup_budget: Option<ArticleLookupBudget>,
    ) -> Result<Result<PassthroughAttemptResult<'_>, SessionError>> {
        use crate::session::multiline_framing::{
            StatusLineDeadline, TlsForwardError, TlsForwardOutcome, TlsForwardRequest,
            forward_tls_passthrough_response,
        };

        let backend_id = backend.backend_id();
        let checkout_wait_deadline = Some(bounded_slot_wait_deadline(
            lookup_budget,
            crate::constants::timeout::ARTICLE_POOL_WAIT,
        ));
        let status_deadline = lookup_budget.map(ArticleLookupBudget::deadline);
        let mut conn = self
            .checkout_direct_backend_connection_with_wait_deadline(
                provider,
                backend_id,
                request,
                backend_connection,
                checkout_wait_deadline,
            )
            .await?;

        if conn.get().as_tls_stream().is_none()
            || conn.has_pending_bytes()
            || conn.is_borrowed_stateful()
        {
            let attempt = self
                .execute_and_read_response_with_deadline(
                    conn,
                    backend,
                    request,
                    StatusLineDeadline::from_now_within(status_deadline),
                )
                .await
                .map_err(|BackendReadAttemptError::Backend(e)| e)?;
            return Ok(Ok(PassthroughAttemptResult::FallbackAttempt(Box::new(
                attempt,
            ))));
        }

        let service_start = std::time::Instant::now();
        let sample_timing = should_sample_backend_timing();
        let start = sample_timing.then_some(service_start);

        if let Err(error) = request.send_to(conn.stream_mut()).await {
            conn.fail_backend();
            return Err(error.into());
        }
        self.metrics.record_command(backend_id);
        let after_send = start.map(|_| std::time::Instant::now());

        match forward_tls_passthrough_response(TlsForwardRequest {
            conn,
            writer: client_write,
            request,
            pool: &self.buffer_pool,
            backend_id,
            sample_timing,
            status_deadline: StatusLineDeadline::from_now_within(status_deadline),
        })
        .await
        {
            Ok(TlsForwardOutcome::Forwarded {
                conn,
                status_code,
                bytes_written,
                first_read_at,
            }) => {
                if let Err(io_err) = client_write.flush().await {
                    self.record_partial_transfer(
                        backend_id,
                        request.request_wire_len().as_u64(),
                        crate::session::response_transfer::TransferProgress::new(
                            crate::session::response_transfer::BackendBytesRead::new(bytes_written),
                            crate::session::response_transfer::ClientBytesWritten::new(
                                bytes_written,
                            ),
                        ),
                    );
                    return Ok(Err(self.handle_response_transfer_error_for_status(
                        conn,
                        backend_id,
                        request,
                        ResponseTransferError::from_client_write(io_err),
                        PipelineReusePolicy::SingleInFlight,
                        Some(status_code),
                    )));
                }
                if let (Some(start), Some(after_send), Some(first_read_at)) =
                    (start, after_send, first_read_at)
                {
                    let (ttfb, send, recv) = compute_timings(start, after_send, first_read_at);
                    self.record_timing_metrics(backend_id, ttfb, send, recv);
                }

                let metadata = self.record_passthrough_response_completion(
                    backend_id,
                    request,
                    status_code,
                    bytes_written,
                );
                self.record_user_command();
                self.release_or_reuse_connection_for_status(
                    conn,
                    backend_id,
                    request,
                    status_code,
                    Some(backend_connection),
                );

                Ok(Ok(PassthroughAttemptResult::Forwarded {
                    response: metadata,
                    service_duration: service_start.elapsed(),
                }))
            }
            Ok(TlsForwardOutcome::ArticleNotFound {
                conn,
                status_code,
                bytes_read,
            }) => {
                if let (Some(start), Some(after_send)) = (start, after_send) {
                    let (ttfb, send, recv) =
                        compute_timings(start, after_send, std::time::Instant::now());
                    self.record_timing_metrics(backend_id, ttfb, send, recv);
                }
                self.metrics.record_backend_transfer_bytes(
                    backend_id,
                    request.request_wire_len().as_u64(),
                    bytes_read,
                );
                if let Some(conn) = conn {
                    self.release_or_reuse_connection_for_status(
                        conn,
                        backend_id,
                        request,
                        status_code,
                        Some(backend_connection),
                    );
                }
                Ok(Ok(PassthroughAttemptResult::ArticleNotFound(status_code)))
            }
            Ok(TlsForwardOutcome::FallbackExchange(exchange)) => {
                let timings = start.zip(after_send).map(|(start, after_send)| {
                    compute_timings(start, after_send, std::time::Instant::now())
                });
                Ok(Ok(PassthroughAttemptResult::FallbackAttempt(Box::new(
                    PreparedBackendAttempt {
                        exchange,
                        timings,
                        service_start,
                    },
                ))))
            }
            Err(err) => match *err {
                TlsForwardError::BeforeClientDelivery {
                    conn,
                    error,
                    progress,
                } => {
                    self.metrics.record_backend_transfer_bytes(
                        backend_id,
                        request.request_wire_len().as_u64(),
                        progress.backend_bytes_read.as_u64(),
                    );
                    if let Some(conn) = conn {
                        conn.fail_backend();
                    }
                    Err(error)
                }
                TlsForwardError::AfterClientDelivery {
                    conn,
                    error,
                    progress,
                } => {
                    self.record_partial_transfer(
                        backend_id,
                        request.request_wire_len().as_u64(),
                        progress,
                    );
                    Ok(Err(self.handle_passthrough_response_transfer_error(
                        conn,
                        backend_id,
                        request,
                        error,
                        PipelineReusePolicy::SingleInFlight,
                    )))
                }
            },
        }
    }

    #[cfg(target_os = "linux")]
    async fn try_spliced_backend_for_article(
        &self,
        provider: &crate::pool::DeadpoolConnectionProvider,
        backend: &ArticleBackend,
        request: &RequestContext,
        client_writer: &mut crate::session::ClientWriter,
        state: &mut ArticleAttemptState<'_>,
    ) -> Result<PassthroughDirectOutcome<'_>, SessionError> {
        let backend_id = backend.backend_id();
        let lookup_budget = state.lookup_budget;
        let client_tcp = client_writer.as_tcp_stream();
        let retry_result = retry_once_if!(
            self.execute_spliced_backend_attempt(
                provider,
                backend,
                request,
                client_tcp,
                state.backend_connection,
                lookup_budget,
            )
            .await,
            |err| should_retry_same_backend(err, lookup_budget),
            client = self.client_addr,
            backend = backend_id.as_index()
        );
        self.finish_passthrough_direct_attempt(backend_id, request, state, retry_result, "Spliced")
    }

    #[cfg(target_os = "linux")]
    async fn execute_spliced_backend_attempt(
        &self,
        provider: &crate::pool::DeadpoolConnectionProvider,
        backend: &ArticleBackend,
        request: &RequestContext,
        client_tcp: &tokio::net::TcpStream,
        backend_connection: &mut Option<BackendLease>,
        lookup_budget: Option<ArticleLookupBudget>,
    ) -> Result<Result<PassthroughAttemptResult<'_>, SessionError>> {
        use crate::session::multiline_framing::{
            SplicedBackendCursor, SplicedForwardError, SplicedForwardOutcome,
            SplicedForwardRequest, StatusLineDeadline, forward_spliced_passthrough_response,
        };

        let backend_id = backend.backend_id();
        let checkout_wait_deadline = Some(bounded_slot_wait_deadline(
            lookup_budget,
            crate::constants::timeout::ARTICLE_POOL_WAIT,
        ));
        let status_deadline = lookup_budget.map(ArticleLookupBudget::deadline);
        let mut conn = self
            .checkout_direct_backend_connection_with_wait_deadline(
                provider,
                backend_id,
                request,
                backend_connection,
                checkout_wait_deadline,
            )
            .await?;

        let splice_pipe = if conn.get().as_tcp_stream().is_some() && !conn.has_pending_bytes() {
            self.buffer_pool.acquire_splice_pipe()
        } else {
            None
        };
        let Some(pipe) = splice_pipe else {
            let attempt = self
                .execute_and_read_response_with_deadline(
                    conn,
                    backend,
                    request,
                    StatusLineDeadline::from_now_within(status_deadline),
                )
                .await
                .map_err(|BackendReadAttemptError::Backend(e)| e)?;
            return Ok(Ok(PassthroughAttemptResult::FallbackAttempt(Box::new(
                attempt,
            ))));
        };

        let service_start = std::time::Instant::now();
        let sample_timing = should_sample_backend_timing();
        let start = sample_timing.then_some(service_start);

        if let Err(error) = request.send_to(conn.stream_mut()).await {
            self.buffer_pool.release_splice_pipe(pipe);
            conn.fail_backend();
            return Err(error.into());
        }
        self.metrics.record_command(backend_id);
        let after_send = start.map(|_| std::time::Instant::now());

        let cursor = SplicedBackendCursor::new(pipe);
        match forward_spliced_passthrough_response(SplicedForwardRequest {
            conn,
            client_tcp,
            request,
            pool: &self.buffer_pool,
            backend_id,
            cursor,
            sample_timing,
            status_deadline: StatusLineDeadline::from_now_within(status_deadline),
        })
        .await
        {
            Ok(SplicedForwardOutcome::Forwarded {
                conn,
                cursor,
                status_code,
                bytes_written,
                first_read_at,
                bytes_received,
            }) => {
                if let (Some(start), Some(after_send), Some(first_read_at)) =
                    (start, after_send, first_read_at)
                {
                    let (ttfb, send, recv) = compute_timings(start, after_send, first_read_at);
                    self.record_timing_metrics(backend_id, ttfb, send, recv);
                }

                let metadata = self.record_passthrough_response_completion_with_backend_bytes(
                    backend_id,
                    request,
                    status_code,
                    bytes_received,
                    bytes_written,
                );
                self.record_user_command();
                if cursor.is_empty() {
                    cursor.release_or_drop(&self.buffer_pool);
                    self.release_or_reuse_connection_for_status(
                        conn,
                        backend_id,
                        request,
                        status_code,
                        Some(backend_connection),
                    );
                } else {
                    warn!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        command_verb = ?request.verb(),
                        msg_id = ?request.message_id_value(),
                        remaining_bytes = cursor.remaining_bytes(),
                        "Spliced d=1 response left trailing backend bytes; retiring connection"
                    );
                    drop(cursor);
                    conn.fail_client();
                }

                Ok(Ok(PassthroughAttemptResult::Forwarded {
                    response: metadata,
                    service_duration: service_start.elapsed(),
                }))
            }
            Ok(SplicedForwardOutcome::FallbackExchange(exchange)) => {
                let timings = start.zip(after_send).map(|(start, after_send)| {
                    compute_timings(start, after_send, std::time::Instant::now())
                });
                Ok(Ok(PassthroughAttemptResult::FallbackAttempt(Box::new(
                    PreparedBackendAttempt {
                        exchange,
                        timings,
                        service_start,
                    },
                ))))
            }
            Err(err) => match *err {
                SplicedForwardError::BeforeClientDelivery {
                    conn,
                    error,
                    progress,
                } => {
                    self.metrics.record_backend_transfer_bytes(
                        backend_id,
                        request.request_wire_len().as_u64(),
                        progress.backend_bytes_read.as_u64(),
                    );
                    if let Some(conn) = conn {
                        conn.fail_backend();
                    }
                    Err(error)
                }
                SplicedForwardError::AfterClientDelivery {
                    conn,
                    error,
                    progress,
                } => {
                    self.record_partial_transfer(
                        backend_id,
                        request.request_wire_len().as_u64(),
                        progress,
                    );
                    Ok(Err(self.handle_passthrough_response_transfer_error(
                        conn,
                        backend_id,
                        request,
                        error,
                        PipelineReusePolicy::SingleInFlight,
                    )))
                }
            },
        }
    }

    fn record_passthrough_cache_action_and_metadata(
        &self,
        backend_id: BackendId,
        request: &RequestContext,
        status_code: StatusCode,
        wire_len: ResponseWireLen,
    ) -> RequestResponseMetadata {
        let article_request = crate::command::CommandHandler::article_lookup_request(request);
        let cache_action = determine_cache_action_for_request(
            article_request,
            status_code,
            self.cache.payload_policy(),
        );
        let params = ResponseWriteParams {
            request,
            article_request,
            status_code,
        };
        self.apply_cache_action(cache_action, params, backend_id, None);
        RequestResponseMetadata::new(status_code, wire_len)
    }

    fn record_partial_transfer(
        &self,
        backend_id: BackendId,
        request_wire_len: u64,
        progress: crate::session::response_transfer::TransferProgress,
    ) {
        let backend_bytes_read = progress.backend_bytes_read.as_u64();
        let client_bytes_written = progress.client_bytes_written.as_u64();
        if request_wire_len > 0 || backend_bytes_read > 0 {
            self.metrics.record_backend_transfer_bytes(
                backend_id,
                request_wire_len,
                backend_bytes_read,
            );
        }
        if request_wire_len > 0 || client_bytes_written > 0 {
            self.record_user_bytes_transferred(request_wire_len, client_bytes_written);
        }
    }

    fn record_passthrough_response_completion_with_backend_bytes(
        &self,
        backend_id: BackendId,
        request: &RequestContext,
        status_code: StatusCode,
        bytes_received: crate::session::response_transfer::BackendBytesRead,
        bytes_written: crate::session::response_transfer::ClientBytesWritten,
    ) -> RequestResponseMetadata {
        let metadata = self.record_passthrough_cache_action_and_metadata(
            backend_id,
            request,
            status_code,
            usize::try_from(bytes_written.as_u64())
                .unwrap_or(usize::MAX)
                .into(),
        );
        self.record_response_metrics_with_backend_bytes(
            backend_id,
            request,
            status_code,
            request.request_wire_len().as_u64(),
            bytes_received,
            bytes_written,
        );
        metadata
    }

    fn record_passthrough_response_completion(
        &self,
        backend_id: BackendId,
        request: &RequestContext,
        status_code: StatusCode,
        bytes_written: u64,
    ) -> RequestResponseMetadata {
        self.record_passthrough_response_completion_with_backend_bytes(
            backend_id,
            request,
            status_code,
            crate::session::response_transfer::BackendBytesRead::new(bytes_written),
            crate::session::response_transfer::ClientBytesWritten::new(bytes_written),
        )
    }

    fn record_already_sent_passthrough_completion_with_backend_bytes(
        &self,
        backend_id: BackendId,
        request: &mut RequestContext,
        status_code: StatusCode,
        bytes_received: crate::session::response_transfer::BackendBytesRead,
        bytes_written: crate::session::response_transfer::ClientBytesWritten,
        backend_to_client_bytes: &mut BackendToClientBytes,
    ) {
        let metadata = self.record_passthrough_response_completion_with_backend_bytes(
            backend_id,
            request,
            status_code,
            bytes_received,
            bytes_written,
        );
        request.record_backend_response(backend_id, metadata);
        *backend_to_client_bytes = backend_to_client_bytes.add(metadata.wire_len().get());
    }

    fn record_already_sent_passthrough_completion(
        &self,
        backend_id: BackendId,
        request: &mut RequestContext,
        status_code: StatusCode,
        bytes_written: u64,
        backend_to_client_bytes: &mut BackendToClientBytes,
    ) {
        self.record_already_sent_passthrough_completion_with_backend_bytes(
            backend_id,
            request,
            status_code,
            crate::session::response_transfer::BackendBytesRead::new(bytes_written),
            crate::session::response_transfer::ClientBytesWritten::new(bytes_written),
            backend_to_client_bytes,
        );
    }

    /// Record cache updates, response metadata, and batched metrics for a packed window.
    fn record_packed_window_completions(
        &self,
        backend_id: BackendId,
        batch: &mut crate::session::handlers::pipeline::RequestBatch,
        start_index: usize,
        responses: &[crate::session::multiline_framing::PackedWindowResponseMeta],
        backend_to_client_bytes: &mut BackendToClientBytes,
    ) {
        let mut total_cmd_bytes = 0u64;
        let mut total_resp_bytes = 0u64;
        let mut article_count = 0u64;
        let mut total_article_bytes = 0u64;

        for (offset, meta) in responses.iter().enumerate() {
            let request = batch.request_mut(start_index + offset);
            let metadata = self.record_passthrough_cache_action_and_metadata(
                backend_id,
                request,
                meta.status_code,
                meta.wire_len.into(),
            );

            let cmd_bytes = request.request_wire_len().as_u64();
            let resp_bytes = meta.wire_len as u64;
            total_cmd_bytes = total_cmd_bytes.saturating_add(cmd_bytes);
            total_resp_bytes = total_resp_bytes.saturating_add(resp_bytes);

            match determine_metrics_action_for_request(request, meta.status_code) {
                MetricsAction::Error4xx => self.metrics.record_error_4xx(backend_id),
                MetricsAction::Error5xx => self.metrics.record_error_5xx(backend_id),
                MetricsAction::Article => {
                    article_count += 1;
                    total_article_bytes = total_article_bytes.saturating_add(resp_bytes);
                }
                MetricsAction::None => {}
            }

            request.record_backend_response(backend_id, metadata);
            *backend_to_client_bytes = backend_to_client_bytes.add(metadata.wire_len().get());
        }

        if article_count > 0 {
            self.metrics
                .record_articles(backend_id, article_count, total_article_bytes);
        }
        self.metrics
            .record_backend_transfer_bytes(backend_id, total_cmd_bytes, total_resp_bytes);
        self.record_user_bytes_transferred(total_cmd_bytes, total_resp_bytes);
    }

    pub(super) async fn prepare_backend_attempt(
        &self,
        provider: &crate::pool::DeadpoolConnectionProvider,
        backend: &ArticleBackend,
        request: &RequestContext,
        state: &mut ArticleAttemptState<'_>,
        is_retry_attempt: bool,
    ) -> Result<Option<BackendAttemptOutcome<'_>>, SessionError> {
        let backend_id = backend.backend_id();
        let request_wire_len = request.request_wire_len().get();
        trace!(
            client = %self.client_addr,
            backend = backend_id.as_index(),
            command_verb = ?request.verb(),
            msg_id = ?request.message_id_value(),
            request_wire_len,
            "Preparing direct backend attempt"
        );
        let lookup_budget = state.lookup_budget;
        let outcome = match retry_once_if!(
            self.execute_backend_attempt(
                provider,
                backend,
                request,
                state.backend_connection,
                is_retry_attempt,
                lookup_budget,
            )
            .await,
            |err| should_retry_same_backend(err, lookup_budget),
            client = self.client_addr,
            backend = backend_id.as_index()
        ) {
            Ok(result) => result,
            Err(err) => {
                state.unavailable_backends.suppress(backend_id);
                debug!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    unavailable_backends = format_args!("{:08b}", state.unavailable_backends.bits()),
                    command_verb = ?request.verb(),
                    msg_id = ?request.message_id_value(),
                    error = %err,
                    "Backend attempt failed after retry; suppressing backend for this request"
                );
                return Ok(None);
            }
        };

        *state.client_to_backend_bytes = state.client_to_backend_bytes.add(request_wire_len);
        match outcome {
            BackendAttemptOutcome::Prepared(attempt) => Ok(self
                .finalize_prepared_backend_attempt(provider, backend_id, request, state, *attempt)
                .map(|attempt| BackendAttemptOutcome::Prepared(Box::new(attempt)))),
            missing @ BackendAttemptOutcome::StatProbeMissing(_) => Ok(Some(missing)),
        }
    }

    fn finalize_prepared_backend_attempt<'a>(
        &'a self,
        provider: &crate::pool::DeadpoolConnectionProvider,
        backend_id: BackendId,
        request: &RequestContext,
        state: &mut ArticleAttemptState<'_>,
        attempt: PreparedBackendAttempt<'a>,
    ) -> Option<PreparedBackendAttempt<'a>> {
        if let Some((ttfb, send, recv)) = attempt.timings {
            self.record_timing_metrics(backend_id, ttfb, send, recv);
        }

        let Some(status_code) = attempt.exchange.status_code() else {
            self.metrics.record_backend_transfer_bytes(
                backend_id,
                request.request_wire_len().as_u64(),
                attempt.exchange.received_len() as u64,
            );
            attempt.exchange.log_warnings(self.client_addr);
            trace!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?request.verb(),
                msg_id = ?request.message_id_value(),
                "Backend attempt read bytes but could not parse a status code"
            );
            let response = attempt.exchange.into_invalid_response();
            self.handle_invalid_backend_response(
                backend_id,
                InvalidBackendResponseContext {
                    provider,
                    request,
                    response,
                },
            );
            state.unavailable_backends.suppress(backend_id);
            return None;
        };

        trace!(
            client = %self.client_addr,
            backend = backend_id.as_index(),
            command_verb = ?request.verb(),
            msg_id = ?request.message_id_value(),
            status_code = status_code.as_u16(),
            backend_read_bytes = attempt.exchange.received_len(),
            availability_missing_bits = format_args!("{:08b}", state.availability.missing_bits()),
            "Backend attempt received classifiable response bytes"
        );

        Some(attempt)
    }

    fn handle_invalid_backend_response(
        &self,
        backend_id: BackendId,
        ctx: InvalidBackendResponseContext<'_>,
    ) {
        let InvalidBackendResponseContext {
            provider,
            request,
            response,
        } = ctx;
        let borrowed_stateful = response.is_borrowed_stateful();
        tracing::warn!(
            client = %self.client_addr,
            backend = ?backend_id,
            command_verb = ?request.verb(),
            borrowed_stateful,
            first_bytes_hex = %crate::session::backend::format_hex_preview(
                response.bytes(), 256
            ),
            first_bytes_utf8 = %String::from_utf8_lossy(response.bytes()),
            "Backend returned invalid/unparseable response"
        );
        if borrowed_stateful {
            response.fail_backend();
            return;
        }
        let request_kind = request.kind();
        let conn_for_salvage = response.into_connection_for_health_check();
        spawn_salvage_with_limit(
            &SALVAGE_SEMAPHORE,
            backend_id,
            request_kind,
            conn_for_salvage,
            provider,
        );
    }

    pub(super) async fn write_successful_backend_response<W>(
        &self,
        attempt: PreparedBackendAttempt<'_>,
        client_write: &mut W,
        context: ResponseWriteContext<'_>,
        backend_connection: Option<&mut Option<BackendLease>>,
    ) -> Result<RequestResponseMetadata, SessionError>
    where
        W: AsyncWrite + Unpin,
    {
        let PreparedBackendAttempt { mut exchange, .. } = attempt;
        let backend_id = exchange.backend_id();
        let observed_status = exchange.status_code();
        let backend_bytes = match exchange.receiving() {
            Ok(receiving) => receiving,
            Err(error) => {
                return Err(SessionError::from(error));
            }
        };
        let mut progress = crate::session::response_transfer::TransferProgress::default();
        let write_result = match self
            .write_response_to_client(
                client_write,
                backend_id,
                backend_bytes,
                context,
                &mut progress,
            )
            .await
        {
            Ok(result) => result,
            Err(e) => {
                self.record_partial_transfer(
                    backend_id,
                    context.request.request_wire_len().as_u64(),
                    progress,
                );
                return Err(self.handle_response_transfer_error_for_status(
                    exchange.into_connection_after_failure(),
                    backend_id,
                    context.request,
                    e,
                    PipelineReusePolicy::SingleInFlight,
                    observed_status,
                ));
            }
        };
        let ResponseWriteResult {
            status_code,
            bytes_written,
        } = write_result;
        let backend_bytes_read = progress.backend_bytes_read.max(
            crate::session::response_transfer::BackendBytesRead::new(bytes_written),
        );
        debug!(
            client = %self.client_addr,
            backend = backend_id.as_index(),
            command_verb = ?context.request.verb(),
            status_code = status_code.as_u16(),
            has_response_body = context.request.has_response_body(status_code),
            "Writing backend response to client"
        );
        if let Err(e) = client_write.flush().await {
            self.record_partial_transfer(
                backend_id,
                context.request.request_wire_len().as_u64(),
                crate::session::response_transfer::TransferProgress::new(
                    backend_bytes_read,
                    crate::session::response_transfer::ClientBytesWritten::new(bytes_written),
                ),
            );
            return Err(self.handle_response_transfer_error_for_status(
                exchange.into_connection(),
                backend_id,
                context.request,
                classify_response_write_err(e),
                PipelineReusePolicy::SingleInFlight,
                Some(status_code),
            ));
        }

        debug!(
            client = %self.client_addr,
            backend = backend_id.as_index(),
            msg_id = ?context.article_request,
            bytes_written,
            "Backend response write complete"
        );
        self.record_user_command();
        self.record_response_metrics_with_backend_bytes(
            backend_id,
            context.request,
            status_code,
            context.request.request_wire_len().as_u64(),
            backend_bytes_read,
            crate::session::response_transfer::ClientBytesWritten::new(bytes_written),
        );
        self.release_or_reuse_connection_for_status(
            exchange.into_connection(),
            backend_id,
            context.request,
            status_code,
            backend_connection,
        );

        Ok(RequestResponseMetadata::new(
            status_code,
            usize::try_from(bytes_written).unwrap_or(usize::MAX).into(),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PipelineReusePolicy {
    SingleInFlight,
    MultipleInFlight,
    RetireSessionFatal,
}

pub(super) struct AlreadySentRequestContext<'a> {
    pub backend: &'a ArticleBackend,
    pub request: &'a mut RequestContext,
    pub availability: &'a mut crate::cache::ArticleAvailability,
    pub backend_to_client_bytes: &'a mut BackendToClientBytes,
    pub reuse_policy: PipelineReusePolicy,
}

pub(super) struct PackedWindowForwardContext<'a> {
    pub backend: &'a ArticleBackend,
    pub batch: &'a mut super::pipeline::RequestBatch,
    pub start_index: usize,
    pub consecutive_sent: usize,
    pub in_flight: usize,
    pub first_availability: &'a mut crate::cache::ArticleAvailability,
    pub backend_to_client_bytes: &'a mut BackendToClientBytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatProbeCompletion {
    Clean {
        status_code: StatusCode,
        reply_bytes: u64,
    },
    Retired {
        status_code: Option<StatusCode>,
        reply_bytes: u64,
    },
    Failed,
}

impl StatProbeCompletion {
    const fn clean_status(self) -> Option<StatusCode> {
        match self {
            Self::Clean { status_code, .. } => Some(status_code),
            Self::Retired { .. } | Self::Failed => None,
        }
    }

    const fn authoritative_missing_status(self) -> Option<StatusCode> {
        match self {
            Self::Clean { status_code, .. }
            | Self::Retired {
                status_code: Some(status_code),
                ..
            } if status_code.as_u16() == crate::protocol::codes::NO_SUCH_ARTICLE_ID => {
                Some(status_code)
            }
            Self::Clean { .. } | Self::Retired { .. } | Self::Failed => None,
        }
    }

    fn record_backend_metrics(
        self,
        metrics: &crate::metrics::MetricsCollector,
        backend_id: BackendId,
        stat_request: &RequestContext,
    ) {
        let cmd_bytes = stat_request.request_wire_len().as_u64();
        match self {
            Self::Clean {
                status_code,
                reply_bytes,
            } => {
                super::record_backend_command_execution_metrics(
                    metrics,
                    backend_id,
                    stat_request,
                    Some(status_code),
                    cmd_bytes,
                    reply_bytes,
                );
            }
            Self::Retired {
                status_code,
                reply_bytes,
            } => {
                super::record_backend_command_execution_metrics(
                    metrics,
                    backend_id,
                    stat_request,
                    status_code,
                    cmd_bytes,
                    reply_bytes,
                );
            }
            Self::Failed => {}
        }
    }
}

async fn complete_stat_probe(
    exchange: crate::session::backend::BackendResponseExchange<'_>,
) -> StatProbeCompletion {
    let status_code = exchange.status_code();
    let Ok(crate::session::backend::ObservedExchange {
        mut conn,
        wire_len: reply_bytes,
    }) = exchange.observe_and_reuse().await
    else {
        return StatProbeCompletion::Failed;
    };
    let Some(status) =
        status_code.filter(|status| !status.is_continuation() && !status.is_session_fatal())
    else {
        conn.fail_backend();
        return StatProbeCompletion::Retired {
            status_code,
            reply_bytes,
        };
    };
    if conn.has_pending_bytes() || conn.has_tls_buffered_plaintext() {
        conn.fail_client();
        return StatProbeCompletion::Retired {
            status_code: Some(status),
            reply_bytes,
        };
    }
    conn.complete_success();
    StatProbeCompletion::Clean {
        status_code: status,
        reply_bytes,
    }
}

impl ClientSession {
    fn already_sent_transfer_error(
        &self,
        conn: crate::pool::ConnectionGuard,
        backend_id: BackendId,
        request: &RequestContext,
        error: ResponseTransferError,
        reuse_policy: PipelineReusePolicy,
    ) -> AlreadySentResponseError {
        AlreadySentResponseError::Transfer(self.handle_response_transfer_error_with_policy(
            conn,
            backend_id,
            request,
            error,
            reuse_policy,
        ))
    }

    fn handle_passthrough_response_transfer_error(
        &self,
        conn: crate::pool::ConnectionGuard,
        backend_id: BackendId,
        request: &RequestContext,
        error: ResponseTransferError,
        reuse_policy: PipelineReusePolicy,
    ) -> SessionError {
        match error {
            error if error.is_local_pipe_error() => {
                debug!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    command_verb = ?request.verb(),
                    error = %error,
                    "Local splice-pipe error mid-passthrough; retiring backend connection without cooldown"
                );
                conn.fail_client();
                SessionError::from(error)
            }
            ResponseTransferError::ClientDisconnect(_) | ResponseTransferError::ClientWrite(_)
                if !conn.response_is_complete()
                    && !matches!(reuse_policy, PipelineReusePolicy::RetireSessionFatal) =>
            {
                debug!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    command_verb = ?request.verb(),
                    error = %error,
                    "Client write/disconnect mid-passthrough; retiring incomplete backend connection without cooldown"
                );
                conn.fail_client();
                SessionError::from(error)
            }
            other => self.handle_response_transfer_error_with_policy(
                conn,
                backend_id,
                request,
                other,
                reuse_policy,
            ),
        }
    }

    fn handle_response_transfer_error_for_status(
        &self,
        conn: crate::pool::ConnectionGuard,
        backend_id: BackendId,
        request: &RequestContext,
        error: ResponseTransferError,
        reuse_policy: PipelineReusePolicy,
        status_code: Option<StatusCode>,
    ) -> SessionError {
        if status_code.is_some_and(StatusCode::is_session_fatal) {
            warn!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?request.verb(),
                status_code = status_code.map(StatusCode::into_inner),
                error = %error,
                "Response write error followed session-fatal backend reply; retiring connection"
            );
            conn.fail_backend();
            return SessionError::from(error);
        }
        self.handle_response_transfer_error_with_policy(
            conn,
            backend_id,
            request,
            error,
            reuse_policy,
        )
    }

    fn handle_response_transfer_error_with_policy(
        &self,
        mut conn: crate::pool::ConnectionGuard,
        backend_id: BackendId,
        request: &RequestContext,
        error: ResponseTransferError,
        reuse_policy: PipelineReusePolicy,
    ) -> SessionError {
        let reuse = crate::session::response_transfer::connection_reuse_after_response(&conn);
        match error.pool_fate(reuse) {
            BackendConnectionOutcome::Failed => {
                if error.is_local_pipe_error()
                    || (!matches!(reuse_policy, PipelineReusePolicy::RetireSessionFatal)
                        && matches!(
                            error,
                            ResponseTransferError::ClientDisconnect(_)
                                | ResponseTransferError::ClientWrite(_)
                        ))
                {
                    debug!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        command_verb = ?request.verb(),
                        error = %error,
                        "Non-backend transfer error on incomplete response; retiring connection without cooldown"
                    );
                    conn.fail_client();
                } else {
                    warn!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        command_verb = ?request.verb(),
                        error = %error,
                        "Response write error, removing connection from pool"
                    );
                    self.metrics.record_error(backend_id);
                    self.record_user_error();
                    conn.fail_backend();
                }
            }
            BackendConnectionOutcome::Dirty => {
                let ResponseConnectionReuse::QueuedBytes { len } = reuse else {
                    unreachable!("dirty backend fate requires queued bytes");
                };
                if matches!(reuse_policy, PipelineReusePolicy::RetireSessionFatal) {
                    warn!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        command_verb = ?request.verb(),
                        queued_bytes = len,
                        "Response write error in session-fatal batch left queued bytes; retiring connection"
                    );
                    conn.fail_backend();
                } else {
                    warn!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        command_verb = ?request.verb(),
                        queued_bytes = len,
                        "Response write left queued backend bytes; retiring connection"
                    );
                    conn.fail_client();
                }
            }
            BackendConnectionOutcome::Healthy => match reuse_policy {
                PipelineReusePolicy::RetireSessionFatal => {
                    warn!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        command_verb = ?request.verb(),
                        "Response write error in session-fatal batch; retiring connection"
                    );
                    conn.fail_backend();
                }
                PipelineReusePolicy::MultipleInFlight => {
                    debug!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        command_verb = ?request.verb(),
                        "Response write error leaves pipelined requests in flight; retiring connection"
                    );
                    conn.fail_client();
                }
                PipelineReusePolicy::SingleInFlight => {
                    debug!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        command_verb = ?request.verb(),
                        "Response write error left backend connection reusable; releasing it back to pool"
                    );
                    conn.mark_response_complete();
                    conn.complete_success();
                }
            },
        }

        SessionError::from(error)
    }

    fn release_or_reuse_connection_for_status(
        &self,
        conn: crate::pool::ConnectionGuard,
        backend_id: BackendId,
        request: &RequestContext,
        status_code: StatusCode,
        backend_connection: Option<&mut Option<BackendLease>>,
    ) {
        if status_code.is_session_fatal() {
            warn!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?request.verb(),
                status_code = status_code.as_u16(),
                "Backend returned session-fatal status code; retiring connection"
            );
            conn.fail_backend();
            return;
        }
        self.release_or_reuse_connection(conn, backend_id, request, backend_connection);
    }

    pub(super) fn release_or_reuse_connection(
        &self,
        mut conn: crate::pool::ConnectionGuard,
        backend_id: BackendId,
        request: &RequestContext,
        backend_connection: Option<&mut Option<BackendLease>>,
    ) {
        if conn.has_tls_buffered_plaintext() {
            warn!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?request.verb(),
                msg_id = ?request.message_id_value(),
                connection_type = conn.connection_type(),
                "Direct per-command TLS response left buffered backend plaintext; retiring connection"
            );
            conn.fail_client();
            return;
        }
        let reuse = crate::session::response_transfer::connection_reuse_after_response(&conn);
        match reuse.pool_fate() {
            BackendConnectionOutcome::Dirty => {
                let ResponseConnectionReuse::QueuedBytes { len } =
                    crate::session::response_transfer::connection_reuse_after_response(&conn)
                else {
                    unreachable!("dirty backend fate requires queued bytes");
                };
                warn!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    command_verb = ?request.verb(),
                    msg_id = ?request.message_id_value(),
                    connection_type = conn.connection_type(),
                    pending_bytes = conn.pending_bytes_len(),
                    queued_bytes = len,
                    "Direct per-command response left queued backend bytes; retiring connection"
                );
                conn.fail_client();
            }
            BackendConnectionOutcome::Healthy => {
                if let Some(slot) = backend_connection
                    && slot.is_none()
                    && !conn.is_borrowed_stateful()
                {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        let status = conn.provider_status_counts();
                        debug!(
                            client = %self.client_addr,
                            backend = backend_id.as_index(),
                            command_verb = ?request.verb(),
                            msg_id = ?request.message_id_value(),
                            connection_type = conn.connection_type(),
                            pending_bytes = conn.pending_bytes_len(),
                            pool = %conn.provider_name(),
                            pool_available = status.available,
                            pool_size = status.size,
                            pool_max_size = status.max_size,
                            pool_waiting = status.waiting,
                            "Direct per-command response finished cleanly; keeping backend connection for this client batch"
                        );
                    }
                    *slot = Some(BackendLease::new(backend_id, conn));
                } else {
                    debug!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        command_verb = ?request.verb(),
                        msg_id = ?request.message_id_value(),
                        connection_type = conn.connection_type(),
                        pending_bytes = conn.pending_bytes_len(),
                        "Direct per-command response finished cleanly; releasing backend connection"
                    );
                    conn.complete_success();
                }
            }
            BackendConnectionOutcome::Failed => {
                warn!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    command_verb = ?request.verb(),
                    msg_id = ?request.message_id_value(),
                    "Refusing to reuse an incomplete backend response"
                );
                conn.fail_backend();
            }
        }
    }

    async fn checkout_traced_connection(
        &self,
        provider: &crate::pool::DeadpoolConnectionProvider,
        backend_id: crate::types::BackendId,
        request: &RequestContext,
        reason: &'static str,
        wait_deadline: Option<tokio::time::Instant>,
    ) -> Result<crate::pool::ConnectionGuard> {
        if tracing::enabled!(tracing::Level::TRACE) {
            let checkout_status = provider.status_counts();
            trace!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?request.verb(),
                msg_id = ?request.message_id_value(),
                pool = %provider.name(),
                pool_available = checkout_status.available,
                pool_size = checkout_status.size,
                pool_max_size = checkout_status.max_size,
                pool_waiting = checkout_status.waiting,
                "{reason}"
            );
        }
        let conn = provider
            .checkout_connection_guard_for_request_with_wait_deadline(request, wait_deadline)
            .await?
            .activate();
        if tracing::enabled!(tracing::Level::TRACE) {
            let checkout_status = provider.status_counts();
            trace!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?request.verb(),
                msg_id = ?request.message_id_value(),
                pool = %provider.name(),
                pool_available = checkout_status.available,
                pool_size = checkout_status.size,
                pool_max_size = checkout_status.max_size,
                pool_waiting = checkout_status.waiting,
                connection_type = conn.connection_type(),
                pending_bytes = conn.pending_bytes_len(),
                "Pool checkout succeeded for direct backend attempt"
            );
        }
        Ok(conn)
    }

    #[cfg(test)]
    pub(super) async fn checkout_direct_backend_connection(
        &self,
        provider: &crate::pool::DeadpoolConnectionProvider,
        backend_id: crate::types::BackendId,
        request: &RequestContext,
        backend_connection: &mut Option<BackendLease>,
    ) -> Result<crate::pool::ConnectionGuard> {
        self.checkout_direct_backend_connection_with_wait_deadline(
            provider,
            backend_id,
            request,
            backend_connection,
            None,
        )
        .await
    }

    pub(super) async fn checkout_direct_backend_connection_with_wait_deadline(
        &self,
        provider: &crate::pool::DeadpoolConnectionProvider,
        backend_id: crate::types::BackendId,
        request: &RequestContext,
        backend_connection: &mut Option<BackendLease>,
        wait_deadline: Option<tokio::time::Instant>,
    ) -> Result<crate::pool::ConnectionGuard> {
        if tracing::enabled!(tracing::Level::DEBUG) {
            let checkout_status = provider.status_counts();
            debug!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?request.verb(),
                msg_id = ?request.message_id_value(),
                pool = %provider.name(),
                pool_available = checkout_status.available,
                pool_size = checkout_status.size,
                pool_max_size = checkout_status.max_size,
                pool_waiting = checkout_status.waiting,
                "Starting pool checkout for direct backend attempt"
            );
        }
        let guard = match backend_connection.take() {
            Some(BackendLease {
                backend_id: cached_backend_id,
                connection: mut guard,
                reuse,
            }) if cached_backend_id == backend_id => {
                if !self.cached_batch_connection_is_healthy(&mut guard, backend_id, request) {
                    guard.fail_backend();
                    self.checkout_traced_connection(
                        provider,
                        backend_id,
                        request,
                        "Requesting pooled connection after retiring unhealthy cached batch connection",
                        wait_deadline,
                    )
                    .await?
                } else if reuse == super::BatchLeaseReuse::PreferIdlePool && {
                    let checkout_status = provider.status_counts();
                    checkout_status.available > 0 || checkout_status.size < checkout_status.max_size
                } {
                    debug!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        command_verb = ?request.verb(),
                        msg_id = ?request.message_id_value(),
                        pool = %provider.name(),
                        connection_type = guard.connection_type(),
                        pending_bytes = guard.pending_bytes_len(),
                        "Using idle pool capacity before reusing cached batch connection"
                    );
                    *backend_connection = Some(BackendLease {
                        backend_id: cached_backend_id,
                        connection: guard,
                        reuse,
                    });
                    match provider.try_checkout_connection_guard().await {
                        Ok(conn) => conn.activate(),
                        Err(err) => {
                            debug!(
                                client = %self.client_addr,
                                backend = backend_id.as_index(),
                                command_verb = ?request.verb(),
                                msg_id = ?request.message_id_value(),
                                error = %err,
                                "Idle pool checkout failed; falling back to cached batch connection"
                            );
                            backend_connection
                                .take()
                                .expect("cached backend connection should be present for fallback reuse")
                                .connection
                        }
                    }
                } else {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        let checkout_status = provider.status_counts();
                        debug!(
                            client = %self.client_addr,
                            backend = backend_id.as_index(),
                            command_verb = ?request.verb(),
                            msg_id = ?request.message_id_value(),
                            pool = %provider.name(),
                            pool_available = checkout_status.available,
                            pool_size = checkout_status.size,
                            pool_max_size = checkout_status.max_size,
                            pool_waiting = checkout_status.waiting,
                            connection_type = guard.connection_type(),
                            pending_bytes = guard.pending_bytes_len(),
                            "Reusing cached batch connection for direct backend attempt"
                        );
                    }
                    guard
                }
            }
            Some(cached) => {
                let BackendLease {
                    backend_id: cached_backend_id,
                    connection: cached_conn,
                    ..
                } = cached;
                trace!(
                    client = %self.client_addr,
                    cached_backend = cached_backend_id.as_index(),
                    backend = backend_id.as_index(),
                    command_verb = ?request.verb(),
                    msg_id = ?request.message_id_value(),
                    connection_type = cached_conn.connection_type(),
                    pending_bytes = cached_conn.pending_bytes_len(),
                    "Releasing cached backend connection before switching backend"
                );
                cached_conn.complete_success();
                self.checkout_traced_connection(
                    provider,
                    backend_id,
                    request,
                    "Requesting pooled connection after backend switch",
                    wait_deadline,
                )
                .await?
            }
            None => {
                self.checkout_traced_connection(
                    provider,
                    backend_id,
                    request,
                    "Requesting pooled connection",
                    wait_deadline,
                )
                .await?
            }
        };
        Ok(guard)
    }

    /// Execute a single backend attempt and retain its response with its guard.
    ///
    /// The returned owner is the only value that can continue, observe, or
    /// forward this response; callers cannot bind a response read to another
    /// connection after the fact. On error, the connection is removed from the
    /// pool before returning.
    async fn execute_backend_attempt(
        &self,
        provider: &crate::pool::DeadpoolConnectionProvider,
        backend: &ArticleBackend,
        request: &RequestContext,
        backend_connection: &mut Option<BackendLease>,
        stat_probe_retry_only: bool,
        lookup_budget: Option<ArticleLookupBudget>,
    ) -> Result<BackendAttemptOutcome<'_>> {
        let backend_id = backend.backend_id();
        let checkout_wait_deadline = Some(bounded_slot_wait_deadline(
            lookup_budget,
            crate::constants::timeout::ARTICLE_POOL_WAIT,
        ));
        let status_deadline = lookup_budget.map(ArticleLookupBudget::deadline);
        let guard = self
            .checkout_direct_backend_connection_with_wait_deadline(
                provider,
                backend_id,
                request,
                backend_connection,
                checkout_wait_deadline,
            )
            .await?;
        trace!(
            client = %self.client_addr,
            backend = backend_id.as_index(),
            command_verb = ?request.verb(),
            msg_id = ?request.message_id_value(),
            connection_type = guard.connection_type(),
            pending_bytes = guard.pending_bytes_len(),
            "Sending request to backend and waiting for classifiable response bytes"
        );
        if Self::should_use_stat_missing_probe(provider, request, stat_probe_retry_only)
            && let Some(stat_request) = Self::stat_probe_request(request)
        {
            debug!(
                client = %self.client_addr,
                backend = backend.backend_id().as_index(),
                command_verb = ?request.verb(),
                msg_id = ?request.message_id_value(),
                "Running STAT miss probe before backend article fetch"
            );

            let probe = self
                .execute_and_read_response_with_deadline(
                    guard,
                    backend,
                    &stat_request,
                    crate::session::multiline_framing::StatusLineDeadline::from_now_within(
                        status_deadline,
                    ),
                )
                .await
                .map_err(|BackendReadAttemptError::Backend(e)| e)?;
            let probe_status = probe.exchange.status_code();
            let probe_initial_bytes = probe.exchange.received_len() as u64;
            let stat_cmd_bytes = stat_request.request_wire_len().as_u64();
            let crate::session::backend::ObservedExchange {
                conn: mut guard,
                wire_len: probe_reply_bytes,
            } = match probe.observe().await {
                Ok(observed) => observed,
                Err(err) => {
                    self.metrics.record_backend_transfer_bytes(
                        backend_id,
                        stat_cmd_bytes,
                        probe_initial_bytes,
                    );
                    return Err(err.into());
                }
            };
            match probe_status {
                Some(status) => {
                    super::record_backend_response_metrics(
                        &self.metrics,
                        backend_id,
                        &stat_request,
                        status,
                        stat_cmd_bytes,
                        probe_reply_bytes,
                    );
                }
                None => {
                    self.metrics.record_backend_transfer_bytes(
                        backend_id,
                        stat_cmd_bytes,
                        probe_reply_bytes,
                    );
                }
            }
            let has_trailing_bytes =
                guard.has_pending_bytes() || guard.has_tls_buffered_plaintext();
            let Some(status) = probe_status
                .filter(|status| !status.is_continuation() && !status.is_session_fatal())
            else {
                guard.fail_backend();
                anyhow::bail!(
                    "STAT miss probe returned unexpected status ({probe_status:?}) before ARTICLE send"
                );
            };
            if let Ok(missing) = AuthoritativeArticleMissing::from_status_code(*backend, status) {
                debug!(
                    client = %self.client_addr,
                    backend = backend.backend_id().as_index(),
                    command_verb = ?request.verb(),
                    msg_id = ?request.message_id_value(),
                    dirty = has_trailing_bytes,
                    "STAT miss probe returned 430; skipping backend article fetch"
                );
                if has_trailing_bytes {
                    guard.fail_client();
                } else {
                    self.release_or_reuse_connection(
                        guard,
                        backend_id,
                        &stat_request,
                        Some(backend_connection),
                    );
                }
                return Ok(BackendAttemptOutcome::StatProbeMissing(missing));
            }
            if has_trailing_bytes {
                guard.fail_client();
                anyhow::bail!("STAT miss probe left trailing backend bytes before ARTICLE send");
            }
            let attempt = self
                .execute_and_read_response_with_deadline(
                    guard,
                    backend,
                    request,
                    crate::session::multiline_framing::StatusLineDeadline::from_now_within(
                        status_deadline,
                    ),
                )
                .await
                .map_err(|BackendReadAttemptError::Backend(e)| e)?;
            return Ok(BackendAttemptOutcome::Prepared(Box::new(attempt)));
        }

        let attempt = self
            .execute_and_read_response_with_deadline(
                guard,
                backend,
                request,
                crate::session::multiline_framing::StatusLineDeadline::from_now_within(
                    status_deadline,
                ),
            )
            .await
            .map_err(|BackendReadAttemptError::Backend(e)| e)?;
        Ok(BackendAttemptOutcome::Prepared(Box::new(attempt)))
    }

    /// Execute a command and classify its response while retaining the guard
    /// that supplied the bytes in the same owner, bounding the status-line read
    /// by `status_deadline`.
    async fn execute_and_read_response_with_deadline(
        &self,
        conn: crate::pool::ConnectionGuard,
        backend: &ArticleBackend,
        request: &RequestContext,
        status_deadline: crate::session::multiline_framing::StatusLineDeadline,
    ) -> Result<PreparedBackendAttempt<'_>, BackendReadAttemptError> {
        let backend_id = backend.backend_id();
        let service_start = std::time::Instant::now();

        let buffer = self.buffer_pool.acquire();
        let result = if should_sample_backend_timing() {
            match backend::execute_request_exchange_timed_with_deadline(
                conn,
                request,
                buffer,
                &self.buffer_pool,
                backend_id,
                status_deadline,
            )
            .await
            {
                Ok((exchange, ttfb, send, recv)) => {
                    self.metrics.record_command(backend_id);
                    (exchange, Some((ttfb, send, recv)))
                }
                Err(err) => {
                    let bytes_read =
                        crate::session::multiline_framing::status_line_bytes_read(&err);
                    if bytes_read > 0 {
                        self.metrics.record_command(backend_id);
                        self.metrics.record_backend_transfer_bytes(
                            backend_id,
                            request.request_wire_len().as_u64(),
                            bytes_read,
                        );
                    }
                    return Err(BackendReadAttemptError::Backend(err));
                }
            }
        } else {
            match backend::execute_request_exchange_with_deadline(
                conn,
                request,
                buffer,
                &self.buffer_pool,
                backend_id,
                status_deadline,
            )
            .await
            {
                Ok(exchange) => {
                    self.metrics.record_command(backend_id);
                    (exchange, None)
                }
                Err(err) => {
                    let bytes_read =
                        crate::session::multiline_framing::status_line_bytes_read(&err);
                    if bytes_read > 0 {
                        self.metrics.record_command(backend_id);
                        self.metrics.record_backend_transfer_bytes(
                            backend_id,
                            request.request_wire_len().as_u64(),
                            bytes_read,
                        );
                    }
                    return Err(BackendReadAttemptError::Backend(err));
                }
            }
        };
        debug!(
            client = %self.client_addr,
            backend = backend_id.as_index(),
            command_verb = ?request.verb(),
            msg_id = ?request.message_id_value(),
            "Backend response classification completed for direct attempt"
        );

        let (exchange, timings) = result;
        Ok(PreparedBackendAttempt {
            exchange,
            timings,
            service_start,
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn forward_spliced_response_for_already_sent_request(
        &self,
        conn: crate::pool::ConnectionGuard,
        client_writer: &mut crate::session::ClientWriter,
        cursor: crate::session::multiline_framing::SplicedBackendCursor,
        context: AlreadySentRequestContext<'_>,
    ) -> Result<
        (
            crate::pool::ConnectionGuard,
            Option<crate::session::multiline_framing::SplicedBackendCursor>,
        ),
        AlreadySentResponseError,
    > {
        use crate::session::multiline_framing::{
            SplicedForwardError, SplicedForwardOutcome, SplicedForwardRequest, StatusLineDeadline,
            forward_spliced_passthrough_response,
        };

        let backend_id = context.backend.backend_id();
        let reuse_policy = context.reuse_policy;
        let client_tcp = client_writer.as_tcp_stream();

        match forward_spliced_passthrough_response(SplicedForwardRequest {
            conn,
            client_tcp,
            request: context.request,
            pool: &self.buffer_pool,
            backend_id,
            cursor,
            sample_timing: false,
            status_deadline: StatusLineDeadline::default_backend_read(),
        })
        .await
        {
            Ok(SplicedForwardOutcome::Forwarded {
                conn,
                cursor,
                status_code,
                bytes_written,
                bytes_received,
                ..
            }) => {
                self.record_already_sent_passthrough_completion_with_backend_bytes(
                    backend_id,
                    context.request,
                    status_code,
                    bytes_received,
                    bytes_written,
                    context.backend_to_client_bytes,
                );
                Ok((conn, Some(cursor)))
            }
            Ok(SplicedForwardOutcome::FallbackExchange(exchange)) => self
                .complete_already_sent_exchange(exchange, client_writer.get_mut(), context)
                .await
                .map(|conn| (conn, None)),
            Err(err) => match *err {
                SplicedForwardError::BeforeClientDelivery {
                    conn,
                    error,
                    progress,
                } => {
                    // `cmd_bytes` is charged once by `retry_window_sequentially_from`.
                    if progress.backend_bytes_read.as_u64() > 0 {
                        self.metrics.record_backend_transfer_bytes(
                            backend_id,
                            0,
                            progress.backend_bytes_read.as_u64(),
                        );
                    }
                    if let Some(conn) = conn {
                        conn.fail_backend();
                    }
                    Err(AlreadySentResponseError::Read(error))
                }
                SplicedForwardError::AfterClientDelivery {
                    conn,
                    error,
                    progress,
                } => {
                    self.record_partial_transfer(
                        backend_id,
                        context.request.request_wire_len().as_u64(),
                        progress,
                    );
                    Err(AlreadySentResponseError::Transfer(
                        self.handle_passthrough_response_transfer_error(
                            conn,
                            backend_id,
                            context.request,
                            error,
                            reuse_policy,
                        ),
                    ))
                }
            },
        }
    }

    pub(super) async fn forward_response_for_already_sent_request<W>(
        &self,
        conn: crate::pool::ConnectionGuard,
        client_write: &mut W,
        context: AlreadySentRequestContext<'_>,
    ) -> Result<Option<crate::pool::ConnectionGuard>, AlreadySentResponseError>
    where
        W: AsyncWrite + Unpin,
    {
        let backend_id = context.backend.backend_id();
        if !self.cache.stores_payload_responses()
            && conn.get().as_tls_stream().is_some()
            && !conn.has_pending_bytes()
            && !conn.is_borrowed_stateful()
        {
            use crate::session::multiline_framing::{
                StatusLineDeadline, TlsForwardError, TlsForwardOutcome, TlsForwardRequest,
                forward_tls_passthrough_response,
            };

            let reuse_policy = context.reuse_policy;
            return match forward_tls_passthrough_response(TlsForwardRequest {
                conn,
                writer: client_write,
                request: context.request,
                pool: &self.buffer_pool,
                backend_id,
                sample_timing: false,
                status_deadline: StatusLineDeadline::default_backend_read(),
            })
            .await
            {
                Ok(TlsForwardOutcome::Forwarded {
                    conn,
                    status_code,
                    bytes_written,
                    ..
                }) => {
                    self.record_already_sent_passthrough_completion(
                        backend_id,
                        context.request,
                        status_code,
                        bytes_written,
                        context.backend_to_client_bytes,
                    );
                    Ok(Some(conn))
                }
                Ok(TlsForwardOutcome::ArticleNotFound {
                    conn,
                    status_code,
                    bytes_read,
                }) => {
                    self.metrics.record_backend_transfer_bytes(
                        backend_id,
                        context.request.request_wire_len().as_u64(),
                        bytes_read,
                    );
                    if let Ok(missing) =
                        AuthoritativeArticleMissing::from_status_code(*context.backend, status_code)
                    {
                        self.record_authoritative_missing_for_request(
                            &missing,
                            context.request,
                            context.availability,
                        )
                        .await;
                    }
                    let write_result = match self
                        .send_430_to_client(client_write, context.backend_to_client_bytes)
                        .await
                    {
                        Ok(()) => client_write.flush().await,
                        Err(error) => Err(error),
                    };
                    if let Err(error) = write_result {
                        let transfer_error = ResponseTransferError::from_client_write(error);
                        if let Some(conn) = conn {
                            return Err(self.already_sent_transfer_error(
                                conn,
                                backend_id,
                                context.request,
                                transfer_error,
                                reuse_policy,
                            ));
                        }
                        return Err(AlreadySentResponseError::Transfer(SessionError::from(
                            transfer_error,
                        )));
                    }
                    self.record_user_bytes_transferred(
                        context.request.request_wire_len().as_u64(),
                        crate::protocol::NO_SUCH_ARTICLE.len() as u64,
                    );
                    Ok(conn)
                }
                Ok(TlsForwardOutcome::FallbackExchange(exchange)) => self
                    .complete_already_sent_exchange(exchange, client_write, context)
                    .await
                    .map(Some),
                Err(err) => match *err {
                    TlsForwardError::BeforeClientDelivery {
                        conn,
                        error,
                        progress,
                    } => {
                        // `cmd_bytes` is charged once by `retry_window_sequentially_from`.
                        if progress.backend_bytes_read.as_u64() > 0 {
                            self.metrics.record_backend_transfer_bytes(
                                backend_id,
                                0,
                                progress.backend_bytes_read.as_u64(),
                            );
                        }
                        if let Some(conn) = conn {
                            conn.fail_backend();
                        }
                        Err(AlreadySentResponseError::Read(error))
                    }
                    TlsForwardError::AfterClientDelivery {
                        conn,
                        error,
                        progress,
                    } => {
                        self.record_partial_transfer(
                            backend_id,
                            context.request.request_wire_len().as_u64(),
                            progress,
                        );
                        Err(AlreadySentResponseError::Transfer(
                            self.handle_passthrough_response_transfer_error(
                                conn,
                                backend_id,
                                context.request,
                                error,
                                reuse_policy,
                            ),
                        ))
                    }
                },
            };
        }

        let exchange = backend::read_exchange_for_already_sent_request(
            conn,
            context.request,
            &self.buffer_pool,
            backend_id,
        )
        .await
        .map_err(AlreadySentResponseError::Read)?;
        self.complete_already_sent_exchange(exchange, client_write, context)
            .await
            .map(Some)
    }

    pub(super) async fn forward_packed_window_responses<W>(
        &self,
        conn: crate::pool::ConnectionGuard,
        client_write: &mut W,
        context: PackedWindowForwardContext<'_>,
    ) -> Result<(crate::pool::ConnectionGuard, usize), AlreadySentResponseError>
    where
        W: AsyncWrite + Unpin,
    {
        let PackedWindowForwardContext {
            backend,
            batch,
            start_index,
            consecutive_sent,
            in_flight,
            first_availability,
            backend_to_client_bytes,
        } = context;
        let backend_id = backend.backend_id();
        let outcome = backend::read_packed_window_responses(
            conn,
            consecutive_sent,
            |offset| batch.context(start_index + offset).request(),
            &self.buffer_pool,
            backend_id,
        )
        .await
        .map_err(AlreadySentResponseError::Read)?;

        match outcome {
            backend::PackedWindowReadOutcome::SingleExchange(exchange) => {
                let reuse_policy = Self::window_reuse_policy(batch, in_flight, 1);
                let next_conn = self
                    .complete_already_sent_exchange(
                        exchange,
                        client_write,
                        AlreadySentRequestContext {
                            backend,
                            request: batch.request_mut(start_index),
                            availability: first_availability,
                            backend_to_client_bytes,
                            reuse_policy,
                        },
                    )
                    .await?;
                Ok((next_conn, 1))
            }
            backend::PackedWindowReadOutcome::PackedBatch(packed_batch) => {
                let packed_batch: backend::PackedWindowBatch = packed_batch;
                let count = packed_batch.len();
                match packed_batch.write(client_write, in_flight).await {
                    Ok((conn, responses)) => {
                        self.record_packed_window_completions(
                            backend_id,
                            batch,
                            start_index,
                            &responses,
                            backend_to_client_bytes,
                        );
                        Ok((conn, count))
                    }
                    Err(err) => Err(match err {
                        backend::PackedWindowWriteError::ClientWrite {
                            conn,
                            error,
                            count,
                            progress,
                        } => {
                            let total_cmd_bytes = (0..count).fold(0u64, |acc, offset| {
                                acc.saturating_add(
                                    batch
                                        .context(start_index + offset)
                                        .request()
                                        .request_wire_len()
                                        .as_u64(),
                                )
                            });
                            self.record_partial_transfer(backend_id, total_cmd_bytes, progress);
                            let reuse_policy = Self::window_reuse_policy(batch, in_flight, count);
                            self.already_sent_transfer_error(
                                *conn,
                                backend_id,
                                batch.context(start_index).request(),
                                error,
                                reuse_policy,
                            )
                        }
                        backend::PackedWindowWriteError::SuffixQueueRetired {
                            error,
                            responses,
                        } => {
                            self.record_packed_window_completions(
                                backend_id,
                                batch,
                                start_index,
                                &responses,
                                backend_to_client_bytes,
                            );
                            AlreadySentResponseError::Transfer(SessionError::from(error))
                        }
                    }),
                }
            }
        }
    }

    async fn complete_already_sent_exchange<W>(
        &self,
        mut exchange: crate::session::backend::BackendResponseExchange<'_>,
        client_write: &mut W,
        context: AlreadySentRequestContext<'_>,
    ) -> Result<crate::pool::ConnectionGuard, AlreadySentResponseError>
    where
        W: AsyncWrite + Unpin,
    {
        let AlreadySentRequestContext {
            backend,
            request,
            availability,
            backend_to_client_bytes,
            reuse_policy,
        } = context;
        let backend_id = backend.backend_id();
        let Some(status_code) = exchange.status_code() else {
            // `cmd_bytes` is charged once by `retry_window_sequentially_from`.
            let received = exchange.received_len() as u64;
            if received > 0 {
                self.metrics
                    .record_backend_transfer_bytes(backend_id, 0, received);
            }
            exchange.log_warnings(self.client_addr);
            exchange.fail_backend();
            return Err(AlreadySentResponseError::Read(anyhow::anyhow!(
                "backend returned an invalid response to an already-sent request"
            )));
        };

        if let Ok(missing) = AuthoritativeArticleMissing::from_status_code(*backend, status_code) {
            let response = exchange
                .receiving()
                .map_err(AlreadySentResponseError::Read)?;
            let reply_bytes = match response.observe().await {
                Ok(wire_len) => wire_len,
                Err(error) => {
                    return Err(self.already_sent_transfer_error(
                        exchange.into_connection_after_failure(),
                        backend_id,
                        request,
                        error,
                        reuse_policy,
                    ));
                }
            };
            self.metrics.record_backend_transfer_bytes(
                backend_id,
                request.request_wire_len().as_u64(),
                reply_bytes,
            );
            self.record_authoritative_missing_for_request(&missing, request, availability)
                .await;
            let conn = exchange.into_connection();
            let write_result = match self
                .send_430_to_client(client_write, backend_to_client_bytes)
                .await
            {
                Ok(()) => client_write.flush().await,
                Err(error) => Err(error),
            };
            if let Err(error) = write_result {
                return Err(self.already_sent_transfer_error(
                    conn,
                    backend_id,
                    request,
                    classify_response_write_err(error),
                    reuse_policy,
                ));
            }
            self.record_user_bytes_transferred(
                request.request_wire_len().as_u64(),
                crate::protocol::NO_SUCH_ARTICLE.len() as u64,
            );
            return Ok(conn);
        }

        if crate::command::CommandHandler::article_lookup_request(request).is_some()
            && status_code.is_lookup_refusal()
        {
            let response = exchange
                .receiving()
                .map_err(AlreadySentResponseError::Read)?;
            let received_len = match response.observe().await {
                Ok(wire_len) => wire_len,
                Err(error) => {
                    exchange.into_connection_after_failure().fail_backend();
                    return Err(AlreadySentResponseError::Read(anyhow::Error::new(error)));
                }
            };
            super::record_backend_response_metrics(
                &self.metrics,
                backend_id,
                request,
                status_code,
                request.request_wire_len().as_u64(),
                received_len,
            );
            let mut conn = exchange.into_connection();
            let keep_conn = if status_code.is_session_fatal() {
                warn!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    command_verb = ?request.verb(),
                    status_code = status_code.as_u16(),
                    "Windowed lookup returned session-fatal refusal; retiring connection"
                );
                conn.fail_backend();
                None
            } else if matches!(reuse_policy, PipelineReusePolicy::RetireSessionFatal) {
                conn.fail_backend();
                None
            } else if matches!(reuse_policy, PipelineReusePolicy::SingleInFlight)
                && (conn.has_pending_bytes() || conn.has_tls_buffered_plaintext())
            {
                warn!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    command_verb = ?request.verb(),
                    status_code = status_code.as_u16(),
                    pending_bytes = conn.pending_bytes_len(),
                    "Windowed lookup refusal left unexpected trailing backend bytes; retiring connection"
                );
                conn.fail_client();
                None
            } else {
                Some(conn)
            };
            return Err(AlreadySentResponseError::LookupRefused {
                conn: keep_conn.map(Box::new),
                status_code,
            });
        }

        let context = ResponseWriteContext {
            request,
            article_request: crate::command::CommandHandler::article_lookup_request(request),
        };
        let response = exchange
            .receiving()
            .map_err(AlreadySentResponseError::Read)?;
        let mut progress = crate::session::response_transfer::TransferProgress::default();
        let write_result = match self
            .write_response_to_client(client_write, backend_id, response, context, &mut progress)
            .await
        {
            Ok(result) => result,
            Err(error) => {
                self.record_partial_transfer(
                    backend_id,
                    request.request_wire_len().as_u64(),
                    progress,
                );
                return Err(AlreadySentResponseError::Transfer(
                    self.handle_response_transfer_error_for_status(
                        exchange.into_connection_after_failure(),
                        backend_id,
                        request,
                        error,
                        reuse_policy,
                        Some(status_code),
                    ),
                ));
            }
        };
        let ResponseWriteResult {
            status_code: written_status_code,
            bytes_written,
        } = write_result;
        let backend_bytes_read = progress.backend_bytes_read.max(
            crate::session::response_transfer::BackendBytesRead::new(bytes_written),
        );
        let conn = exchange.into_connection();
        if let Err(error) = client_write.flush().await {
            self.record_partial_transfer(
                backend_id,
                request.request_wire_len().as_u64(),
                crate::session::response_transfer::TransferProgress::new(
                    backend_bytes_read,
                    crate::session::response_transfer::ClientBytesWritten::new(bytes_written),
                ),
            );
            return Err(AlreadySentResponseError::Transfer(
                self.handle_response_transfer_error_for_status(
                    conn,
                    backend_id,
                    request,
                    classify_response_write_err(error),
                    reuse_policy,
                    Some(written_status_code),
                ),
            ));
        }
        self.record_response_metrics_with_backend_bytes(
            backend_id,
            request,
            written_status_code,
            request.request_wire_len().as_u64(),
            backend_bytes_read,
            crate::session::response_transfer::ClientBytesWritten::new(bytes_written),
        );
        let response = RequestResponseMetadata::new(
            written_status_code,
            usize::try_from(bytes_written).unwrap_or(usize::MAX).into(),
        );
        request.record_backend_response(backend_id, response);
        *backend_to_client_bytes = backend_to_client_bytes.add(response.wire_len().get());
        Ok(conn)
    }

    #[inline]
    fn should_use_stat_missing_probe(
        provider: &crate::pool::DeadpoolConnectionProvider,
        request: &RequestContext,
        stat_probe_retry_only: bool,
    ) -> bool {
        provider.stat_missing_enabled()
            && stat_probe_retry_only
            && request.has_message_id()
            && !request.is_stat()
            && matches!(
                request.kind(),
                RequestKind::Article | RequestKind::Body | RequestKind::Head
            )
    }

    #[inline]
    fn stat_probe_request(request: &RequestContext) -> Option<RequestContext> {
        request
            .has_message_id()
            .then(|| RequestContext::from_verb_args(b"STAT", request.args()))
    }

    /// Write response from backend to client and handle caching.
    ///
    /// Returns `ResponseTransferError` so callers can decide the connection's pool fate
    /// without string/downcast inspection.
    async fn write_response_to_client<W>(
        &self,
        client_write: &mut W,
        backend_id: BackendId,
        backend_bytes: crate::session::backend::Receiving<'_>,
        context: ResponseWriteContext<'_>,
        progress: &mut crate::session::response_transfer::TransferProgress,
    ) -> Result<ResponseWriteResult, ResponseTransferError>
    where
        W: AsyncWrite + Unpin,
    {
        let status_code = backend_bytes.status_code().ok_or_else(|| {
            ResponseTransferError::Io(anyhow::anyhow!("cannot write an invalid backend response"))
        })?;
        let params = ResponseWriteParams {
            request: context.request,
            article_request: context.article_request,
            status_code,
        };
        let cache_action = determine_cache_action_for_request(
            params.article_request,
            params.status_code,
            self.cache.payload_policy(),
        );

        debug!(
            "write_response_to_client: code={}, payload_policy={:?}, has_msg_id={}, action={:?}",
            params.status_code.as_u16(),
            self.cache.payload_policy(),
            params.article_request.is_some(),
            cache_action
        );

        let backend_after_write = if matches!(cache_action, CacheAction::TrackAvailability) {
            self.apply_cache_action(cache_action, params, backend_id, None);
            None
        } else {
            Some(backend_id)
        };

        let (bytes_written, captured) =
            match ResponseRetention::for_request(params.request, cache_action) {
                ResponseRetention::DiscardAfterWrite => {
                    let bytes = self
                        .write_response_without_retention(client_write, backend_bytes, progress)
                        .await?;
                    (bytes, None)
                }
                ResponseRetention::RetainAfterWrite => {
                    let (bytes, response) = self
                        .write_response_with_retention(
                            client_write,
                            backend_bytes,
                            params,
                            backend_id,
                            progress,
                        )
                        .await?;
                    (bytes, response)
                }
            };

        if let Some(backend) = backend_after_write {
            self.apply_cache_action(cache_action, params, backend, captured);
        }
        Ok(ResponseWriteResult {
            status_code: params.status_code,
            bytes_written,
        })
    }

    fn apply_cache_action(
        &self,
        cache_action: CacheAction,
        params: ResponseWriteParams<'_>,
        backend: BackendId,
        captured: Option<crate::session::multiline_framing::CapturedChunkedResponse>,
    ) {
        super::cache_operations::apply_article_cache_action(
            super::cache_operations::CacheActionTarget {
                cache: &self.cache,
                backend_id: backend,
                tier: self.tier_for_backend(backend),
            },
            cache_action,
            params.request,
            params.article_request,
            params.status_code,
            captured,
        );
    }

    async fn write_response_without_retention<W>(
        &self,
        client_write: &mut W,
        backend_bytes: crate::session::backend::Receiving<'_>,
        progress: &mut crate::session::response_transfer::TransferProgress,
    ) -> Result<u64, ResponseTransferError>
    where
        W: AsyncWrite + Unpin,
    {
        backend_bytes
            .write_with_progress(client_write, progress)
            .await
    }

    async fn write_response_with_retention<W>(
        &self,
        client_write: &mut W,
        backend_bytes: crate::session::backend::Receiving<'_>,
        params: ResponseWriteParams<'_>,
        backend_id: BackendId,
        progress: &mut crate::session::response_transfer::TransferProgress,
    ) -> Result<
        (
            u64,
            Option<crate::session::multiline_framing::CapturedChunkedResponse>,
        ),
        ResponseTransferError,
    >
    where
        W: AsyncWrite + Unpin,
    {
        let mut captured = crate::pool::ChunkedResponse::default();
        // Payload caching owns responses only while they stay within the
        // framer-owned retention limit. Larger responses are streamed through
        // without cache insertion so normal delivery and backend reuse can
        // continue.
        let (bytes_written, captured) = backend_bytes
            .capture_and_write_with_progress(client_write, &mut captured, progress)
            .await?;
        self.log_body_response_written(backend_id, params, bytes_written as usize);
        if captured.is_some()
            && let Some(article_request) = params.article_request
        {
            debug!(
                "Client {} caching full article for {} ({} bytes captured)",
                self.client_addr,
                article_request.message_id(),
                captured.as_ref().map_or(0, |response| response.len())
            );
        }
        if captured.is_some() {
            Ok((bytes_written, captured))
        } else {
            debug!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?params.request.verb(),
                status_code = params.status_code.as_u16(),
                bytes_written,
                "Response exceeded retention limit; streamed without cache insertion"
            );
            Ok((bytes_written, None))
        }
    }

    fn log_body_response_written(
        &self,
        backend_id: BackendId,
        params: ResponseWriteParams<'_>,
        bytes_written: usize,
    ) {
        if matches!(params.request.kind(), RequestKind::Body) {
            debug!(
                client = %self.client_addr,
                backend = backend_id.as_index(),
                command_verb = ?params.request.verb(),
                status_code = params.status_code.as_u16(),
                bytes_written,
                "Wrote captured BODY response to direct client"
            );
        }
    }

    /// Handle backend error (metrics and cleanup)
    /// Send standardized 430 response to client
    pub(super) async fn send_430_to_client<W>(
        &self,
        client_write: &mut W,
        backend_to_client_bytes: &mut BackendToClientBytes,
    ) -> std::io::Result<()>
    where
        W: AsyncWrite + Unpin,
    {
        client_write
            .write_all(crate::protocol::NO_SUCH_ARTICLE)
            .await?;
        *backend_to_client_bytes =
            backend_to_client_bytes.add(crate::protocol::NO_SUCH_ARTICLE.len());
        Ok(())
    }

    /// Record timing metrics for a backend response
    fn record_timing_metrics(
        &self,
        backend_id: crate::types::BackendId,
        ttfb: u64,
        send: u64,
        recv: u64,
    ) {
        self.metrics.record_timing(backend_id, ttfb, send, recv);
    }

    /// Record response metrics when backend wire bytes differ from client bytes written.
    fn record_response_metrics_with_backend_bytes(
        &self,
        backend_id: crate::types::BackendId,
        request: &RequestContext,
        status_code: StatusCode,
        cmd_bytes: u64,
        backend_resp_bytes: crate::session::response_transfer::BackendBytesRead,
        client_resp_bytes: crate::session::response_transfer::ClientBytesWritten,
    ) {
        super::record_backend_response_metrics(
            &self.metrics,
            backend_id,
            request,
            status_code,
            cmd_bytes,
            backend_resp_bytes.as_u64(),
        );
        self.record_user_bytes_transferred(cmd_bytes, client_resp_bytes.as_u64());
    }
}

#[cfg(test)]
mod tests {
    use super::AlreadySentResponseError;
    use super::ArticleAttemptState;
    use super::AuthoritativeArticleMissing;
    use super::BackendAttemptResult;
    use super::BackendLease;
    use super::PackedWindowForwardContext;
    use super::PreparedBackendAttempt;
    use super::ResponseWriteContext;
    use super::ResponseWriteParams;
    use super::classify_response_write_err;
    use crate::auth::AuthHandler;
    use crate::cache::{ArticleAvailability, UnifiedCache};
    use crate::metrics::MetricsCollector;
    use crate::pool::{BufferPool, DeadpoolConnectionProvider};
    use crate::protocol::{RequestContext, StatusCode};
    use crate::router::{ArticleBackend, BackendSelector, SuppressedBackends};
    use crate::session::SessionError;
    use crate::session::routing::CacheAction;
    use crate::types::{
        BackendId, BackendToClientBytes, BufferSize, ClientAddress, ClientToBackendBytes,
        MessageId, ServerName,
    };
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::io::AsyncWrite;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    fn eligible(backend_id: BackendId) -> ArticleBackend {
        let availability = ArticleAvailability::new();
        ArticleBackend::from_availability(backend_id, &availability)
            .expect("backend should be eligible")
    }
    use tokio::net::{TcpListener, TcpStream};

    fn request_context(line: &[u8]) -> RequestContext {
        RequestContext::parse(line).expect("valid request line")
    }

    async fn warm_idle_connections(provider: &DeadpoolConnectionProvider, count: usize) {
        let mut connections = Vec::with_capacity(count);
        for _ in 0..count {
            connections.push(provider.checkout_connection_guard().await.unwrap());
        }
        for connection in connections {
            connection.release();
        }
    }

    fn finalize_backend_connection(backend_connection: &mut Option<BackendLease>) {
        if let Some(lease) = backend_connection.take() {
            lease.complete_success();
        }
    }

    fn test_session() -> crate::session::ClientSession {
        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(AuthHandler::new(None, None).unwrap());
        let metrics = MetricsCollector::new(1);
        crate::session::ClientSession::builder(
            ClientAddress::from(addr),
            buffer_pool,
            auth_handler,
            metrics,
        )
        .build()
    }

    fn test_session_with_cache(cache: Arc<UnifiedCache>) -> crate::session::ClientSession {
        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(AuthHandler::new(None, None).unwrap());
        let metrics = MetricsCollector::new(1);
        crate::session::ClientSession::builder(
            ClientAddress::from(addr),
            buffer_pool,
            auth_handler,
            metrics,
        )
        .with_cache(cache)
        .build()
    }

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

    async fn spawn_article_response_server(response: &'static [u8]) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let article_commands = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&article_commands);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let count = Arc::clone(&count);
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
                                if cmd.starts_with("MODE") {
                                    let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                } else if cmd.starts_with("BODY") || cmd.starts_with("ARTICLE") {
                                    count.fetch_add(1, Ordering::SeqCst);
                                    let _ = write_half.write_all(response).await;
                                } else if cmd.starts_with("QUIT") {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                } else {
                                    let _ = write_half.write_all(b"200 OK\r\n").await;
                                }
                            }
                        }
                    }
                });
            }
        });

        (port, article_commands)
    }

    async fn spawn_stat_missing_probe_server() -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let stat_commands = Arc::new(AtomicUsize::new(0));
        let body_commands = Arc::new(AtomicUsize::new(0));
        let stat_count = Arc::clone(&stat_commands);
        let body_count = Arc::clone(&body_commands);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let stat_count = Arc::clone(&stat_count);
                let body_count = Arc::clone(&body_count);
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
                                if cmd.starts_with("MODE") {
                                    let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                } else if cmd.starts_with("STAT ") {
                                    stat_count.fetch_add(1, Ordering::SeqCst);
                                    let _ = write_half.write_all(b"430 Missing\r\n").await;
                                } else if cmd.starts_with("BODY") || cmd.starts_with("ARTICLE") {
                                    body_count.fetch_add(1, Ordering::SeqCst);
                                    let _ = write_half.write_all(
                                        b"222 0 <found@example.com> body follows\r\npayload\r\n.\r\n",
                                    ).await;
                                } else if cmd.starts_with("QUIT") {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                } else {
                                    let _ = write_half.write_all(b"200 OK\r\n").await;
                                }
                            }
                        }
                    }
                });
            }
        });

        (port, stat_commands, body_commands)
    }

    async fn spawn_delayed_stat_missing_probe_server(
        delay: Duration,
    ) -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let stat_commands = Arc::new(AtomicUsize::new(0));
        let body_commands = Arc::new(AtomicUsize::new(0));
        let stat_count = Arc::clone(&stat_commands);
        let body_count = Arc::clone(&body_commands);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let stat_count = Arc::clone(&stat_count);
                let body_count = Arc::clone(&body_count);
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
                                if cmd.starts_with("MODE") {
                                    let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                } else if cmd.starts_with("STAT ") {
                                    stat_count.fetch_add(1, Ordering::SeqCst);
                                    tokio::time::sleep(delay).await;
                                    let _ = write_half.write_all(b"430 Missing\r\n").await;
                                } else if cmd.starts_with("BODY") || cmd.starts_with("ARTICLE") {
                                    body_count.fetch_add(1, Ordering::SeqCst);
                                    let _ = write_half.write_all(
                                        b"222 0 <found@example.com> body follows\r\npayload\r\n.\r\n",
                                    ).await;
                                } else if cmd.starts_with("QUIT") {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                } else {
                                    let _ = write_half.write_all(b"200 OK\r\n").await;
                                }
                            }
                        }
                    }
                });
            }
        });

        (port, stat_commands, body_commands)
    }

    async fn spawn_article_response_then_close_server(
        response: &'static [u8],
    ) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let article_commands = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&article_commands);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let count = Arc::clone(&count);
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
                                if cmd.starts_with("MODE") {
                                    let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                } else if cmd.starts_with("BODY") || cmd.starts_with("ARTICLE") {
                                    count.fetch_add(1, Ordering::SeqCst);
                                    let _ = write_half.write_all(response).await;
                                    let _ = write_half.shutdown().await;
                                    break;
                                } else if cmd.starts_with("QUIT") {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                } else {
                                    let _ = write_half.write_all(b"200 OK\r\n").await;
                                }
                            }
                        }
                    }
                });
            }
        });

        (port, article_commands)
    }

    async fn client_writer_pair() -> (
        crate::session::ClientWriter,
        tokio::net::tcp::OwnedReadHalf,
        tokio::net::tcp::OwnedWriteHalf,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let (proxy_side, _) = listener.accept().await.unwrap();
        let (_proxy_read, proxy_write) = proxy_side.into_split();
        let (client_read, client_write) = client.into_split();

        (
            crate::session::ClientWriter::new(proxy_write),
            client_read,
            client_write,
        )
    }

    async fn spawn_connection_failure_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });
        port
    }

    fn router_with_backend(provider: DeadpoolConnectionProvider) -> Arc<BackendSelector> {
        let mut router = BackendSelector::new();
        router.add_backend(
            ServerName::try_new("backend-0".to_string()).unwrap(),
            provider,
            0,
        );
        Arc::new(router)
    }

    fn router_with_tiered_backends(
        backends: impl IntoIterator<Item = (DeadpoolConnectionProvider, u8)>,
    ) -> Arc<BackendSelector> {
        let mut router = BackendSelector::new();
        for (index, (provider, tier)) in backends.into_iter().enumerate() {
            router.add_backend(
                ServerName::try_new(format!("backend-{index}")).unwrap(),
                provider,
                tier,
            );
        }
        Arc::new(router)
    }

    struct FlushFailWriter {
        writes: Vec<u8>,
    }

    impl FlushFailWriter {
        fn new() -> Self {
            Self { writes: Vec::new() }
        }
    }

    impl AsyncWrite for FlushFailWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.writes.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    struct WriteFailWriter;

    impl AsyncWrite for WriteFailWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn owned_response_timeout_is_terminal_client_disconnect() {
        let err = std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
        let classified = classify_response_write_err(err);
        assert!(matches!(
            classified,
            crate::session::response_transfer::ResponseTransferError::ClientWrite(_)
        ));
    }

    #[test]
    fn owned_response_abort_is_terminal_client_disconnect() {
        let err = std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "aborted");
        let classified = classify_response_write_err(err);
        assert!(matches!(
            classified,
            crate::session::response_transfer::ResponseTransferError::ClientWrite(_)
        ));
    }

    #[test]
    fn authoritative_article_missing_only_classifies_430() {
        let backend_id = BackendId::from_index(2);
        let missing = AuthoritativeArticleMissing::from_status_code(
            eligible(backend_id),
            StatusCode::new(430),
        );
        assert_eq!(missing.map(|missing| missing.backend_id()), Ok(backend_id));

        assert!(
            AuthoritativeArticleMissing::from_status_code(
                eligible(backend_id),
                StatusCode::new(400)
            )
            .is_err()
        );
        assert!(
            AuthoritativeArticleMissing::from_status_code(
                eligible(backend_id),
                StatusCode::new(500)
            )
            .is_err()
        );
        assert!(
            AuthoritativeArticleMissing::from_status_code(
                eligible(backend_id),
                StatusCode::new(222)
            )
            .is_err()
        );
    }

    #[test]
    fn missing_availability_requires_authoritative_430_classification() {
        let session = test_session();
        let backend_id = BackendId::from_index(0);
        let mut availability = ArticleAvailability::new();

        assert!(
            AuthoritativeArticleMissing::from_status_code(
                eligible(backend_id),
                StatusCode::new(503)
            )
            .is_err()
        );
        assert_eq!(availability.missing_bits(), 0);
        assert_eq!(availability.missing_bits(), 0);

        let missing = AuthoritativeArticleMissing::from_status_code(
            eligible(backend_id),
            StatusCode::new(430),
        )
        .expect("430 is authoritative article-missing");
        session.record_authoritative_article_missing(&missing, &mut availability);

        assert_eq!(availability.missing_bits(), 0b0000_0001);
        assert_eq!(availability.missing_bits(), 0b0000_0001);
    }

    #[tokio::test]
    async fn retry_430_attempt_does_not_wait_for_client_writer_lock() {
        let session = test_session();
        let (port, article_commands) = spawn_article_response_server(b"430 Missing\r\n").await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let router = router_with_backend(provider);
        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;

        let mut request = request_context(b"BODY <missing@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            session.try_backend_for_article(
                &router,
                &mut request,
                &mut client_writer,
                &mut state,
                false,
            ),
        )
        .await
        .expect("430 probe should not wait for the client writer lock")
        .expect("430 probe should complete without transport error");

        assert!(matches!(
            result,
            BackendAttemptResult::ArticleNotFound { missing }
                if missing.backend_id() == BackendId::from_index(0)
        ));
        assert!(availability.is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
        assert_eq!(article_commands.load(Ordering::SeqCst), 1);
        finalize_backend_connection(&mut backend_connection);
    }

    #[tokio::test]
    async fn stat_missing_probe_is_skipped_on_first_attempt() {
        let session = test_session();
        let (port, stat_commands, body_commands) = spawn_stat_missing_probe_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .stat_missing(true)
            .build()
            .unwrap();
        let router = router_with_backend(provider);
        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;

        let mut request = request_context(b"BODY <missing@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        let result = session
            .try_backend_for_article(&router, &mut request, &mut client_writer, &mut state, false)
            .await
            .expect("first attempt should be handled without transport error");

        assert!(matches!(result, BackendAttemptResult::Success));
        assert_eq!(stat_commands.load(Ordering::SeqCst), 0);
        assert_eq!(
            body_commands.load(Ordering::SeqCst),
            1,
            "first attempt should go directly to BODY/ARTICLE/HEAD without STAT probe"
        );
        finalize_backend_connection(&mut backend_connection);
    }

    #[tokio::test]
    async fn ready_stat_hit_joins_dispatch_even_with_an_eligible_peer() {
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", 119)
            .max_connections(1)
            .build()
            .unwrap();
        let router = router_with_tiered_backends([(provider.clone(), 0), (provider, 0)]);
        let id = BackendId::from_index(1);
        let mut probes = super::StatPrefetch {
            pending: id.availability_bit(),
            ..Default::default()
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        probes.tasks.push(super::StatProbeTask {
            id,
            handle: tokio::spawn(async move {
                rx.await.unwrap();
                (id, super::RetryStatProbeOutcome::Fetch)
            }),
        });
        let mut state = ArticleAttemptState {
            availability: &mut ArticleAvailability::new(),
            client_to_backend_bytes: &mut ClientToBackendBytes::zero(),
            backend_connection: &mut None,
            unavailable_backends: &mut SuppressedBackends::empty(),
            lookup_budget: None,
        };
        assert_eq!(
            probes.wait_for_eligible(&router, &mut state).await,
            id.availability_bit()
        );
        tx.send(()).unwrap();
        while !probes.tasks.iter().all(super::StatProbeTask::is_finished) {
            tokio::task::yield_now().await;
        }
        assert_eq!(probes.wait_for_eligible(&router, &mut state).await, 0);
    }

    #[tokio::test]
    async fn panicked_stat_probe_clears_its_bit_without_busy_spinning() {
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", 119)
            .max_connections(1)
            .build()
            .unwrap();
        let router = router_with_tiered_backends([(provider.clone(), 0), (provider, 0)]);
        let id0 = BackendId::from_index(0);
        let id1 = BackendId::from_index(1);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut probes = super::StatPrefetch {
            pending: id0.availability_bit() | id1.availability_bit(),
            ..Default::default()
        };
        probes.tasks.push(super::StatProbeTask {
            id: id0,
            handle: tokio::spawn(async move {
                panic!("simulated stat probe panic");
            }),
        });
        probes.tasks.push(super::StatProbeTask {
            id: id1,
            handle: tokio::spawn(async move {
                rx.await.unwrap();
                (id1, super::RetryStatProbeOutcome::Fetch)
            }),
        });
        let mut state = ArticleAttemptState {
            availability: &mut ArticleAvailability::new(),
            client_to_backend_bytes: &mut ClientToBackendBytes::zero(),
            backend_connection: &mut None,
            unavailable_backends: &mut SuppressedBackends::empty(),
            lookup_budget: None,
        };

        // Wait until the panicked task has finished; id0 must clear immediately
        // while id1 stays pending, and wait_for_eligible must never busy-spin.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let pending = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            probes.wait_for_eligible(&router, &mut state),
        )
        .await
        .expect("panicked task must not cause busy-spin");
        assert_eq!(pending, id1.availability_bit());

        tx.send(()).unwrap();
        while !probes.tasks.iter().all(super::StatProbeTask::is_finished) {
            tokio::task::yield_now().await;
        }
        let final_pending = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            probes.wait_for_eligible(&router, &mut state),
        )
        .await
        .expect("settling surviving task must not busy-spin");
        assert_eq!(final_pending, 0);

        // Stale pending bit with an empty task set must clear on the None branch.
        let mut stale = super::StatPrefetch {
            pending: id0.availability_bit(),
            ..Default::default()
        };
        let cleared = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            stale.wait_for_eligible(&router, &mut state),
        )
        .await
        .expect("empty task set must clear stale pending bits");
        assert_eq!(cleared, 0);
    }

    #[tokio::test]
    async fn dropping_stat_prefetch_aborts_pending_foreground_probe() {
        let id = BackendId::from_index(0);
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let flag = DropFlag(Arc::clone(&dropped));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let probes = super::StatPrefetch {
            pending: id.availability_bit(),
            ..Default::default()
        };
        probes.tasks.push(super::StatProbeTask {
            id,
            handle: tokio::spawn(async move {
                let _flag = flag;
                let _ = started_tx.send(());
                std::future::pending::<()>().await;
                (id, super::RetryStatProbeOutcome::Fetch)
            }),
        });
        started_rx.await.unwrap();
        drop(probes);
        tokio::time::timeout(std::time::Duration::from_millis(200), async {
            while !dropped.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("dropping StatPrefetch must abort pending foreground probe");
    }

    #[tokio::test]
    async fn salvage_limit_retires_connection_with_cooldown_when_saturated() {
        static TEST_SALVAGE_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

        let (port, _stat_hits, _body_hits) = spawn_stat_missing_probe_server().await;
        let server =
            crate::config::Server::builder("127.0.0.1", crate::types::Port::try_new(port).unwrap())
                .name("salvage-limit")
                .max_connections(crate::types::MaxConnections::try_new(2).unwrap())
                .replacement_cooldown(std::time::Duration::from_millis(500))
                .build()
                .unwrap();
        let provider = DeadpoolConnectionProvider::from_server_config(&server, 0, 0).unwrap();
        let conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate()
            .into_connection_for_health_check();
        let _permit = TEST_SALVAGE_SEM.try_acquire().unwrap();

        super::spawn_salvage_with_limit(
            &TEST_SALVAGE_SEM,
            BackendId::from_index(0),
            super::RequestKind::Article,
            conn,
            &provider,
        );

        assert_eq!(provider.slot_accounting().cooling, 1);
        assert_eq!(provider.slot_accounting().live, 0);
        provider.shutdown();
    }

    #[tokio::test]
    async fn retry_stat_sweep_marks_missing_across_multiple_backends() {
        let session = test_session();
        let (port0, stat0, body0) = spawn_stat_missing_probe_server().await;
        let (port1, stat1, body1) = spawn_stat_missing_probe_server().await;
        let backup = DeadpoolConnectionProvider::builder("127.0.0.1", port1)
            .max_connections(2)
            .stat_missing(true)
            .build()
            .unwrap();
        warm_idle_connections(&backup, 2).await;
        let router = router_with_tiered_backends([
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", port0)
                    .max_connections(1)
                    .stat_missing(true)
                    .build()
                    .unwrap(),
                0,
            ),
            (backup, 1),
        ]);

        let request = request_context(b"BODY <missing@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        session
            .drain_retry_stat_sweep(&router, &request, &mut state)
            .await
            .expect("parallel retry STAT sweep should succeed");

        assert!(availability.is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
        assert!(availability.is_missing_slot(crate::cache::AvailabilitySlot::new(1).unwrap()));
        assert_eq!(stat0.load(Ordering::SeqCst), 1);
        assert_eq!(stat1.load(Ordering::SeqCst), 1);
        assert_eq!(body0.load(Ordering::SeqCst), 0);
        assert_eq!(body1.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn retry_stat_sweep_leaves_pending_counts_balanced() {
        let session = test_session();
        let (port0, _stat0, _body0) = spawn_stat_missing_probe_server().await;
        let (port1, _stat1, _body1) = spawn_stat_missing_probe_server().await;
        let router = router_with_tiered_backends([
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", port0)
                    .max_connections(1)
                    .stat_missing(true)
                    .build()
                    .unwrap(),
                0,
            ),
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", port1)
                    .max_connections(1)
                    .stat_missing(true)
                    .build()
                    .unwrap(),
                1,
            ),
        ]);

        let request = request_context(b"BODY <missing@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        session
            .drain_retry_stat_sweep(&router, &request, &mut state)
            .await
            .expect("parallel retry STAT sweep should succeed");

        assert_eq!(
            router
                .backend_load(BackendId::from_index(0))
                .expect("backend 0 should exist")
                .get(),
            0
        );
        assert_eq!(
            router
                .backend_load(BackendId::from_index(1))
                .expect("backend 1 should exist")
                .get(),
            0
        );
    }

    #[tokio::test]
    async fn retry_stat_sweep_marks_slow_430_backends_missing() {
        let session = test_session();
        let (slow_port, slow_stat, slow_body) =
            spawn_delayed_stat_missing_probe_server(Duration::from_millis(350)).await;
        let (fast_port, fast_stat, fast_body) = spawn_stat_missing_probe_server().await;
        let router = router_with_tiered_backends([
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", slow_port)
                    .max_connections(1)
                    .stat_missing(true)
                    .build()
                    .unwrap(),
                0,
            ),
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", fast_port)
                    .max_connections(1)
                    .stat_missing(true)
                    .build()
                    .unwrap(),
                1,
            ),
        ]);

        let request = request_context(b"BODY <missing@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        tokio::time::timeout(
            Duration::from_secs(2),
            session.drain_retry_stat_sweep(&router, &request, &mut state),
        )
        .await
        .expect("parallel retry STAT sweep should not hang")
        .expect("parallel retry STAT sweep should succeed");

        assert!(
            state
                .availability
                .is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()),
            "slow STAT=430 backend should still be classified as missing"
        );
        assert!(
            state
                .availability
                .is_missing_slot(crate::cache::AvailabilitySlot::new(1).unwrap()),
            "fast STAT=430 backend should be classified as missing"
        );
        assert_eq!(
            state.unavailable_backends.bits(),
            0,
            "authoritative 430 probes should not suppress backends as unavailable"
        );
        assert_eq!(slow_stat.load(Ordering::SeqCst), 1);
        assert_eq!(fast_stat.load(Ordering::SeqCst), 1);
        assert_eq!(slow_body.load(Ordering::SeqCst), 0);
        assert_eq!(fast_body.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn first_attempt_prefetches_stat_only_on_non_primary_tiers_with_stat_missing_enabled() {
        let session = test_session();
        let (port0, stat0, body0) = spawn_stat_missing_probe_server().await;
        let (port1, stat1, body1) = spawn_stat_missing_probe_server().await;
        let (port2, stat2, body2) = spawn_stat_missing_probe_server().await;
        let backup = DeadpoolConnectionProvider::builder("127.0.0.1", port1)
            .max_connections(2)
            .stat_missing(true)
            .build()
            .unwrap();
        warm_idle_connections(&backup, 2).await;
        let router = router_with_tiered_backends([
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", port0)
                    .max_connections(1)
                    .stat_missing(true)
                    .build()
                    .unwrap(),
                0,
            ),
            (backup, 1),
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", port2)
                    .max_connections(1)
                    .stat_missing(false)
                    .build()
                    .unwrap(),
                2,
            ),
        ]);

        let request = request_context(b"BODY <missing@example.com>\r\n");
        let availability = ArticleAvailability::new();
        let unavailable_backends = SuppressedBackends::empty();

        session.spawn_non_primary_tier_stat_prefetch(
            &router,
            &request,
            &availability,
            unavailable_backends,
            None,
        );

        tokio::time::timeout(Duration::from_secs(1), async {
            while stat1.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("upper-tier stat prefetch should complete");

        assert_eq!(stat0.load(Ordering::SeqCst), 0, "tier 0 must not be probed");
        assert_eq!(
            stat1.load(Ordering::SeqCst),
            1,
            "tier >0 with stat_missing=1 is probed"
        );
        assert_eq!(
            stat2.load(Ordering::SeqCst),
            0,
            "tier >0 with stat_missing=0 is skipped"
        );
        assert_eq!(body0.load(Ordering::SeqCst), 0);
        assert_eq!(body1.load(Ordering::SeqCst), 0);
        assert_eq!(body2.load(Ordering::SeqCst), 0);

        let msg_id = MessageId::new("<missing@example.com>".to_string()).expect("valid message id");
        let cached = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Some(cached) = session.cache.get(&msg_id).await {
                    break cached;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("prefetch should update availability index");
        let has_backend_1 = cached
            .availability()
            .is_missing_slot(crate::cache::AvailabilitySlot::new(1).unwrap());
        assert!(
            has_backend_1,
            "tier-1 backend should be marked missing from STAT=430"
        );
    }

    #[tokio::test]
    async fn first_attempt_skips_stat_prefetch_when_only_primary_tier_exists() {
        let session = test_session();
        let (port0, stat0, body0) = spawn_stat_missing_probe_server().await;
        let router = router_with_tiered_backends([(
            DeadpoolConnectionProvider::builder("127.0.0.1", port0)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap(),
            0,
        )]);
        assert!(!router.has_non_primary_tiers());

        let request = request_context(b"BODY <primary-only@example.com>\r\n");
        let availability = ArticleAvailability::new();
        let unavailable_backends = SuppressedBackends::empty();

        session.spawn_non_primary_tier_stat_prefetch(
            &router,
            &request,
            &availability,
            unavailable_backends,
            None,
        );

        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(stat0.load(Ordering::SeqCst), 0);
        assert_eq!(body0.load(Ordering::SeqCst), 0);
        let msg_id =
            MessageId::new("<primary-only@example.com>".to_string()).expect("valid message id");
        assert!(session.cache.get(&msg_id).await.is_none());
    }

    #[tokio::test]
    async fn skipped_backup_stat_only_runs_while_primary_checkout_is_pending() {
        for first_ready in [0, 1] {
            let session = test_session();
            let (primary_port, primary_stats, _) = spawn_stat_missing_probe_server().await;
            let (backup_port, backup_stats, backup_bodies) =
                spawn_stat_missing_probe_server().await;
            let primary = DeadpoolConnectionProvider::builder("127.0.0.1", primary_port)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();
            let backup = DeadpoolConnectionProvider::builder("127.0.0.1", backup_port)
                .max_connections(2)
                .stat_missing(true)
                .build()
                .unwrap();
            let primary_conn = primary.checkout_connection_guard().await.unwrap();
            let backup_conn = backup.checkout_connection_guard().await.unwrap();
            let other_backup = backup.checkout_connection_guard().await.unwrap();
            let router = router_with_tiered_backends([
                (primary.clone(), 0),
                (backup.clone(), 1),
                (primary.clone(), 0),
            ]);
            let request = request_context(b"BODY <skipped@example.com>\r\n");
            let mut availability = ArticleAvailability::new();
            let mut prefetch = session
                .spawn_non_primary_tier_stat_prefetch(
                    &router,
                    &request,
                    &availability,
                    SuppressedBackends::empty(),
                    None,
                )
                .unwrap();
            for task in prefetch.detached_tasks.drain(..) {
                task.await.unwrap();
            }
            assert_eq!(backup_stats.load(Ordering::SeqCst), 0);
            availability
                .record_missing_slot(router.availability_slot(BackendId::from_index(2)).unwrap());
            let mut state = ArticleAttemptState {
                availability: &mut availability,
                client_to_backend_bytes: &mut ClientToBackendBytes::zero(),
                backend_connection: &mut None,
                unavailable_backends: &mut SuppressedBackends::empty(),
                lookup_budget: Some(super::ArticleLookupBudget::start()),
            };
            let probes = session
                .parallel_retry_stat_sweep(&router, &request, &mut state, Some(prefetch))
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                while !primary.has_checkout_waiters() {
                    primary.idle_lease_release_notified().await;
                }
                assert!(!backup.has_checkout_waiters());
                if first_ready == 1 {
                    backup_conn.release();
                    while backup_stats.load(Ordering::SeqCst) == 0 {
                        tokio::task::yield_now().await;
                    }
                    primary_conn.release();
                    probes.finish().await.unwrap();
                } else {
                    primary_conn.release();
                    probes.finish().await.unwrap();
                    backup_conn.release();
                }
                other_backup.release();
            })
            .await
            .expect("a backup must never hold up a primary checkout");
            assert_eq!(primary_stats.load(Ordering::SeqCst), 1);
            assert_eq!(backup_stats.load(Ordering::SeqCst), first_ready);
            assert_eq!(backup_bodies.load(Ordering::SeqCst), 0);
            assert!(
                !availability
                    .is_missing_slot(router.availability_slot(BackendId::from_index(1)).unwrap())
            );
        }
    }

    #[tokio::test]
    async fn speculative_stat_skips_a_saturated_backup_pool() {
        let session = test_session();
        let (primary_port, _, _) = spawn_stat_missing_probe_server().await;
        let (backup_port, backup_stats, _) = spawn_stat_missing_probe_server().await;
        let backup = DeadpoolConnectionProvider::builder("127.0.0.1", backup_port)
            .max_connections(2)
            .stat_missing(true)
            .build()
            .unwrap();
        let held = [
            backup.checkout_connection_guard().await.unwrap(),
            backup.checkout_connection_guard().await.unwrap(),
        ];
        let router = router_with_tiered_backends([
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", primary_port)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
            ),
            (backup, 1),
        ]);
        let request = request_context(b"BODY <saturated@example.com>\r\n");
        let availability = ArticleAvailability::new();
        let prefetch = session
            .spawn_non_primary_tier_stat_prefetch(
                &router,
                &request,
                &availability,
                SuppressedBackends::empty(),
                None,
            )
            .expect("eligible backup should be considered for speculative STAT");
        tokio::time::timeout(Duration::from_secs(1), prefetch.finish())
            .await
            .expect("saturated pool must not queue speculative work")
            .expect("speculative STAT task panicked");
        assert_eq!(backup_stats.load(Ordering::SeqCst), 0);
        assert_eq!(availability.missing_bits(), 0);
        drop(held);
    }

    #[tokio::test]
    async fn route_and_execute_request_dispatches_lower_tier_stat_prefetch_at_most_once() {
        let session = test_session();
        let (port0, stat0, body0) = spawn_stat_missing_probe_server().await;
        let (port1, stat1, body1) = spawn_stat_missing_probe_server().await;
        let backup = DeadpoolConnectionProvider::builder("127.0.0.1", port1)
            .max_connections(2)
            .stat_missing(true)
            .build()
            .unwrap();
        warm_idle_connections(&backup, 2).await;
        let router = router_with_tiered_backends([
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", port0)
                    .max_connections(1)
                    .stat_missing(true)
                    .build()
                    .unwrap(),
                0,
            ),
            (backup, 1),
        ]);

        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;
        let mut backend_connection = None;
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_to_client_bytes = crate::types::BackendToClientBytes::zero();
        let mut transfer_mode = crate::session::handlers::PassthroughTransferMode::Buffered;
        let mut request = request_context(b"BODY <single-prefetch@example.com>\r\n");

        session
            .route_and_execute_request(
                Arc::clone(&router),
                &mut request,
                crate::session::handlers::article_retry::RequestExecutionIo {
                    client_writer: &mut client_writer,
                    backend_connection: &mut backend_connection,
                    client_to_backend_bytes: &mut client_to_backend_bytes,
                    backend_to_client_bytes: &mut backend_to_client_bytes,
                    transfer_mode: &mut transfer_mode,
                },
            )
            .await
            .expect("route_and_execute_request should succeed");

        tokio::time::timeout(Duration::from_secs(1), async {
            while stat1.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("lower-tier STAT prefetch should complete");
        // Allow any duplicate background prefetch task a chance to run if present.
        tokio::time::sleep(Duration::from_millis(30)).await;

        assert_eq!(stat0.load(Ordering::SeqCst), 0);
        assert_eq!(body0.load(Ordering::SeqCst), 1);
        assert_eq!(
            stat1.load(Ordering::SeqCst),
            1,
            "lower-tier STAT prefetch must fire once per routed BODY request"
        );
        assert_eq!(body1.load(Ordering::SeqCst), 0);

        // A payload-caching session caches the first BODY response and serves the second
        // from cache without dispatching any lower-tier STAT prefetch.
        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let hit_session = crate::session::ClientSession::builder(
            ClientAddress::from(addr),
            BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
            Arc::new(AuthHandler::new(None, None).unwrap()),
            MetricsCollector::new(2),
        )
        .with_cache(Arc::new(UnifiedCache::memory(
            1_000_000,
            Duration::from_secs(60),
        )))
        .build();

        let mut fill_req = request_context(b"BODY <cached-no-prefetch@example.com>\r\n");
        hit_session
            .route_and_execute_request(
                Arc::clone(&router),
                &mut fill_req,
                crate::session::handlers::article_retry::RequestExecutionIo {
                    client_writer: &mut client_writer,
                    backend_connection: &mut backend_connection,
                    client_to_backend_bytes: &mut client_to_backend_bytes,
                    backend_to_client_bytes: &mut backend_to_client_bytes,
                    transfer_mode: &mut transfer_mode,
                },
            )
            .await
            .expect("cache fill request should succeed");
        tokio::time::timeout(Duration::from_secs(1), async {
            while stat1.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("single lower-tier prefetch on cache miss fill should finish");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(stat1.load(Ordering::SeqCst), 2);
        hit_session.cache.sync().await;

        let mut hit_req = request_context(b"BODY <cached-no-prefetch@example.com>\r\n");
        hit_session
            .route_and_execute_request(
                Arc::clone(&router),
                &mut hit_req,
                crate::session::handlers::article_retry::RequestExecutionIo {
                    client_writer: &mut client_writer,
                    backend_connection: &mut backend_connection,
                    client_to_backend_bytes: &mut client_to_backend_bytes,
                    backend_to_client_bytes: &mut backend_to_client_bytes,
                    transfer_mode: &mut transfer_mode,
                },
            )
            .await
            .expect("cache hit should succeed");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            stat1.load(Ordering::SeqCst),
            2,
            "cache hit must not dispatch another lower-tier STAT prefetch"
        );
    }

    #[tokio::test]
    async fn route_and_execute_request_prefetches_once_even_when_adaptive_precheck_enabled() {
        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let session = crate::session::ClientSession::builder(
            ClientAddress::from(addr),
            BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
            Arc::new(AuthHandler::new(None, None).unwrap()),
            MetricsCollector::new(2),
        )
        .with_cache(Arc::new(UnifiedCache::memory(
            1_000_000,
            Duration::from_secs(60),
        )))
        .with_adaptive_precheck(true)
        .build();

        let (port0, stat0, body0) = spawn_stat_missing_probe_server().await;
        let (port1, stat1, body1) = spawn_stat_missing_probe_server().await;
        let backup = DeadpoolConnectionProvider::builder("127.0.0.1", port1)
            .max_connections(2)
            .stat_missing(true)
            .build()
            .unwrap();
        warm_idle_connections(&backup, 2).await;
        let router = router_with_tiered_backends([
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", port0)
                    .max_connections(1)
                    .stat_missing(true)
                    .build()
                    .unwrap(),
                0,
            ),
            (backup, 1),
        ]);

        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;
        let mut backend_connection = None;
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_to_client_bytes = crate::types::BackendToClientBytes::zero();
        let mut transfer_mode = crate::session::handlers::PassthroughTransferMode::Buffered;
        let mut request = request_context(b"BODY <precheck-enabled@example.com>\r\n");

        session
            .route_and_execute_request(
                Arc::clone(&router),
                &mut request,
                crate::session::handlers::article_retry::RequestExecutionIo {
                    client_writer: &mut client_writer,
                    backend_connection: &mut backend_connection,
                    client_to_backend_bytes: &mut client_to_backend_bytes,
                    backend_to_client_bytes: &mut backend_to_client_bytes,
                    transfer_mode: &mut transfer_mode,
                },
            )
            .await
            .expect("BODY request with adaptive_precheck enabled should succeed");
        tokio::time::timeout(Duration::from_secs(1), async {
            while stat1.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("lower-tier prefetch should complete");
        tokio::time::sleep(Duration::from_millis(30)).await;

        assert_eq!(stat0.load(Ordering::SeqCst), 0);
        assert_eq!(body0.load(Ordering::SeqCst), 1);
        assert_eq!(stat1.load(Ordering::SeqCst), 1);
        assert_eq!(body1.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stat_missing_probe_requires_retry_state() {
        let request = request_context(b"BODY <missing@example.com>\r\n");
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", 119)
            .stat_missing(true)
            .build()
            .expect("provider should build");

        assert!(!super::ClientSession::should_use_stat_missing_probe(
            &provider, &request, false,
        ));
        assert!(super::ClientSession::should_use_stat_missing_probe(
            &provider, &request, true,
        ));
    }

    #[tokio::test]
    async fn checkout_retires_unhealthy_cached_batch_connection_before_reuse() {
        let session = test_session();
        let (port, accept_count) = spawn_greeting_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(2)
            .build()
            .unwrap();

        let request = request_context(b"BODY <cached-health@example.com>\r\n");
        let backend_id = BackendId::from_index(0);
        let conn = provider
            .checkout_connection_guard()
            .await
            .expect("initial pooled connection should be created")
            .activate();
        let mut backend_connection = Some(BackendLease::new(backend_id, conn));
        if let Some(lease) = backend_connection.as_mut() {
            lease
                .connection
                .get_mut()
                .queue_pending_bytes(b"stale")
                .expect("test should be able to inject queued bytes");
        }

        let guard = session
            .checkout_direct_backend_connection(
                &provider,
                backend_id,
                &request,
                &mut backend_connection,
            )
            .await
            .expect("checkout should recover with a fresh pooled connection");
        drop(guard);

        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "checkout should discard the dead cached connection and open a fresh one"
        );
    }

    #[tokio::test]
    async fn first_attempt_skips_stat_missing_probe() {
        let session = test_session();
        let (port, stat_commands, body_commands) = spawn_stat_missing_probe_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .stat_missing(true)
            .build()
            .unwrap();
        let router = router_with_backend(provider);
        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;

        let mut request = request_context(b"BODY <missing@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        let result = session
            .try_backend_for_article(&router, &mut request, &mut client_writer, &mut state, false)
            .await
            .expect("first BODY attempt should complete without transport error");

        assert!(matches!(result, BackendAttemptResult::Success));
        assert_eq!(
            stat_commands.load(Ordering::SeqCst),
            0,
            "STAT probe is retry-only and should not run on first attempt"
        );
        assert_eq!(body_commands.load(Ordering::SeqCst), 1);
        assert!(!availability.is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
        finalize_backend_connection(&mut backend_connection);
    }

    #[tokio::test]
    async fn track_stat_stores_synthetic_response_in_payload_cache() {
        let cache = Arc::new(UnifiedCache::memory(1024, Duration::from_secs(60)));
        let session = test_session_with_cache(cache.clone());
        let request = request_context(b"STAT <stat-disabled@example.com>\r\n");
        let msg_id =
            MessageId::new("<stat-disabled@example.com>".to_string()).expect("valid message id");

        session.apply_cache_action(
            CacheAction::TrackStat,
            ResponseWriteParams {
                request: &request,
                article_request: crate::command::CommandHandler::article_lookup_request(&request),
                status_code: StatusCode::new(223),
            },
            BackendId::from_index(0),
            None,
        );

        let cached = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Some(cached) = cache.get(&msg_id).await {
                    break cached;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("availability update should be recorded");

        assert_eq!(cached.status_code(), StatusCode::new(223));
        assert_eq!(cached.payload_len().get(), 0);
        assert!(!cached.has_availability_info());
        assert_eq!(cached.availability().missing_bits(), 0);
    }

    #[tokio::test]
    async fn invalid_backend_response_does_not_mark_article_missing() {
        let session = test_session();
        let (port, article_commands) =
            spawn_article_response_server(b"not a status line\r\n").await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let router = router_with_backend(provider);
        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;

        let mut request = request_context(b"BODY <bad-response@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            session.try_backend_for_article(
                &router,
                &mut request,
                &mut client_writer,
                &mut state,
                false,
            ),
        )
        .await
        .expect("invalid response attempt should not hang")
        .expect("invalid response attempt should be handled as unavailable");

        assert!(matches!(result, BackendAttemptResult::BackendUnavailable));
        assert_eq!(article_commands.load(Ordering::SeqCst), 1);
        assert_eq!(availability.missing_bits(), 0);
        assert_eq!(availability.missing_bits(), 0);
        assert_eq!(unavailable_backends.bits(), 0b0000_0001);
    }

    #[tokio::test]
    async fn connection_failure_suppresses_backend_for_current_request() {
        let session = test_session();
        let port = spawn_connection_failure_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let router = router_with_backend(provider);
        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;

        let mut request = request_context(b"BODY <connection-failure@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        let result = tokio::time::timeout(
            Duration::from_secs(1),
            session.try_backend_for_article(
                &router,
                &mut request,
                &mut client_writer,
                &mut state,
                false,
            ),
        )
        .await
        .expect("connection failure attempt should not hang")
        .expect("connection failure should be handled as unavailable");

        assert!(matches!(result, BackendAttemptResult::BackendUnavailable));
        assert_eq!(availability.missing_bits(), 0);
        assert_eq!(availability.missing_bits(), 0);
        assert_eq!(unavailable_backends.bits(), 0b0000_0001);
    }

    #[tokio::test]
    async fn invalid_backend_response_retries_next_same_tier_without_poisoning_availability() {
        let session = test_session();
        let (bad_port, bad_article_commands) =
            spawn_article_response_server(b"not a status line\r\n").await;
        let good_response = b"222 0 <found@example.com> body follows\r\npayload\r\n.\r\n";
        let (good_port, good_article_commands) = spawn_article_response_server(good_response).await;
        let router = router_with_tiered_backends([
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", bad_port)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
            ),
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", good_port)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
            ),
        ]);
        let (mut client_writer, mut client_read, _client_write) = client_writer_pair().await;

        let mut request = request_context(b"BODY <found@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        let first = session
            .try_backend_for_article(&router, &mut request, &mut client_writer, &mut state, false)
            .await
            .expect("invalid response should be handled");
        assert!(matches!(first, BackendAttemptResult::BackendUnavailable));
        assert_eq!(state.availability.missing_bits(), 0);
        assert_eq!(state.availability.missing_bits(), 0);
        assert_eq!(state.unavailable_backends.bits(), 0b0000_0001);

        let second = session
            .try_backend_for_article(&router, &mut request, &mut client_writer, &mut state, true)
            .await
            .expect("same-tier retry should succeed");
        assert!(matches!(second, BackendAttemptResult::Success));
        assert_eq!(bad_article_commands.load(Ordering::SeqCst), 1);
        assert_eq!(good_article_commands.load(Ordering::SeqCst), 1);
        assert_eq!(availability.missing_bits(), 0);
        assert_eq!(availability.missing_bits(), 0);
        assert_eq!(request.backend_id(), Some(BackendId::from_index(1)));
        finalize_backend_connection(&mut backend_connection);

        let mut written = vec![0; good_response.len()];
        tokio::time::timeout(Duration::from_secs(1), client_read.read_exact(&mut written))
            .await
            .expect("client response should be readable")
            .expect("client read should succeed");
        assert_eq!(written, good_response);
    }

    #[tokio::test]
    async fn setup_timeout_uses_the_next_backend() {
        let stalled_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_addr = stalled_listener.local_addr().unwrap();
        let good_response = b"222 0 <found@example.com> body follows\r\npayload\r\n.\r\n";
        let (good_port, good_article_commands) = spawn_article_response_server(good_response).await;
        let stalled =
            DeadpoolConnectionProvider::builder(stalled_addr.ip().to_string(), stalled_addr.port())
                .max_connections(1)
                .build()
                .unwrap();
        let router = router_with_tiered_backends([
            (stalled.clone(), 0),
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", good_port)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
            ),
        ]);
        let session = test_session();
        let (mut client_writer, mut client_read, _client_write) = client_writer_pair().await;
        let mut request = request_context(b"BODY <found@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();

        let mut attempt = tokio::spawn(async move {
            let mut state = ArticleAttemptState {
                availability: &mut availability,
                client_to_backend_bytes: &mut client_to_backend_bytes,
                backend_connection: &mut backend_connection,
                unavailable_backends: &mut unavailable_backends,
                lookup_budget: None,
            };
            let first = session
                .try_backend_for_article(
                    &router,
                    &mut request,
                    &mut client_writer,
                    &mut state,
                    false,
                )
                .await;
            let second = session
                .try_backend_for_article(
                    &router,
                    &mut request,
                    &mut client_writer,
                    &mut state,
                    true,
                )
                .await;
            let mut written = vec![0; good_response.len()];
            let read = client_read.read_exact(&mut written).await;
            (
                first,
                second,
                state.unavailable_backends.bits(),
                written,
                read,
                request.backend_id(),
            )
        });

        let (first_socket, _) = tokio::select! {
            accepted = stalled_listener.accept() => accepted.unwrap(),
            _ = &mut attempt => panic!("attempt finished before the stalled backend accepted"),
        };
        tokio::spawn(async move {
            let _held = first_socket;
            std::future::pending::<()>().await;
        });
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            !attempt.is_finished(),
            "setup timeout finished before its deadline"
        );

        tokio::time::pause();
        tokio::time::advance(crate::constants::timeout::CONNECTION + Duration::from_millis(1))
            .await;
        tokio::time::resume();

        // SetupTimeout must skip same-backend retry so the next backend is tried immediately
        // instead of stalling for a second CONNECTION timeout.
        let (first, second, unavailable_bits, written, read, backend_id) =
            tokio::time::timeout(Duration::from_secs(2), attempt)
                .await
                .expect("the next backend was not reached after the setup deadline")
                .expect("backend fallback panicked");
        let first = first.expect("setup timeout should stay a backend failure");
        assert!(matches!(first, BackendAttemptResult::BackendUnavailable));
        assert_eq!(unavailable_bits, 0b0000_0001);
        assert_eq!(
            crate::pool::ConnectionProvider::status(&stalled)
                .created
                .get(),
            0,
            "a timed-out setup returned a connection to the pool"
        );
        let second = second.expect("the next backend should serve the article");
        assert!(matches!(second, BackendAttemptResult::Success));
        assert_eq!(backend_id, Some(BackendId::from_index(1)));
        assert_eq!(good_article_commands.load(Ordering::SeqCst), 1);
        read.expect("client read should succeed");
        assert_eq!(written, good_response);
    }

    #[tokio::test]
    async fn backend_eof_after_status_suppresses_backend_for_current_request() {
        let session = test_session();
        let (bad_port, bad_article_commands) = spawn_article_response_then_close_server(
            b"222 0 <found@example.com> body follows\r\npartial body\r\n",
        )
        .await;
        let good_response = b"222 0 <found@example.com> body follows\r\npayload\r\n.\r\n";
        let (good_port, good_article_commands) = spawn_article_response_server(good_response).await;
        let router = router_with_tiered_backends([
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", bad_port)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
            ),
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", good_port)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
            ),
        ]);
        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;

        let mut request = request_context(b"BODY <found@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        let first = session
            .try_backend_for_article(&router, &mut request, &mut client_writer, &mut state, false)
            .await;
        assert!(matches!(first, Err(SessionError::Backend(_))));
        assert_eq!(state.availability.missing_bits(), 0);
        assert_eq!(state.availability.missing_bits(), 0);
        assert_eq!(state.unavailable_backends.bits(), 0b0000_0001);

        let second = session
            .try_backend_for_article(&router, &mut request, &mut client_writer, &mut state, true)
            .await
            .expect("same-tier retry should continue after backend EOF");
        assert!(matches!(second, BackendAttemptResult::Success));
        assert_eq!(bad_article_commands.load(Ordering::SeqCst), 1);
        assert_eq!(good_article_commands.load(Ordering::SeqCst), 1);
        assert_eq!(request.backend_id(), Some(BackendId::from_index(1)));
        finalize_backend_connection(&mut backend_connection);
    }

    #[tokio::test]
    async fn uncaptured_article_cache_action_records_availability() {
        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(AuthHandler::new(None, None).unwrap());
        let metrics = MetricsCollector::new(1);
        let cache = Arc::new(crate::cache::UnifiedCache::memory(
            1000,
            Duration::from_secs(60),
        ));
        let session = crate::session::ClientSession::builder(
            ClientAddress::from(addr),
            buffer_pool,
            auth_handler,
            metrics,
        )
        .with_cache(cache)
        .build();
        let backend_id = BackendId::from_index(0);
        let request = request_context(b"ARTICLE <large@example.com>\r\n");
        let msg_id = crate::types::MessageId::new("<large@example.com>".to_string()).unwrap();

        session.apply_cache_action(
            crate::session::routing::CacheAction::CaptureArticle,
            ResponseWriteParams {
                request: &request,
                article_request: crate::command::CommandHandler::article_lookup_request(&request),
                status_code: StatusCode::new(220),
            },
            backend_id,
            None,
        );

        let cached = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if let Some(cached) = session.cache.get(&msg_id).await {
                    break cached;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("availability update should be recorded");

        assert_eq!(cached.status_code(), StatusCode::new(220));
        assert_eq!(cached.payload_len().get(), 0);
        assert!(!cached.has_availability_info());
        assert_eq!(cached.availability().missing_bits(), 0);
    }

    #[tokio::test]
    async fn transient_invalid_replies_do_not_escalate_to_backup_tier() {
        let session = test_session();
        let (bad0_port, bad0_article_commands) =
            spawn_article_response_server(b"bad zero\r\n").await;
        let (bad1_port, bad1_article_commands) =
            spawn_article_response_server(b"bad one\r\n").await;
        let (backup_port, backup_article_commands) =
            spawn_article_response_server(b"222 0 <backup@example.com>\r\npayload\r\n.\r\n").await;
        let router = router_with_tiered_backends([
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", bad0_port)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
            ),
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", bad1_port)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
            ),
            (
                DeadpoolConnectionProvider::builder("127.0.0.1", backup_port)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                1,
            ),
        ]);
        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;

        let mut request = request_context(b"BODY <bad-response@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        for (index, expected_mask) in [0b0000_0001, 0b0000_0011].into_iter().enumerate() {
            let result = session
                .try_backend_for_article(
                    &router,
                    &mut request,
                    &mut client_writer,
                    &mut state,
                    index > 0,
                )
                .await
                .expect("invalid response should be handled");
            assert!(matches!(result, BackendAttemptResult::BackendUnavailable));
            assert_eq!(state.unavailable_backends.bits(), expected_mask);
        }

        let exhausted = session
            .try_backend_for_article(&router, &mut request, &mut client_writer, &mut state, true)
            .await
            .expect("tier exhaustion should be reported without transport failure");
        assert!(matches!(
            exhausted,
            BackendAttemptResult::NoRetryableBackend
        ));
        assert_eq!(bad0_article_commands.load(Ordering::SeqCst), 1);
        assert_eq!(bad1_article_commands.load(Ordering::SeqCst), 1);
        assert_eq!(backup_article_commands.load(Ordering::SeqCst), 0);
        assert_eq!(availability.missing_bits(), 0);
        assert_eq!(availability.missing_bits(), 0);
        finalize_backend_connection(&mut backend_connection);
    }

    #[tokio::test]
    async fn flush_disconnect_after_owned_response_reuses_backend_connection() {
        let session = test_session();
        let (port, accept_count) = spawn_greeting_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(5)
            .build()
            .unwrap();
        let conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        let guard = conn;
        let request = request_context(b"STAT <test@example.com>\r\n");
        let mut client_write = FlushFailWriter::new();
        let mut backend_bytes = BufferPool::new(BufferSize::try_new(8192).unwrap(), 1).acquire();
        backend_bytes.copy_from_slice(b"223 0 <test@example.com> status\r\n");

        let backend_bytes = crate::session::backend::ClassifiedResponse::read_for_test(
            &mut tokio::io::empty(),
            &request,
            backend_bytes,
        )
        .await
        .unwrap();
        let attempt = PreparedBackendAttempt::for_test(
            guard,
            backend_bytes,
            &session.buffer_pool,
            BackendId::from_index(0),
        );
        let err = session
            .write_successful_backend_response(
                attempt,
                &mut client_write,
                ResponseWriteContext {
                    request: &request,
                    article_request: None,
                },
                None,
            )
            .await
            .expect_err("flush should fail with client disconnect");

        assert!(matches!(
            err,
            crate::session::SessionError::ClientDisconnect(_)
        ));
        assert_eq!(client_write.writes, b"223 0 <test@example.com> status\r\n");

        let reused = provider.checkout_connection_guard().await.unwrap();
        reused.release();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            1,
            "client-side flush failure after a clean owned response must not retire the backend connection"
        );
    }

    #[tokio::test]
    #[should_panic(expected = "cannot release a backend exchange before completing its response")]
    async fn dropping_a_receiving_response_cannot_claim_successful_completion() {
        let (port, _) = spawn_greeting_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(5)
            .build()
            .unwrap();
        let conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let request = request_context(b"STAT <test@example.com>\r\n");
        let mut backend_bytes = BufferPool::new(BufferSize::try_new(8192).unwrap(), 1).acquire();
        backend_bytes.copy_from_slice(b"223 0 <test@example.com> status\r\n");
        let response = crate::session::backend::ClassifiedResponse::read_for_test(
            &mut tokio::io::empty(),
            &request,
            backend_bytes,
        )
        .await
        .unwrap();
        let pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 1);
        let mut exchange = crate::session::backend::BackendResponseExchange::new_for_test(
            conn,
            response,
            &pool,
            BackendId::from_index(0),
        );

        drop(exchange.receiving().unwrap());
        let _ = exchange.into_connection();
    }

    #[tokio::test]
    async fn write_disconnect_after_complete_retained_response_reuses_backend_connection() {
        let session = test_session();
        let (port, accept_count) = spawn_greeting_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(5)
            .build()
            .unwrap();
        let conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        let guard = conn;
        let request = request_context(b"ARTICLE <test@example.com>\r\n");
        let mut client_write = WriteFailWriter;
        let mut backend_bytes = BufferPool::new(BufferSize::try_new(8192).unwrap(), 1).acquire();
        backend_bytes.copy_from_slice(b"220 Article follows\r\nbody\r\n.\r\n");

        let backend_bytes = crate::session::backend::ClassifiedResponse::read_for_test(
            &mut tokio::io::empty(),
            &request,
            backend_bytes,
        )
        .await
        .unwrap();
        let attempt = PreparedBackendAttempt::for_test(
            guard,
            backend_bytes,
            &session.buffer_pool,
            BackendId::from_index(0),
        );
        let err = session
            .write_successful_backend_response(
                attempt,
                &mut client_write,
                ResponseWriteContext {
                    request: &request,
                    article_request: crate::command::CommandHandler::article_lookup_request(
                        &request,
                    ),
                },
                None,
            )
            .await
            .expect_err("client write should fail after the framer completed the response");

        assert!(matches!(
            err,
            crate::session::SessionError::ClientDisconnect(_)
        ));

        let reused = provider.checkout_connection_guard().await.unwrap();
        reused.release();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            1,
            "client write failure after a complete framed response must not retire the backend connection"
        );
    }

    #[tokio::test]
    async fn write_disconnect_with_packed_trailing_bytes_retires_backend_connection() {
        let session = test_session();
        let (port, accept_count) = spawn_greeting_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(5)
            .build()
            .unwrap();
        let conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        let guard = conn;
        let request = request_context(b"ARTICLE <test@example.com>\r\n");
        let mut client_write = WriteFailWriter;
        let mut backend_bytes = BufferPool::new(BufferSize::try_new(8192).unwrap(), 1).acquire();
        backend_bytes.copy_from_slice(
            b"220 Article follows\r\nbody\r\n.\r\n223 0 <next@example.com> status\r\n",
        );

        let backend_bytes = crate::session::backend::ClassifiedResponse::read_for_test(
            &mut tokio::io::empty(),
            &request,
            backend_bytes,
        )
        .await
        .unwrap();
        let attempt = PreparedBackendAttempt::for_test(
            guard,
            backend_bytes,
            &session.buffer_pool,
            BackendId::from_index(0),
        );
        let err = session
            .write_successful_backend_response(
                attempt,
                &mut client_write,
                ResponseWriteContext {
                    request: &request,
                    article_request: None,
                },
                None,
            )
            .await
            .expect_err("packed trailing bytes plus client write failure must be terminal");

        assert!(matches!(
            err,
            crate::session::SessionError::ClientDisconnect(_)
        ));

        let replacement = provider.checkout_connection_guard().await.unwrap();
        replacement.release();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "client write failure with queued backend bytes must retire the connection"
        );
    }

    #[tokio::test]
    async fn single_in_flight_client_disconnect_returns_borrowed_stateful_connection_to_owner() {
        use super::PipelineReusePolicy;
        use crate::pool::{StatefulConnectionSession, StatefulExitDisposition};
        use crate::session::response_transfer::ResponseTransferError;

        let (port, accept_count) = spawn_greeting_server().await;
        let session = test_session();
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();

        let owner_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut stateful_session = StatefulConnectionSession::new(owner_guard);
        stateful_session.park();

        let request = request_context(b"ARTICLE <test@example.com>\r\n");
        let mut borrowed = provider
            .checkout_connection_guard_for_request(&request)
            .await
            .unwrap()
            .activate();
        assert!(borrowed.is_borrowed_stateful());

        // Simulate a completed backend frame whose client write failed on disconnect.
        let _ = borrowed.stream_mut();
        borrowed.mark_response_complete();
        let err = ResponseTransferError::ClientDisconnect(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "client disconnected",
        ));

        let session_err = session.handle_response_transfer_error_with_policy(
            borrowed,
            BackendId::from_index(0),
            &request,
            err,
            PipelineReusePolicy::SingleInFlight,
        );
        assert!(matches!(session_err, SessionError::ClientDisconnect(_)));

        // SingleInFlight + Healthy must return the clean socket back to its stateful owner.
        stateful_session
            .reclaim()
            .await
            .expect("single-in-flight client disconnect after complete frame must return borrowed socket to owner");
        stateful_session.finish(StatefulExitDisposition::RetireClient);
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn multiple_in_flight_client_disconnect_retires_borrowed_stateful_connection() {
        use super::PipelineReusePolicy;
        use crate::pool::{ReclaimError, StatefulConnectionSession};
        use crate::session::response_transfer::ResponseTransferError;

        let (port, _accept_count) = spawn_greeting_server().await;
        let session = test_session();
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();

        let owner_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut stateful_session = StatefulConnectionSession::new(owner_guard);
        stateful_session.park();

        let request = request_context(b"ARTICLE <test@example.com>\r\n");
        let mut borrowed = provider
            .checkout_connection_guard_for_request(&request)
            .await
            .unwrap()
            .activate();
        assert!(borrowed.is_borrowed_stateful());

        let _ = borrowed.stream_mut();
        borrowed.mark_response_complete();
        let err = ResponseTransferError::ClientDisconnect(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "client disconnected",
        ));

        let session_err = session.handle_response_transfer_error_with_policy(
            borrowed,
            BackendId::from_index(0),
            &request,
            err,
            PipelineReusePolicy::MultipleInFlight,
        );
        assert!(matches!(session_err, SessionError::ClientDisconnect(_)));

        // MultipleInFlight leaves pipelined responses unread, so it must still retire the slot.
        assert_eq!(
            stateful_session.reclaim().await.err(),
            Some(ReclaimError::Retired)
        );
    }

    #[tokio::test]
    async fn retire_session_fatal_client_disconnect_retires_borrowed_stateful_connection() {
        use super::PipelineReusePolicy;
        use crate::pool::{ReclaimError, StatefulConnectionSession};
        use crate::session::response_transfer::ResponseTransferError;

        let (port, _accept_count) = spawn_greeting_server().await;
        let session = test_session();
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();

        let owner_guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut stateful_session = StatefulConnectionSession::new(owner_guard);
        stateful_session.park();

        let request = request_context(b"ARTICLE <test@example.com>\r\n");
        let mut borrowed = provider
            .checkout_connection_guard_for_request(&request)
            .await
            .unwrap()
            .activate();
        assert!(borrowed.is_borrowed_stateful());

        let _ = borrowed.stream_mut();
        borrowed.mark_response_complete();
        let err = ResponseTransferError::ClientDisconnect(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "client disconnected",
        ));

        let session_err = session.handle_response_transfer_error_with_policy(
            borrowed,
            BackendId::from_index(0),
            &request,
            err,
            PipelineReusePolicy::RetireSessionFatal,
        );
        assert!(matches!(session_err, SessionError::ClientDisconnect(_)));

        // Earlier session-fatal status in the same batch must still retire the socket even when
        // the trailing response itself looks clean.
        assert_eq!(
            stateful_session.reclaim().await.err(),
            Some(ReclaimError::Retired)
        );
    }

    #[tokio::test]
    async fn incomplete_client_write_and_local_pipe_retire_without_cooldown_or_backend_error() {
        use super::PipelineReusePolicy;
        use crate::session::response_transfer::ResponseTransferError;

        let (port, _accept_count) = spawn_greeting_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(2)
            .build()
            .unwrap();
        let request = request_context(b"ARTICLE <test@example.com>\r\n");
        let bid = BackendId::from_index(0);

        for (label, use_passthrough, err) in [
            (
                "passthrough client write",
                true,
                ResponseTransferError::ClientWrite(std::io::Error::from(
                    std::io::ErrorKind::TimedOut,
                )),
            ),
            (
                "non-passthrough client disconnect",
                false,
                ResponseTransferError::ClientDisconnect(std::io::Error::from(
                    std::io::ErrorKind::BrokenPipe,
                )),
            ),
            (
                "non-passthrough client write",
                false,
                ResponseTransferError::ClientWrite(std::io::Error::from(
                    std::io::ErrorKind::TimedOut,
                )),
            ),
            (
                "passthrough local pipe",
                true,
                ResponseTransferError::LocalPipe(anyhow::anyhow!("discard failed"))
                    .after_client_delivery(),
            ),
            (
                "non-passthrough local pipe",
                false,
                ResponseTransferError::LocalPipe(anyhow::anyhow!("discard failed"))
                    .after_client_delivery(),
            ),
        ] {
            let session = test_session();
            let conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            assert!(!conn.response_is_complete());
            let session_err = if use_passthrough {
                session.handle_passthrough_response_transfer_error(
                    conn,
                    bid,
                    &request,
                    err,
                    PipelineReusePolicy::SingleInFlight,
                )
            } else {
                session.handle_response_transfer_error_with_policy(
                    conn,
                    bid,
                    &request,
                    err,
                    PipelineReusePolicy::SingleInFlight,
                )
            };
            assert!(
                session_err.is_client_error() || session_err.is_local_pipe_error(),
                "{label}: expected client or local pipe error, got {session_err:?}"
            );
            assert_eq!(
                session.metrics.snapshot(None).backend_stats[0].errors.get(),
                0,
                "{label}: must not charge backend error metric"
            );
            assert_eq!(
                provider.status_counts().max_size,
                provider.max_size(),
                "{label}: must not shrink pool max_size with cooldown"
            );
        }
    }

    #[tokio::test]
    async fn complete_stat_probe_reuses_403_and_retires_340() {
        let (port, accept_count) = spawn_greeting_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 2);
        let stat_req = request_context(b"STAT <probe@example.com>\r\n");

        let conn_403 = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut cursor_403 = std::io::Cursor::new(b"403 Service unavailable\r\n".as_slice());
        let response_403 = crate::session::backend::ClassifiedResponse::read_for_test(
            &mut cursor_403,
            &stat_req,
            pool.acquire(),
        )
        .await
        .unwrap();
        let exchange_403 = crate::session::backend::BackendResponseExchange::new_for_test(
            conn_403,
            response_403,
            &pool,
            BackendId::from_index(0),
        );
        assert_eq!(
            super::complete_stat_probe(exchange_403)
                .await
                .clean_status(),
            Some(StatusCode::new(403))
        );

        let conn_340 = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            1,
            "403 STAT reply must return the clean connection to the pool"
        );
        let mut cursor_340 = std::io::Cursor::new(b"340 Send more input\r\n".as_slice());
        let response_340 = crate::session::backend::ClassifiedResponse::read_for_test(
            &mut cursor_340,
            &stat_req,
            pool.acquire(),
        )
        .await
        .unwrap();
        let exchange_340 = crate::session::backend::BackendResponseExchange::new_for_test(
            conn_340,
            response_340,
            &pool,
            BackendId::from_index(0),
        );
        assert_eq!(
            super::complete_stat_probe(exchange_340)
                .await
                .clean_status(),
            None
        );

        let fresh = provider.checkout_connection_guard().await.unwrap();
        fresh.release();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "340 STAT reply must retire the connection instead of reusing it"
        );
    }

    #[tokio::test]
    async fn direct_retry_stat_probe_rejects_340_and_retires_connection() {
        use crate::protocol::RequestKind;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let body_commands = Arc::new(AtomicUsize::new(0));
        let accepts = Arc::clone(&accept_count);
        let bodies = Arc::clone(&body_commands);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepts.fetch_add(1, Ordering::SeqCst);
                let bodies = Arc::clone(&bodies);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let reply = match RequestContext::parse(&line).map(|r| r.kind()) {
                                    Some(RequestKind::Stat) => {
                                        b"340 Send more input\r\n".as_slice()
                                    }
                                    Some(RequestKind::Body | RequestKind::Article) => {
                                        bodies.fetch_add(1, Ordering::SeqCst);
                                        b"222 0 <found@example.com> body follows\r\npayload\r\n.\r\n"
                                            .as_slice()
                                    }
                                    Some(RequestKind::Date) => b"111 20260526120000\r\n".as_slice(),
                                    Some(RequestKind::Quit) => {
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

        let session = test_session();
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .stat_missing(true)
            .build()
            .unwrap();
        let backend = crate::router::ArticleBackend::from_availability(
            BackendId::from_index(0),
            &ArticleAvailability::new(),
        )
        .unwrap();
        let request = request_context(b"BODY <probe340@example.com>\r\n");
        let mut backend_connection = None;

        let err = session
            .execute_backend_attempt(
                &provider,
                &backend,
                &request,
                &mut backend_connection,
                true,
                None,
            )
            .await
            .err()
            .expect("340 STAT probe reply must fail before sending BODY");
        assert!(
            err.to_string().contains("STAT miss probe"),
            "unexpected error: {err}"
        );
        assert_eq!(body_commands.load(Ordering::SeqCst), 0);

        let fresh = provider.checkout_connection_guard().await.unwrap();
        fresh.release();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "340 direct STAT probe must retire the connection"
        );
    }

    #[tokio::test]
    async fn direct_article_execution_counts_command_once_and_records_user_bytes() {
        const RESPONSE: &[u8] = b"222 0 <once@example.com> body follows\r\npayload\r\n.\r\n";
        let (port, article_commands) = spawn_article_response_server(RESPONSE).await;

        let session = test_session();
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(2)
            .build()
            .unwrap();
        let router = router_with_backend(provider);

        let mut request = request_context(b"BODY <once@example.com>\r\n");
        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        let result = session
            .try_backend_for_article(&router, &mut request, &mut client_writer, &mut state, false)
            .await
            .unwrap();
        assert!(matches!(result, BackendAttemptResult::Success));
        assert_eq!(article_commands.load(Ordering::SeqCst), 1);
        finalize_backend_connection(&mut backend_connection);

        let snapshot = session.metrics.snapshot(None);
        assert_eq!(snapshot.backend_stats[0].total_commands.get(), 1);
        assert_eq!(
            snapshot.backend_stats[0].bytes_sent.as_u64(),
            b"BODY <once@example.com>\r\n".len() as u64
        );
        assert_eq!(
            snapshot.backend_stats[0].bytes_received.as_u64(),
            RESPONSE.len() as u64
        );
        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        assert_eq!(anon.total_commands.get(), 1);
        assert_eq!(
            anon.bytes_sent.as_u64(),
            b"BODY <once@example.com>\r\n".len() as u64
        );
        assert_eq!(anon.bytes_received.as_u64(), RESPONSE.len() as u64);
    }

    #[test]
    fn backend_timing_sampling_is_thread_local() {
        // Align this thread onto a sample boundary, then verify the next call does not sample.
        while !super::should_sample_backend_timing() {}
        assert!(!super::should_sample_backend_timing());

        // A freshly spawned thread always starts with its own counter at 0.
        let first_on_new_thread = std::thread::spawn(super::should_sample_backend_timing)
            .join()
            .unwrap();
        assert!(first_on_new_thread);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn d1_splice_fallback_invalid_status_suppresses_primary_and_recovers() {
        const INVALID_REPLY: &[u8] = b"GARBAGE_NOT_AN_NNTP_STATUS\r\n";
        const VALID_REPLY: &[u8] = b"220 0 <recover@example.com> article follows\r\nbody\r\n.\r\n";

        let (bad_port, bad_commands) = spawn_article_response_server(INVALID_REPLY).await;
        let (good_port, good_commands) = spawn_article_response_server(VALID_REPLY).await;

        let bad_provider = DeadpoolConnectionProvider::builder("127.0.0.1", bad_port)
            .max_connections(1)
            .build()
            .unwrap();
        let good_provider = DeadpoolConnectionProvider::builder("127.0.0.1", good_port)
            .max_connections(1)
            .build()
            .unwrap();
        let router = router_with_tiered_backends([(bad_provider, 0), (good_provider, 0)]);

        let session = test_session();
        let mut request = request_context(b"ARTICLE <recover@example.com>\r\n");
        let req_wire_len = request.request_wire_len().get();
        let (mut client_writer, mut client_read, _client_write) = client_writer_pair().await;
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        let first = session
            .try_backend_for_article_with_transfer_mode(
                &router,
                &mut request,
                &mut client_writer,
                &mut state,
                false,
                crate::session::handlers::PassthroughTransferMode::SpliceLargeBodies,
            )
            .await
            .expect("invalid status on splice fallback must not error session or panic");
        assert!(matches!(first, BackendAttemptResult::BackendUnavailable));
        assert!(
            state
                .unavailable_backends
                .contains(BackendId::from_index(0))
        );
        assert_eq!(state.client_to_backend_bytes.as_u64(), req_wire_len as u64);
        assert_eq!(bad_commands.load(Ordering::SeqCst), 1);

        let second = session
            .try_backend_for_article_with_transfer_mode(
                &router,
                &mut request,
                &mut client_writer,
                &mut state,
                true,
                crate::session::handlers::PassthroughTransferMode::SpliceLargeBodies,
            )
            .await
            .expect("second eligible backend must recover");
        assert!(matches!(second, BackendAttemptResult::Success));
        assert_eq!(good_commands.load(Ordering::SeqCst), 1);
        finalize_backend_connection(&mut backend_connection);

        let mut received = vec![0u8; VALID_REPLY.len()];
        client_read.read_exact(&mut received).await.unwrap();
        assert_eq!(received, VALID_REPLY);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn mid_splice_client_disconnect_retires_via_fail_client_without_error_metrics() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_clone = Arc::clone(&accepts);
        let (chunk2_tx, chunk2_rx) = tokio::sync::watch::channel(false);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepts_clone.fetch_add(1, Ordering::SeqCst);
                let mut gate_rx = chunk2_rx.clone();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        match crate::protocol::RequestContext::parse(line.as_bytes())
                            .map(|req| req.kind())
                        {
                            Some(crate::protocol::RequestKind::Compress) => {
                                let _ = write_half.write_all(b"500 Not supported\r\n").await;
                            }
                            Some(crate::protocol::RequestKind::Mode) => {
                                let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                            }
                            Some(crate::protocol::RequestKind::Quit) => {
                                let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                break;
                            }
                            Some(crate::protocol::RequestKind::Article) => {
                                let mut chunk1 = b"220 0 <mid-abort@example.com>\r\n".to_vec();
                                chunk1.extend(std::iter::repeat_n(b'X', 64 * 1024));
                                if write_half.write_all(&chunk1).await.is_err() {
                                    break;
                                }
                                let _ = write_half.flush().await;
                                let _ = gate_rx.wait_for(|&go| go).await;
                                let mut chunk2 = vec![b'Y'; 128 * 1024];
                                chunk2.extend_from_slice(b"\r\n.\r\n");
                                if write_half.write_all(&chunk2).await.is_err() {
                                    break;
                                }
                            }
                            _ => {
                                let _ = write_half.write_all(b"500 Unknown\r\n").await;
                            }
                        }
                        line.clear();
                    }
                });
            }
        });

        let mut server_cfg =
            crate::config::Server::builder("127.0.0.1", crate::types::Port::try_new(port).unwrap())
                .name("mid-abort-backend")
                .max_connections(crate::types::MaxConnections::try_new(2).unwrap())
                .build()
                .unwrap();
        server_cfg.replacement_cooldown = Some(Duration::from_secs(10));
        server_cfg.compress = Some(false);
        let provider =
            DeadpoolConnectionProvider::from_server_config(&server_cfg, 64 * 1024, 64 * 1024)
                .unwrap();
        let router = router_with_backend(provider.clone());
        let session = test_session();

        let mut request = request_context(b"ARTICLE <mid-abort@example.com>\r\n");
        let (mut client_writer, mut client_read, client_write) = client_writer_pair().await;
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: None,
        };

        let killer = tokio::spawn(async move {
            let mut prefix = [0u8; 64];
            client_read.read_exact(&mut prefix).await.unwrap();
            drop(client_read);
            drop(client_write);
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = chunk2_tx.send(true);
        });

        let err = session
            .try_backend_for_article_with_transfer_mode(
                &router,
                &mut request,
                &mut client_writer,
                &mut state,
                false,
                crate::session::handlers::PassthroughTransferMode::SpliceLargeBodies,
            )
            .await
            .err()
            .expect("mid-splice disconnect must return Err(ClientDisconnect)");
        killer.await.unwrap();

        assert!(
            matches!(err, SessionError::ClientDisconnect(_)),
            "expected SessionError::ClientDisconnect, got {err:?}"
        );
        assert_eq!(
            session.metrics.snapshot(None).backend_stats[0].errors.get(),
            0,
            "mid-splice client disconnect must not charge backend error metrics"
        );
        assert_eq!(
            provider.status_counts().max_size,
            2,
            "mid-splice client disconnect must retire via fail_client() without cooldown"
        );
        assert!(
            !state
                .unavailable_backends
                .contains(BackendId::from_index(0))
        );
        let fresh = provider.checkout_connection_guard().await.unwrap();
        fresh.release();
        assert_eq!(
            accepts.load(Ordering::SeqCst),
            2,
            "dirty mid-splice connection must be retired rather than returned to pool"
        );
    }

    #[tokio::test]
    async fn packed_window_client_disconnect_retires_dirty_without_error_metrics() {
        let session = test_session();
        let (port, accept_count) = spawn_greeting_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(2)
            .build()
            .unwrap();

        let resp0 = b"220 0 <pack-err-0@example.com>\r\nBody 0\r\n.\r\n";
        let resp1 = b"220 0 <pack-err-1@example.com>\r\nBody 1\r\n.\r\n";
        let partial2 = b"220 0 <pack-err-2@example.com>\r\nPartial";

        // Case 1: Client disconnect during packed write with remaining in-flight / leftover
        // retires the backend via fail_client() without charging backend error metrics or cooldown.
        {
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let mut buf = session.buffer_pool.acquire();
            buf.copy_from_slice(
                &[resp0.as_slice(), resp1.as_slice(), partial2.as_slice()].concat(),
            );
            let len = buf.initialized();
            conn.stream_mut()
                .queue_pooled_pending_bytes_first(buf, 0..len)
                .unwrap();

            let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
            batch.push_for_test(request_context(b"ARTICLE <pack-err-0@example.com>\r\n"));
            batch.push_for_test(request_context(b"ARTICLE <pack-err-1@example.com>\r\n"));
            batch.push_for_test(request_context(b"ARTICLE <pack-err-2@example.com>\r\n"));

            let backend_id = BackendId::from_index(0);
            let mut availability = crate::cache::ArticleAvailability::new();
            let backend = ArticleBackend::from_availability(backend_id, &availability).unwrap();
            let mut bytes = BackendToClientBytes::default();
            let mut writer = WriteFailWriter;

            let err = session
                .forward_packed_window_responses(
                    conn,
                    &mut writer,
                    PackedWindowForwardContext {
                        backend: &backend,
                        batch: &mut batch,
                        start_index: 0,
                        consecutive_sent: 3,
                        in_flight: 3,
                        first_availability: &mut availability,
                        backend_to_client_bytes: &mut bytes,
                    },
                )
                .await
                .err()
                .expect("client write failure must return error");

            assert!(matches!(
                err,
                AlreadySentResponseError::Transfer(SessionError::ClientDisconnect(_))
            ));
            assert_eq!(
                session.metrics.snapshot(None).backend_stats[0].errors.get(),
                0
            );
            assert_eq!(provider.status_counts().max_size, 2);

            let fresh = provider.checkout_connection_guard().await.unwrap();
            fresh.release();
            assert_eq!(
                accept_count.load(Ordering::SeqCst),
                2,
                "dirty packed connection with remaining in-flight/leftover must be retired"
            );
        }

        // Case 2: Client disconnect when all in-flight responses were packed cleanly with no
        // leftover bytes reuses the healthy backend connection without opening a new one.
        {
            let mut conn = provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .activate();
            let mut buf = session.buffer_pool.acquire();
            buf.copy_from_slice(&[resp0.as_slice(), resp1.as_slice()].concat());
            let len = buf.initialized();
            conn.stream_mut()
                .queue_pooled_pending_bytes_first(buf, 0..len)
                .unwrap();

            let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
            batch.push_for_test(request_context(b"ARTICLE <pack-err-0@example.com>\r\n"));
            batch.push_for_test(request_context(b"ARTICLE <pack-err-1@example.com>\r\n"));

            let backend_id = BackendId::from_index(0);
            let mut availability = crate::cache::ArticleAvailability::new();
            let backend = ArticleBackend::from_availability(backend_id, &availability).unwrap();
            let mut bytes = BackendToClientBytes::default();
            let mut writer = WriteFailWriter;

            let err = session
                .forward_packed_window_responses(
                    conn,
                    &mut writer,
                    PackedWindowForwardContext {
                        backend: &backend,
                        batch: &mut batch,
                        start_index: 0,
                        consecutive_sent: 2,
                        in_flight: 2,
                        first_availability: &mut availability,
                        backend_to_client_bytes: &mut bytes,
                    },
                )
                .await
                .err()
                .expect("client write failure must return error");

            assert!(matches!(
                err,
                AlreadySentResponseError::Transfer(SessionError::ClientDisconnect(_))
            ));
            assert_eq!(
                session.metrics.snapshot(None).backend_stats[0].errors.get(),
                0
            );
            let reused = provider.checkout_connection_guard().await.unwrap();
            reused.release();
            assert_eq!(
                accept_count.load(Ordering::SeqCst),
                2,
                "cleanly completed packed connection with no leftovers must be reused"
            );
        }
    }

    #[tokio::test]
    async fn packed_window_responses_batch_metrics_match_exact_totals() {
        let session = test_session();
        let (port, _accept_count) = spawn_greeting_server().await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();

        let resp0 = b"220 0 <pack-ok-0@example.com>\r\nArticle body 0\r\n.\r\n";
        let resp1 = b"222 0 <pack-ok-1@example.com>\r\nBody only 1\r\n.\r\n";
        let resp2 = b"221 0 <pack-ok-2@example.com>\r\nSubject: Head 2\r\n.\r\n";

        let req0 = request_context(b"ARTICLE <pack-ok-0@example.com>\r\n");
        let req1 = request_context(b"BODY <pack-ok-1@example.com>\r\n");
        let req2 = request_context(b"HEAD <pack-ok-2@example.com>\r\n");

        let expected_cmd_bytes = (req0.request_wire_len().get()
            + req1.request_wire_len().get()
            + req2.request_wire_len().get()) as u64;
        let expected_resp_bytes = (resp0.len() + resp1.len() + resp2.len()) as u64;

        let mut conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut buf = session.buffer_pool.acquire();
        buf.copy_from_slice(&[resp0.as_slice(), resp1.as_slice(), resp2.as_slice()].concat());
        let len = buf.initialized();
        conn.stream_mut()
            .queue_pooled_pending_bytes_first(buf, 0..len)
            .unwrap();

        let mut batch = crate::session::handlers::pipeline::RequestBatch::new();
        batch.push_for_test(req0);
        batch.push_for_test(req1);
        batch.push_for_test(req2);

        let backend_id = BackendId::from_index(0);
        let mut availability = crate::cache::ArticleAvailability::new();
        let backend = ArticleBackend::from_availability(backend_id, &availability).unwrap();
        let mut bytes = BackendToClientBytes::default();
        let mut writer = Vec::new();

        let Ok((conn, completed)) = session
            .forward_packed_window_responses(
                conn,
                &mut writer,
                PackedWindowForwardContext {
                    backend: &backend,
                    batch: &mut batch,
                    start_index: 0,
                    consecutive_sent: 3,
                    in_flight: 3,
                    first_availability: &mut availability,
                    backend_to_client_bytes: &mut bytes,
                },
            )
            .await
        else {
            panic!("packed window should forward cleanly");
        };
        conn.complete_success();

        assert_eq!(completed, 3);
        assert_eq!(bytes.as_u64(), expected_resp_bytes);
        assert_eq!(writer.len() as u64, expected_resp_bytes);

        let snapshot = session.metrics.snapshot(None);
        assert_eq!(
            snapshot.backend_stats[0].bytes_sent.as_u64(),
            expected_cmd_bytes
        );
        assert_eq!(
            snapshot.backend_stats[0].bytes_received.as_u64(),
            expected_resp_bytes
        );
        assert_eq!(snapshot.backend_stats[0].article_count.get(), 3);
        assert_eq!(
            snapshot.backend_stats[0].article_bytes_total.get(),
            expected_resp_bytes
        );

        let anon = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == crate::constants::user::ANONYMOUS)
            .expect("anonymous user stats present");
        assert_eq!(anon.bytes_sent.as_u64(), expected_cmd_bytes);
        assert_eq!(anon.bytes_received.as_u64(), expected_resp_bytes);
    }

    mod prop_tests {
        use super::*;
        use crate::protocol::codes::{
            ACCESS_DENIED, AUTH_OUT_OF_SEQUENCE, AUTH_REJECTED, AUTH_REQUIRED, ENCRYPTION_REQUIRED,
            SERVICE_UNAVAILABLE,
        };
        use proptest::prelude::*;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum StatProbeWireReply {
            Clean430,
            Clean223,
            Clean451,
            Clean403,
            Continuation340,
            SessionFatal(u16),
            Dirty430,
        }

        impl StatProbeWireReply {
            fn wire_bytes(self) -> &'static [u8] {
                match self {
                    Self::Clean430 => b"430 No such article\r\n",
                    Self::Clean223 => b"223 0 <probe@example.com> status\r\n",
                    Self::Clean451 => b"451 Local error in processing\r\n",
                    Self::Clean403 => b"403 Service temporarily unavailable\r\n",
                    Self::Continuation340 => b"340 Send more input\r\n",
                    Self::SessionFatal(SERVICE_UNAVAILABLE) => b"400 Service discontinued\r\n",
                    Self::SessionFatal(AUTH_REQUIRED) => b"480 Authentication required\r\n",
                    Self::SessionFatal(AUTH_REJECTED) => b"481 Authentication failed\r\n",
                    Self::SessionFatal(AUTH_OUT_OF_SEQUENCE) => {
                        b"482 Authentication out of sequence\r\n"
                    }
                    Self::SessionFatal(ENCRYPTION_REQUIRED) => b"483 Encryption required\r\n",
                    Self::SessionFatal(ACCESS_DENIED) => b"502 Access denied\r\n",
                    Self::SessionFatal(_) => b"400 Service discontinued\r\n",
                    Self::Dirty430 => b"430 No such article\r\n223 0 <trailing@example.com>\r\n",
                }
            }

            fn should_retire(self) -> bool {
                matches!(
                    self,
                    Self::Continuation340 | Self::SessionFatal(_) | Self::Dirty430
                )
            }

            fn expected_status(self) -> Option<StatusCode> {
                match self {
                    Self::Clean430 => {
                        Some(StatusCode::new(crate::protocol::codes::NO_SUCH_ARTICLE_ID))
                    }
                    Self::Clean223 => Some(StatusCode::new(223)),
                    Self::Clean451 => Some(StatusCode::new(451)),
                    Self::Clean403 => Some(StatusCode::new(403)),
                    Self::Continuation340 | Self::SessionFatal(_) | Self::Dirty430 => None,
                }
            }

            fn expected_reply_bytes(self) -> u64 {
                match self {
                    Self::Dirty430 => b"430 No such article\r\n".len() as u64,
                    other => other.wire_bytes().len() as u64,
                }
            }
        }

        fn stat_probe_wire_reply_strategy() -> impl Strategy<Value = StatProbeWireReply> {
            prop_oneof![
                Just(StatProbeWireReply::Clean430),
                Just(StatProbeWireReply::Clean223),
                Just(StatProbeWireReply::Clean451),
                Just(StatProbeWireReply::Clean403),
                Just(StatProbeWireReply::Continuation340),
                Just(StatProbeWireReply::SessionFatal(SERVICE_UNAVAILABLE)),
                Just(StatProbeWireReply::SessionFatal(AUTH_REQUIRED)),
                Just(StatProbeWireReply::SessionFatal(AUTH_REJECTED)),
                Just(StatProbeWireReply::SessionFatal(AUTH_OUT_OF_SEQUENCE)),
                Just(StatProbeWireReply::SessionFatal(ENCRYPTION_REQUIRED)),
                Just(StatProbeWireReply::SessionFatal(ACCESS_DENIED)),
                Just(StatProbeWireReply::Dirty430),
            ]
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum BackupSweepOutcome {
            PoolExhausted,
            Clean430,
            Clean223,
            Clean451,
            SessionFatal(u16),
            Dirty430,
            UnfinishedEof,
        }

        fn backup_sweep_outcome_strategy() -> impl Strategy<Value = BackupSweepOutcome> {
            prop_oneof![
                Just(BackupSweepOutcome::PoolExhausted),
                Just(BackupSweepOutcome::Clean430),
                Just(BackupSweepOutcome::Clean223),
                Just(BackupSweepOutcome::Clean451),
                Just(BackupSweepOutcome::SessionFatal(SERVICE_UNAVAILABLE)),
                Just(BackupSweepOutcome::SessionFatal(AUTH_REQUIRED)),
                Just(BackupSweepOutcome::SessionFatal(AUTH_REJECTED)),
                Just(BackupSweepOutcome::SessionFatal(AUTH_OUT_OF_SEQUENCE)),
                Just(BackupSweepOutcome::SessionFatal(ENCRYPTION_REQUIRED)),
                Just(BackupSweepOutcome::SessionFatal(ACCESS_DENIED)),
                Just(BackupSweepOutcome::Dirty430),
                Just(BackupSweepOutcome::UnfinishedEof),
            ]
        }

        async fn spawn_custom_stat_server(
            stat_reply: &'static [u8],
            close_on_stat: bool,
        ) -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let accept_count = Arc::new(AtomicUsize::new(0));
            let stat_commands = Arc::new(AtomicUsize::new(0));
            let body_commands = Arc::new(AtomicUsize::new(0));
            let accepts = Arc::clone(&accept_count);
            let stats = Arc::clone(&stat_commands);
            let bodies = Arc::clone(&body_commands);

            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    accepts.fetch_add(1, Ordering::SeqCst);
                    let stats = Arc::clone(&stats);
                    let bodies = Arc::clone(&bodies);
                    tokio::spawn(async move {
                        let (read_half, mut write_half) = stream.into_split();
                        let mut reader = BufReader::new(read_half);
                        if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                            return;
                        }
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            match RequestContext::parse(line.as_bytes()).map(|r| r.kind()) {
                                Some(crate::protocol::RequestKind::Stat) => {
                                    stats.fetch_add(1, Ordering::SeqCst);
                                    if close_on_stat {
                                        drop(write_half);
                                        drop(reader);
                                        break;
                                    }
                                    if write_half.write_all(stat_reply).await.is_err() {
                                        break;
                                    }
                                }
                                Some(
                                    crate::protocol::RequestKind::Body
                                    | crate::protocol::RequestKind::Article,
                                ) => {
                                    bodies.fetch_add(1, Ordering::SeqCst);
                                    let _ = write_half
                                        .write_all(
                                            b"222 0 <probe@example.com> body follows\r\npayload\r\n.\r\n",
                                        )
                                        .await;
                                }
                                Some(crate::protocol::RequestKind::Date) => {
                                    let _ = write_half.write_all(b"111 20260526120000\r\n").await;
                                }
                                Some(crate::protocol::RequestKind::Quit) => {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                }
                                _ => {
                                    let _ = write_half.write_all(b"200 OK\r\n").await;
                                }
                            }
                            line.clear();
                        }
                    });
                }
            });

            (port, accept_count, stat_commands, body_commands)
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                failure_persistence: None,
                ..ProptestConfig::with_cases(32)
            })]

            #[test]
            fn prop_complete_stat_probe_classifies_and_retires_session_fatal_or_dirty(
                reply in stat_probe_wire_reply_strategy(),
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();

                rt.block_on(async move {
                    let (port, accept_count) = spawn_greeting_server().await;
                    let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                        .max_connections(1)
                        .build()
                        .unwrap();
                    let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 2);
                    let stat_req = request_context(b"STAT <probe@example.com>\r\n");

                    let conn = provider
                        .checkout_connection_guard()
                        .await
                        .unwrap()
                        .activate();
                    assert_eq!(accept_count.load(Ordering::SeqCst), 1);

                    let mut cursor = std::io::Cursor::new(reply.wire_bytes());
                    let response = crate::session::backend::ClassifiedResponse::read_for_test(
                        &mut cursor,
                        &stat_req,
                        pool.acquire(),
                    )
                    .await
                    .unwrap();
                    let exchange = crate::session::backend::BackendResponseExchange::new_for_test(
                        conn,
                        response,
                        &pool,
                        BackendId::from_index(0),
                    );

                    let outcome = super::super::complete_stat_probe(exchange).await;
                    assert_eq!(
                        outcome.clean_status(),
                        reply.expected_status(),
                        "unexpected complete_stat_probe outcome for {:?}",
                        reply
                    );
                    let expected_missing = matches!(
                        reply,
                        StatProbeWireReply::Clean430 | StatProbeWireReply::Dirty430
                    )
                    .then_some(StatusCode::new(crate::protocol::codes::NO_SUCH_ARTICLE_ID));
                    assert_eq!(
                        outcome.authoritative_missing_status(),
                        expected_missing,
                        "unexpected authoritative_missing_status for {:?}",
                        reply
                    );
                    let observed_bytes = match outcome {
                        super::super::StatProbeCompletion::Clean { reply_bytes, .. }
                        | super::super::StatProbeCompletion::Retired { reply_bytes, .. } => {
                            reply_bytes
                        }
                        super::super::StatProbeCompletion::Failed => {
                            panic!("complete_stat_probe failed unexpectedly for {:?}", reply)
                        }
                    };
                    assert_eq!(
                        observed_bytes,
                        reply.expected_reply_bytes(),
                        "framer reply_bytes must exclude packed trailing bytes for {:?}",
                        reply
                    );

                    let next = provider.checkout_connection_guard().await.unwrap();
                    next.release();
                    let expected_accepts = if reply.should_retire() { 2 } else { 1 };
                    assert_eq!(
                        accept_count.load(Ordering::SeqCst),
                        expected_accepts,
                        "connection retirement mismatch for {:?}",
                        reply
                    );
                });
            }

            #[test]
            fn prop_prelookup_stat_probe_retires_fatal_and_preserves_dirty_430(
                reply in stat_probe_wire_reply_strategy(),
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();

                rt.block_on(async move {
                    let session = test_session();
                    let (port, accept_count, _stat_cmds, body_cmds) =
                        spawn_custom_stat_server(reply.wire_bytes(), false).await;
                    let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                        .max_connections(1)
                        .stat_missing(true)
                        .build()
                        .unwrap();
                    let router = router_with_backend(provider.clone());
                    let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;

                    let mut request = request_context(b"BODY <probe@example.com>\r\n");
                    let mut availability = ArticleAvailability::new();
                    let mut client_to_backend_bytes = ClientToBackendBytes::zero();
                    let mut backend_connection = None;
                    let mut unavailable_backends = SuppressedBackends::empty();
                    let mut state = ArticleAttemptState {
                        availability: &mut availability,
                        client_to_backend_bytes: &mut client_to_backend_bytes,
                        backend_connection: &mut backend_connection,
                        unavailable_backends: &mut unavailable_backends,
                        lookup_budget: None,
                    };

                    let result = session
                        .try_backend_for_article(
                            &router,
                            &mut request,
                            &mut client_writer,
                            &mut state,
                            true,
                        )
                        .await
                        .unwrap();
                    finalize_backend_connection(&mut backend_connection);

                    match reply {
                        StatProbeWireReply::Clean430 => {
                            assert!(matches!(result, BackendAttemptResult::ArticleNotFound { .. }));
                            assert!(availability.is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
                            assert_eq!(body_cmds.load(Ordering::SeqCst), 0);
                        }
                        StatProbeWireReply::Dirty430 => {
                            assert!(
                                matches!(result, BackendAttemptResult::ArticleNotFound { .. }),
                                "dirty 430 STAT reply must preserve authoritative ArticleNotFound"
                            );
                            assert!(
                                availability.is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()),
                                "dirty 430 STAT reply must record authoritative 430 bit"
                            );
                            assert_eq!(
                                body_cmds.load(Ordering::SeqCst),
                                0,
                                "dirty 430 STAT reply must not send BODY on the bad connection"
                            );
                            let fresh = provider.checkout_connection_guard().await.unwrap();
                            fresh.release();
                            assert!(
                                accept_count.load(Ordering::SeqCst) >= 2,
                                "dirty 430 STAT reply must still retire its connection"
                            );
                        }
                        StatProbeWireReply::Continuation340
                        | StatProbeWireReply::SessionFatal(_) => {
                            assert!(
                                matches!(result, BackendAttemptResult::BackendUnavailable),
                                "fatal STAT reply {:?} must yield BackendUnavailable",
                                reply
                            );
                            assert_eq!(
                                availability.missing_bits(),
                                0,
                                "fatal STAT reply {:?} must never record 430 bits",
                                reply
                            );
                            assert_eq!(
                                body_cmds.load(Ordering::SeqCst),
                                0,
                                "fatal STAT reply {:?} must not send BODY on the bad connection",
                                reply
                            );
                            let fresh = provider.checkout_connection_guard().await.unwrap();
                            fresh.release();
                            assert!(
                                accept_count.load(Ordering::SeqCst) >= 2,
                                "fatal STAT reply {:?} must retire its connection",
                                reply
                            );
                        }
                        StatProbeWireReply::Clean223
                        | StatProbeWireReply::Clean451
                        | StatProbeWireReply::Clean403 => {
                            assert!(matches!(result, BackendAttemptResult::Success));
                            assert_eq!(availability.missing_bits(), 0);
                            assert_eq!(body_cmds.load(Ordering::SeqCst), 1);
                        }
                    }
                });
            }

            #[test]
            fn prop_stat_sweep_pool_exhausted_leaves_backup_eligible_and_fatal_never_marks_missing(
                backup_outcome in backup_sweep_outcome_strategy(),
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();

                rt.block_on(async move {
                    let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                    let session = crate::session::ClientSession::builder(
                        ClientAddress::from(
                            "127.0.0.1:19800".parse::<std::net::SocketAddr>().unwrap(),
                        ),
                        BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                        Arc::new(AuthHandler::new(None, None).unwrap()),
                        MetricsCollector::new(2),
                    )
                    .with_cache(Arc::clone(&cache))
                    .build();

                    let (p0, _, _) = spawn_stat_missing_probe_server().await;
                    let (p1, _, _) = spawn_stat_missing_probe_server().await;
                    let (backup_wire, backup_eof) = match backup_outcome {
                        BackupSweepOutcome::PoolExhausted => (b"223 0 <sweep@example.com>\r\n".as_slice(), false),
                        BackupSweepOutcome::Clean430 => (b"430 Missing\r\n".as_slice(), false),
                        BackupSweepOutcome::Clean223 => (b"223 0 <sweep@example.com>\r\n".as_slice(), false),
                        BackupSweepOutcome::Clean451 => (b"451 Refused\r\n".as_slice(), false),
                        BackupSweepOutcome::SessionFatal(code) => (
                            match code {
                                AUTH_REQUIRED => b"480 Auth required\r\n".as_slice(),
                                AUTH_REJECTED => b"481 Auth rejected\r\n".as_slice(),
                                AUTH_OUT_OF_SEQUENCE => b"482 Auth out of sequence\r\n".as_slice(),
                                ENCRYPTION_REQUIRED => b"483 Encryption required\r\n".as_slice(),
                                ACCESS_DENIED => b"502 Access denied\r\n".as_slice(),
                                _ => b"400 Service unavailable\r\n".as_slice(),
                            },
                            false,
                        ),
                        BackupSweepOutcome::Dirty430 => {
                            (b"430 Missing\r\n223 0 <trailing@example.com>\r\n".as_slice(), false)
                        }
                        BackupSweepOutcome::UnfinishedEof => (b"".as_slice(), true),
                    };
                    let (p2, backup_accepts, _, _) =
                        spawn_custom_stat_server(backup_wire, backup_eof).await;

                    let provider0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                        .max_connections(1)
                        .stat_missing(true)
                        .build()
                        .unwrap();
                    let provider1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                        .max_connections(1)
                        .stat_missing(true)
                        .build()
                        .unwrap();
                    let provider2 = DeadpoolConnectionProvider::builder("127.0.0.1", p2)
                        .max_connections(1)
                        .stat_missing(true)
                        .build()
                        .unwrap();

                    let router = router_with_tiered_backends([
                        (provider0, 0),
                        (provider1, 0),
                        (provider2.clone(), 1),
                    ]);

                    let held = if backup_outcome == BackupSweepOutcome::PoolExhausted {
                        provider2.advance_on_blocked_checkout();
                        Some(
                            provider2
                                .checkout_connection_guard()
                                .await
                                .unwrap()
                                .activate(),
                        )
                    } else {
                        None
                    };

                    let request = request_context(b"BODY <sweep@example.com>\r\n");
                    let mut availability = ArticleAvailability::new();
                    availability.record_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap());
                    let mut client_to_backend_bytes = ClientToBackendBytes::zero();
                    let mut backend_connection = None;
                    let mut unavailable_backends = SuppressedBackends::empty();
                    let mut state = ArticleAttemptState {
                        availability: &mut availability,
                        client_to_backend_bytes: &mut client_to_backend_bytes,
                        backend_connection: &mut backend_connection,
                        unavailable_backends: &mut unavailable_backends,
                        lookup_budget: None,
                    };

                    session
                        .drain_retry_stat_sweep(&router, &request, &mut state)
                        .await
                        .unwrap();
                    drop(held);

                    let backup_id = BackendId::from_index(2);
                    let backup_slot = crate::cache::AvailabilitySlot::new(2).unwrap();

                    match backup_outcome {
                        BackupSweepOutcome::PoolExhausted => {
                            assert!(
                                !state.unavailable_backends.contains(backup_id),
                                "PoolExhausted during STAT sweep must leave backup backend eligible"
                            );
                            assert!(!state.availability.is_missing_slot(backup_slot));
                        }
                        BackupSweepOutcome::Clean430 => {
                            assert!(state.availability.is_missing_slot(backup_slot));
                            assert!(!state.unavailable_backends.contains(backup_id));
                        }
                        BackupSweepOutcome::Dirty430 => {
                            assert!(
                                state.availability.is_missing_slot(backup_slot),
                                "dirty 430 reply must preserve authoritative missing bit"
                            );
                            assert!(
                                !state.unavailable_backends.contains(backup_id),
                                "dirty 430 reply must not suppress backup backend"
                            );
                            let fresh = provider2.checkout_connection_guard().await.unwrap();
                            fresh.release();
                            assert!(
                                backup_accepts.load(Ordering::SeqCst) >= 2,
                                "dirty 430 reply must still retire backup connection"
                            );
                        }
                        BackupSweepOutcome::Clean223 | BackupSweepOutcome::Clean451 => {
                            assert!(!state.availability.is_missing_slot(backup_slot));
                            assert!(!state.unavailable_backends.contains(backup_id));
                        }
                        BackupSweepOutcome::SessionFatal(_)
                        | BackupSweepOutcome::UnfinishedEof => {
                            assert!(
                                !state.availability.is_missing_slot(backup_slot),
                                "unfinished/fatal reply {:?} must never add missing bits",
                                backup_outcome
                            );
                            let fresh = provider2.checkout_connection_guard().await.unwrap();
                            fresh.release();
                            assert!(
                                backup_accepts.load(Ordering::SeqCst) >= 2,
                                "unfinished/fatal reply {:?} must retire backup connection",
                                backup_outcome
                            );
                        }
                    }
                });
            }

            #[test]
            fn prop_direct_response_and_prefetch_retire_session_fatal_without_missing_bits(
                reply in stat_probe_wire_reply_strategy(),
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();

                rt.block_on(async move {
                    let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                    let session = crate::session::ClientSession::builder(
                        ClientAddress::from(
                            "127.0.0.1:19800".parse::<std::net::SocketAddr>().unwrap(),
                        ),
                        BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                        Arc::new(AuthHandler::new(None, None).unwrap()),
                        MetricsCollector::new(2),
                    )
                    .with_cache(Arc::clone(&cache))
                    .build();

                    // 1. Direct STAT response path via write_successful_backend_response:
                    //    session-fatal codes (400, 480..=483, 502) must always retire the connection.
                    if matches!(reply, StatProbeWireReply::SessionFatal(_)) {
                        let (port, accept_count) = spawn_greeting_server().await;
                        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                            .max_connections(1)
                            .build()
                            .unwrap();
                        let conn = provider
                            .checkout_connection_guard()
                            .await
                            .unwrap()
                            .activate();
                        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

                        let req = request_context(b"STAT <fatal-direct@example.com>\r\n");
                        let mut buf = session.buffer_pool.acquire();
                        buf.copy_from_slice(reply.wire_bytes());
                        let classified = crate::session::backend::ClassifiedResponse::read_for_test(
                            &mut tokio::io::empty(),
                            &req,
                            buf,
                        )
                        .await
                        .unwrap();
                        let attempt = PreparedBackendAttempt::for_test(
                            conn,
                            classified,
                            &session.buffer_pool,
                            BackendId::from_index(0),
                        );
                        let mut writer = Vec::new();
                        let mut backend_connection = None;
                        session
                            .write_successful_backend_response(
                                attempt,
                                &mut writer,
                                ResponseWriteContext {
                                    request: &req,
                                    article_request:
                                        crate::command::CommandHandler::article_lookup_request(&req),
                                },
                                Some(&mut backend_connection),
                            )
                            .await
                            .unwrap();
                        assert!(
                            backend_connection.is_none(),
                            "session-fatal direct reply {:?} must not lease connection",
                            reply
                        );
                        let fresh = provider.checkout_connection_guard().await.unwrap();
                        fresh.release();
                        assert_eq!(
                            accept_count.load(Ordering::SeqCst),
                            2,
                            "session-fatal direct reply {:?} must retire connection",
                            reply
                        );
                    }

                    // 2. Non-primary tier STAT prefetch must retire fatal/dirty connections and
                    //    only record missing bits for Clean430.
                    let (p0, _, _, _) =
                        spawn_custom_stat_server(b"223 0 <pf@example.com>\r\n", false).await;
                    let (p1, p1_accepts, p1_stats, _) =
                        spawn_custom_stat_server(reply.wire_bytes(), false).await;
                    let p0_prov = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                        .max_connections(1)
                        .stat_missing(true)
                        .build()
                        .unwrap();
                    let p1_prov = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                        .max_connections(2)
                        .stat_missing(true)
                        .build()
                        .unwrap();
                    warm_idle_connections(&p1_prov, 2).await;
                    let router = router_with_tiered_backends([(p0_prov, 0), (p1_prov.clone(), 1)]);
                    let req = request_context(b"BODY <pf@example.com>\r\n");
                    let availability = ArticleAvailability::new();
                    let user_totals_before: Vec<(u64, u64, u64)> = session
                        .metrics
                        .snapshot(None)
                        .user_stats
                        .iter()
                        .map(|u| {
                            (
                                u.total_commands.get(),
                                u.bytes_sent.as_u64(),
                                u.bytes_received.as_u64(),
                            )
                        })
                        .collect();

                    let prefetch_handle = session
                        .spawn_non_primary_tier_stat_prefetch(
                            &router,
                            &req,
                            &availability,
                            SuppressedBackends::empty(),
                            None,
                        )
                        .expect("tier-1 stat_missing backend must spawn prefetch task");

                    tokio::time::timeout(Duration::from_secs(2), prefetch_handle.finish())
                        .await
                        .expect("prefetch task timed out")
                        .expect("prefetch task panicked");
                    assert_eq!(p1_stats.load(Ordering::SeqCst), 1);
                    cache.sync().await;

                    let msg_id = MessageId::new("<pf@example.com>".to_string()).unwrap();
                    let slot1 = crate::cache::AvailabilitySlot::new(1).unwrap();
                    let recorded = cache
                        .get(&msg_id)
                        .await
                        .is_some_and(|e| e.availability().is_missing_slot(slot1));
                    assert_eq!(
                        recorded,
                        matches!(
                            reply,
                            StatProbeWireReply::Clean430 | StatProbeWireReply::Dirty430
                        ),
                        "prefetch must record 430 iff reply is Clean430 or Dirty430 (got {:?})",
                        reply
                    );
                    if reply.should_retire() {
                        let fresh = p1_prov.checkout_connection_guard().await.unwrap();
                        fresh.release();
                        assert!(
                            p1_accepts.load(Ordering::SeqCst) >= 2,
                            "prefetch must retire connection on {:?}",
                            reply
                        );
                    }

                    // Prefetch must charge 1 STAT command and exact framed request/reply bytes
                    // to the probed backend while leaving user counters untouched.
                    let expected_stat_cmd_len = b"STAT <pf@example.com>\r\n".len() as u64;
                    let snapshot = session.metrics.snapshot(None);
                    assert_eq!(snapshot.backend_stats[1].total_commands.get(), 1);
                    assert_eq!(
                        snapshot.backend_stats[1].bytes_sent.as_u64(),
                        expected_stat_cmd_len
                    );
                    assert_eq!(
                        snapshot.backend_stats[1].bytes_received.as_u64(),
                        reply.expected_reply_bytes()
                    );
                    let user_totals_after: Vec<(u64, u64, u64)> = snapshot
                        .user_stats
                        .iter()
                        .map(|u| {
                            (
                                u.total_commands.get(),
                                u.bytes_sent.as_u64(),
                                u.bytes_received.as_u64(),
                            )
                        })
                        .collect();
                    assert_eq!(
                        user_totals_after, user_totals_before,
                        "background STAT prefetch must not charge user command or byte totals"
                    );
                });
            }
        }

        #[tokio::test]
        async fn parallel_retry_stat_sweep_and_prefetch_record_backend_bytes_without_user_totals() {
            let reply_223 = b"223 0 <probe-metrics@example.com> status\r\n";
            let reply_430 = b"430 No such article\r\n";
            let (p0, _, _, _) = spawn_custom_stat_server(reply_223, false).await;
            let (p1, _, _, _) = spawn_custom_stat_server(reply_430, false).await;
            let (p2, _, _, _) = spawn_custom_stat_server(reply_223, false).await;

            let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();
            let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();
            let prov2 = DeadpoolConnectionProvider::builder("127.0.0.1", p2)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();

            // Exhaust prov2 so its STAT probe fails at checkout and records zero commands/bytes.
            let held_prov2 = prov2.checkout_connection_guard().await.unwrap().activate();

            let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
            let metrics = MetricsCollector::new(3);
            let session = crate::session::ClientSession::builder(
                ClientAddress::from("127.0.0.1:19801".parse::<std::net::SocketAddr>().unwrap()),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                metrics.clone(),
            )
            .with_cache(Arc::clone(&cache))
            .build();

            let router = router_with_tiered_backends([(prov0, 0), (prov1, 0), (prov2.clone(), 1)]);
            let req = request_context(b"BODY <probe-metrics@example.com>\r\n");
            let expected_stat_len = b"STAT <probe-metrics@example.com>\r\n".len() as u64;

            let mut availability = ArticleAvailability::new();
            let mut c2b = ClientToBackendBytes::zero();
            let mut backend_connection = None;
            let mut unavailable_backends = SuppressedBackends::empty();
            let mut state = ArticleAttemptState {
                availability: &mut availability,
                client_to_backend_bytes: &mut c2b,
                backend_connection: &mut backend_connection,
                unavailable_backends: &mut unavailable_backends,
                lookup_budget: Some(super::super::ArticleLookupBudget::from_duration(
                    Duration::from_millis(200),
                )),
            };

            session
                .drain_retry_stat_sweep(&router, &req, &mut state)
                .await
                .unwrap();
            drop(held_prov2);

            let snapshot = metrics.snapshot(None);
            // Backend 0 returned 223: 1 STAT command, exact request/reply wire bytes, 0 errors.
            assert_eq!(snapshot.backend_stats[0].total_commands.get(), 1);
            assert_eq!(
                snapshot.backend_stats[0].bytes_sent.as_u64(),
                expected_stat_len
            );
            assert_eq!(
                snapshot.backend_stats[0].bytes_received.as_u64(),
                reply_223.len() as u64
            );
            assert_eq!(snapshot.backend_stats[0].errors.get(), 0);

            // Backend 1 returned 430: 1 STAT command, exact request/reply wire bytes, 1 4xx miss.
            assert_eq!(snapshot.backend_stats[1].total_commands.get(), 1);
            assert_eq!(
                snapshot.backend_stats[1].bytes_sent.as_u64(),
                expected_stat_len
            );
            assert_eq!(
                snapshot.backend_stats[1].bytes_received.as_u64(),
                reply_430.len() as u64
            );
            assert_eq!(snapshot.backend_stats[1].errors.get(), 1);
            assert_eq!(snapshot.backend_stats[1].errors_4xx.get(), 1);

            // Backend 2 failed checkout: 0 commands, 0 wire bytes.
            assert_eq!(snapshot.backend_stats[2].total_commands.get(), 0);
            assert_eq!(snapshot.backend_stats[2].bytes_sent.as_u64(), 0);
            assert_eq!(snapshot.backend_stats[2].bytes_received.as_u64(), 0);

            // User totals must remain completely untouched by background probes.
            assert!(
                snapshot
                    .user_stats
                    .iter()
                    .all(|u| u.total_commands.get() == 0
                        && u.bytes_sent.as_u64() == 0
                        && u.bytes_received.as_u64() == 0),
                "background STAT sweep must never charge user command or byte totals"
            );
        }

        #[tokio::test]
        async fn foreground_stat_missing_probe_records_exact_upstream_wire_bytes() {
            let stat_223 = b"223 0 <fg-hit@example.com> status\r\n";
            let stat_430 = b"430 No such article\r\n";
            let body_reply = b"222 0 <probe@example.com> body follows\r\npayload\r\n.\r\n";

            let (p_hit, _, _, _) = spawn_custom_stat_server(stat_223, false).await;
            let (p_miss, _, _, _) = spawn_custom_stat_server(stat_430, false).await;

            // Server 1: STAT -> 223 followed by BODY -> 222.
            let prov_hit = DeadpoolConnectionProvider::builder("127.0.0.1", p_hit)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();
            let prov_miss = DeadpoolConnectionProvider::builder("127.0.0.1", p_miss)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();

            let metrics = MetricsCollector::new(2);
            let session = crate::session::ClientSession::builder(
                ClientAddress::from("127.0.0.1:19802".parse::<std::net::SocketAddr>().unwrap()),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                metrics.clone(),
            )
            .build();
            let router = router_with_tiered_backends([(prov_hit, 0), (prov_miss, 0)]);

            // 1. Selected STAT -> 223 then BODY -> 222 on backend 0 (is_retry_attempt = true enables stat_missing probe).
            let body_hit_cmd = b"BODY <fg-hit@example.com>\r\n";
            let stat_hit_cmd = b"STAT <fg-hit@example.com>\r\n";
            let mut req_hit = request_context(body_hit_cmd);
            let mut availability = ArticleAvailability::new();
            let mut c2b = ClientToBackendBytes::zero();
            let mut backend_connection = None;
            let mut suppressed = SuppressedBackends::empty();
            suppressed.suppress(BackendId::from_index(1));
            let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;
            let res = session
                .try_backend_for_article_with_transfer_mode(
                    &router,
                    &mut req_hit,
                    &mut client_writer,
                    &mut ArticleAttemptState {
                        availability: &mut availability,
                        client_to_backend_bytes: &mut c2b,
                        backend_connection: &mut backend_connection,
                        unavailable_backends: &mut suppressed,
                        lookup_budget: None,
                    },
                    true,
                    super::super::super::PassthroughTransferMode::Buffered,
                )
                .await
                .unwrap();
            assert!(matches!(res, BackendAttemptResult::Success));
            super::super::release_backend_lease(&mut backend_connection);

            let snap_hit = metrics.snapshot(None);
            assert_eq!(snap_hit.backend_stats[0].total_commands.get(), 2);
            assert_eq!(
                snap_hit.backend_stats[0].bytes_sent.as_u64(),
                (stat_hit_cmd.len() + body_hit_cmd.len()) as u64
            );
            assert_eq!(
                snap_hit.backend_stats[0].bytes_received.as_u64(),
                (stat_223.len() + body_reply.len()) as u64
            );

            // 2. Selected STAT -> 430 short-circuits before BODY on backend 1.
            let body_miss_cmd = b"BODY <fg-miss@example.com>\r\n";
            let stat_miss_cmd = b"STAT <fg-miss@example.com>\r\n";
            let mut req_miss = request_context(body_miss_cmd);
            let mut availability_miss = ArticleAvailability::new();
            let mut suppressed_miss = SuppressedBackends::empty();
            suppressed_miss.suppress(BackendId::from_index(0));
            let res_miss = session
                .try_backend_for_article_with_transfer_mode(
                    &router,
                    &mut req_miss,
                    &mut client_writer,
                    &mut ArticleAttemptState {
                        availability: &mut availability_miss,
                        client_to_backend_bytes: &mut c2b,
                        backend_connection: &mut backend_connection,
                        unavailable_backends: &mut suppressed_miss,
                        lookup_budget: None,
                    },
                    true,
                    super::super::super::PassthroughTransferMode::Buffered,
                )
                .await
                .unwrap();
            assert!(matches!(
                res_miss,
                BackendAttemptResult::ArticleNotFound { .. }
            ));
            super::super::release_backend_lease(&mut backend_connection);

            let snap_miss = metrics.snapshot(None);
            assert_eq!(snap_miss.backend_stats[1].total_commands.get(), 1);
            assert_eq!(
                snap_miss.backend_stats[1].bytes_sent.as_u64(),
                stat_miss_cmd.len() as u64
            );
            assert_eq!(
                snap_miss.backend_stats[1].bytes_received.as_u64(),
                stat_430.len() as u64
            );
            assert_eq!(snap_miss.backend_stats[1].errors_4xx.get(), 1);
        }

        proptest::proptest! {
            #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

            #[test]
            fn prop_article_lookup_budget_caps_sleeps_and_gates_fresh_retries(
                total_ms in 0u64..=60_000u64,
                delays_ms in proptest::collection::vec(0u64..=15_000u64, 1..=20),
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .start_paused(true)
                    .build()
                    .expect("paused runtime");

                rt.block_on(async move {
                    let start = tokio::time::Instant::now();
                    let total = std::time::Duration::from_millis(total_ms);
                    let budget = super::super::ArticleLookupBudget::from_duration(total);
                    assert_eq!(budget.deadline(), start + total);

                    for delay_ms in delays_ms {
                        let before_rem = budget.remaining();
                        assert_eq!(
                            budget.allows_fresh_retry(),
                            before_rem >= crate::constants::timeout::MIN_FRESH_RETRY_BUDGET
                        );
                        let still_alive = budget
                            .sleep_capped(std::time::Duration::from_millis(delay_ms))
                            .await;
                        let elapsed = start.elapsed();
                        assert!(
                            elapsed <= total,
                            "sleep_capped exceeded budget: elapsed={elapsed:?} total={total:?}"
                        );
                        assert_eq!(still_alive, !budget.is_exhausted());
                        if !still_alive {
                            assert_eq!(budget.remaining(), std::time::Duration::ZERO);
                            assert!(!budget.allows_fresh_retry());
                        }
                    }
                });
            }
        }

        proptest::proptest! {
            #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

            #[test]
            fn prop_background_stat_probes_account_exact_backend_bytes_without_user_stats(
                outcomes in proptest::collection::vec((0u8..4u8, 0u8..4u8), 1..=8),
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");

                rt.block_on(async move {
                    let reply_223: &'static [u8] = b"223 0 <probe@example.com> status\r\n";
                    let reply_430: &'static [u8] = b"430 No such article\r\n";
                    let reply_480: &'static [u8] = b"480 Authentication required\r\n";
                    let reply_502: &'static [u8] = b"502 Service unavailable\r\n";

                    let spawn_stat_server = |is_second: bool| async move {
                        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let port = listener.local_addr().unwrap().port();
                        let handle = tokio::spawn(async move {
                            while let Ok((stream, _)) = listener.accept().await {
                                tokio::spawn(async move {
                                    let (r, mut w) = stream.into_split();
                                    let mut reader = tokio::io::BufReader::new(r);
                                    if tokio::io::AsyncWriteExt::write_all(&mut w, b"200 Ready\r\n")
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                    let mut line = String::new();
                                    while tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                                        .await
                                        .unwrap_or(0)
                                        > 0
                                    {
                                        let parsed = RequestContext::parse(line.as_bytes());
                                        let msg_id = parsed
                                            .as_ref()
                                            .and_then(RequestContext::message_id)
                                            .unwrap_or("");
                                        let reply: &[u8] =
                                            match parsed.as_ref().map(RequestContext::kind) {
                                                Some(crate::protocol::RequestKind::Quit) => {
                                                    let _ = tokio::io::AsyncWriteExt::write_all(
                                                        &mut w,
                                                        b"205 Bye\r\n",
                                                    )
                                                    .await;
                                                    break;
                                                }
                                                Some(crate::protocol::RequestKind::Stat) => {
                                                    let mut parts = msg_id.split('-');
                                                    let b0_tag = parts.next();
                                                    let b1_tag = parts.next();
                                                    let tag = if is_second { b1_tag } else { b0_tag };
                                                    match tag {
                                                        Some("<ok" | "ok") => reply_223,
                                                        Some("<miss" | "miss") => reply_430,
                                                        Some("<fatal480" | "fatal480") => reply_480,
                                                        _ => reply_502,
                                                    }
                                                }
                                                _ => b"200 OK\r\n",
                                            };
                                        if tokio::io::AsyncWriteExt::write_all(&mut w, reply)
                                            .await
                                            .is_err()
                                        {
                                            break;
                                        }
                                        line.clear();
                                    }
                                });
                            }
                        });
                        (port, handle)
                    };

                    let (p0, s0) = spawn_stat_server(false).await;
                    let (p1, s1) = spawn_stat_server(true).await;

                    let prov0 = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                        .max_connections(2)
                        .stat_missing(true)
                        .build()
                        .unwrap();
                    let prov1 = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                        .max_connections(2)
                        .stat_missing(true)
                        .build()
                        .unwrap();
                    let mut router = BackendSelector::new();
                    router.add_backend_with_slot(
                        crate::types::ServerName::try_new("bg-stat-0".to_string()).unwrap(),
                        prov0,
                        0,
                        crate::cache::AvailabilitySlot::new(0).unwrap(),
                    );
                    router.add_backend_with_slot(
                        crate::types::ServerName::try_new("bg-stat-1".to_string()).unwrap(),
                        prov1,
                        0,
                        crate::cache::AvailabilitySlot::new(1).unwrap(),
                    );
                    let router = Arc::new(router);
                    let cache = Arc::new(UnifiedCache::memory(
                        1_000_000,
                        std::time::Duration::from_secs(60),
                    ));
                    let metrics = MetricsCollector::new(2);
                    let session = crate::session::ClientSession::builder(
                        crate::types::ClientAddress::from(
                            "127.0.0.1:19822".parse::<std::net::SocketAddr>().unwrap(),
                        ),
                        BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4),
                        Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
                        metrics.clone(),
                    )
                    .with_cache(Arc::clone(&cache))
                    .build();

                    let mut exp = [(0u64, 0u64, 0u64, 0u64, 0u64); 2];

                    for (idx, (tag0, tag1)) in outcomes.into_iter().enumerate() {
                        let (p0_name, r0, d4_0, d5_0) = match tag0 {
                            0 => ("ok", reply_223, 0u64, 0u64),
                            1 => ("miss", reply_430, 1u64, 0u64),
                            2 => ("fatal480", reply_480, 1u64, 0u64),
                            _ => ("err502", reply_502, 0u64, 1u64),
                        };
                        let (p1_name, r1, d4_1, d5_1) = match tag1 {
                            0 => ("ok", reply_223, 0u64, 0u64),
                            1 => ("miss", reply_430, 1u64, 0u64),
                            2 => ("fatal480", reply_480, 1u64, 0u64),
                            _ => ("err502", reply_502, 0u64, 1u64),
                        };
                        let msg_id = format!("<{p0_name}-{p1_name}-{idx}@example.com>");
                        let body_cmd = format!("BODY {msg_id}\r\n");
                        let stat_cmd = format!("STAT {msg_id}\r\n");
                        let request = RequestContext::parse(body_cmd.as_bytes()).unwrap();
                        let mut availability = ArticleAvailability::new();
                        let mut c2b = crate::types::ClientToBackendBytes::zero();
                        let mut backend_connection = None;
                        let mut suppressed = SuppressedBackends::empty();
                        session
                            .drain_retry_stat_sweep(
                                &router,
                                &request,
                                &mut ArticleAttemptState {
                                    availability: &mut availability,
                                    client_to_backend_bytes: &mut c2b,
                                    backend_connection: &mut backend_connection,
                                    unavailable_backends: &mut suppressed,
                                    lookup_budget: None,
                                },
                            )
                            .await
                            .unwrap();

                        exp[0].0 += 1;
                        exp[0].1 += stat_cmd.len() as u64;
                        exp[0].2 += r0.len() as u64;
                        exp[0].3 += d4_0;
                        exp[0].4 += d5_0;
                        exp[1].0 += 1;
                        exp[1].1 += stat_cmd.len() as u64;
                        exp[1].2 += r1.len() as u64;
                        exp[1].3 += d4_1;
                        exp[1].4 += d5_1;
                    }

                    let snap = metrics.snapshot(None);
                    for (idx, (cmds, sent, recv, e4, e5)) in exp.into_iter().enumerate() {
                        assert_eq!(snap.backend_stats[idx].total_commands.get(), cmds);
                        assert_eq!(snap.backend_stats[idx].bytes_sent.as_u64(), sent);
                        assert_eq!(snap.backend_stats[idx].bytes_received.as_u64(), recv);
                        assert_eq!(snap.backend_stats[idx].errors_4xx.get(), e4);
                        assert_eq!(snap.backend_stats[idx].errors_5xx.get(), e5);
                    }
                    for user in &snap.user_stats {
                        assert_eq!(
                            user.total_commands.get(),
                            0,
                            "background STAT probes must never charge user commands"
                        );
                        assert_eq!(
                            user.bytes_sent.as_u64(),
                            0,
                            "background STAT probes must never charge user sent bytes"
                        );
                        assert_eq!(
                            user.bytes_received.as_u64(),
                            0,
                            "background STAT probes must never charge user received bytes"
                        );
                    }

                    s0.abort();
                    s1.abort();
                });
            }

            #[test]
            fn prop_non_primary_tier_stat_prefetch_skips_tier0_and_known_missing_slots(
                b1_stat_enabled in proptest::prelude::any::<bool>(),
                b2_stat_enabled in proptest::prelude::any::<bool>(),
                b1_known_missing in proptest::prelude::any::<bool>(),
                b2_known_missing in proptest::prelude::any::<bool>(),
                b1_outcome in 0u8..3u8,
                b2_outcome in 0u8..3u8,
            ) {
                // Outcomes: 0 = 223 Present, 1 = 430 Missing, 2 = 502 Fatal.
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");

                rt.block_on(async move {
                    let reply_223: &'static [u8] = b"223 0 <pf@example.com> status\r\n";
                    let reply_430: &'static [u8] = b"430 No such article\r\n";
                    let reply_502: &'static [u8] = b"502 Unavailable\r\n";

                    let spawn_pf_server = |outcome: u8| async move {
                        let stat_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                        let stat_srv = Arc::clone(&stat_count);
                        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let port = listener.local_addr().unwrap().port();
                        let handle = tokio::spawn(async move {
                            while let Ok((stream, _)) = listener.accept().await {
                                let stat_srv = Arc::clone(&stat_srv);
                                tokio::spawn(async move {
                                    let (r, mut w) = stream.into_split();
                                    let mut reader = tokio::io::BufReader::new(r);
                                    if tokio::io::AsyncWriteExt::write_all(&mut w, b"200 Ready\r\n")
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                    let mut line = String::new();
                                    while tokio::io::AsyncBufReadExt::read_line(
                                        &mut reader,
                                        &mut line,
                                    )
                                    .await
                                    .unwrap_or(0)
                                        > 0
                                    {
                                        let parsed = RequestContext::parse(line.as_bytes());
                                        let reply: &[u8] =
                                            match parsed.as_ref().map(RequestContext::kind) {
                                                Some(crate::protocol::RequestKind::Quit) => {
                                                    let _ = tokio::io::AsyncWriteExt::write_all(
                                                        &mut w,
                                                        b"205 Bye\r\n",
                                                    )
                                                    .await;
                                                    break;
                                                }
                                                Some(crate::protocol::RequestKind::Stat) => {
                                                    stat_srv.fetch_add(
                                                        1,
                                                        std::sync::atomic::Ordering::SeqCst,
                                                    );
                                                    match outcome {
                                                        0 => reply_223,
                                                        1 => reply_430,
                                                        _ => reply_502,
                                                    }
                                                }
                                                _ => b"200 OK\r\n",
                                            };
                                        if tokio::io::AsyncWriteExt::write_all(&mut w, reply)
                                            .await
                                            .is_err()
                                        {
                                            break;
                                        }
                                        line.clear();
                                    }
                                });
                            }
                        });
                        (port, stat_count, handle)
                    };

                    let (p0, c0, s0) = spawn_pf_server(0).await;
                    let (p1, c1, s1) = spawn_pf_server(b1_outcome).await;
                    let (p2, c2, s2) = spawn_pf_server(b2_outcome).await;

                    let mut router = BackendSelector::new();
                    for (idx, (port, tier, stat_enabled)) in [
                        (p0, 0, true),
                        (p1, 1, b1_stat_enabled),
                        (p2, 1, b2_stat_enabled),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let prov =
                            crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
                                .max_connections(2)
                                .stat_missing(stat_enabled)
                                .build()
                                .unwrap();
                        if tier > 0 && stat_enabled {
                            warm_idle_connections(&prov, 2).await;
                        }
                        router.add_backend_with_slot(
                            crate::types::ServerName::try_new(format!("pf-b{idx}")).unwrap(),
                            prov,
                            tier,
                            crate::cache::AvailabilitySlot::new(idx).unwrap(),
                        );
                    }
                    let router = Arc::new(router);
                    let cache = Arc::new(UnifiedCache::memory(
                        1_000_000,
                        std::time::Duration::from_secs(60),
                    ));
                    let metrics = MetricsCollector::new(3);
                    let session = crate::session::ClientSession::builder(
                        crate::types::ClientAddress::from(
                            "127.0.0.1:19826".parse::<std::net::SocketAddr>().unwrap(),
                        ),
                        BufferPool::new(crate::types::BufferSize::try_new(8192).unwrap(), 4),
                        Arc::new(crate::auth::AuthHandler::new(None, None).unwrap()),
                        metrics.clone(),
                    )
                    .with_cache(Arc::clone(&cache))
                    .build();

                    let mut availability = ArticleAvailability::new();
                    if b1_known_missing {
                        availability
                            .record_missing_slot(crate::cache::AvailabilitySlot::new(1).unwrap());
                    }
                    if b2_known_missing {
                        availability
                            .record_missing_slot(crate::cache::AvailabilitySlot::new(2).unwrap());
                    }

                    let req = RequestContext::parse(b"BODY <pf@example.com>\r\n").unwrap();
                    let prefetch_handle = session.spawn_non_primary_tier_stat_prefetch(
                        &router,
                        &req,
                        &availability,
                        SuppressedBackends::empty(),
                        None,
                    );

                    let b1_expected = u64::from(b1_stat_enabled && !b1_known_missing);
                    let b2_expected = u64::from(b2_stat_enabled && !b2_known_missing);
                    let expected_total = b1_expected + b2_expected;
                    let msg_id = MessageId::new("<pf@example.com>".to_string()).unwrap();
                    if expected_total == 0 {
                        assert!(
                            prefetch_handle.is_none(),
                            "prefetch must not spawn when no non-primary backend is eligible"
                        );
                    } else {
                        let handle = prefetch_handle.expect(
                            "prefetch must spawn when an eligible non-primary backend exists",
                        );
                        tokio::time::timeout(std::time::Duration::from_secs(2), handle.finish())
                            .await
                            .expect("non-primary STAT prefetch timed out")
                            .expect("non-primary STAT prefetch panicked");
                    }
                    cache.sync().await;

                    assert_eq!(
                        c0.load(std::sync::atomic::Ordering::SeqCst),
                        0,
                        "tier-0 backend must never receive non-primary STAT prefetch"
                    );
                    assert_eq!(
                        c1.load(std::sync::atomic::Ordering::SeqCst) as u64,
                        b1_expected
                    );
                    assert_eq!(
                        c2.load(std::sync::atomic::Ordering::SeqCst) as u64,
                        b2_expected
                    );

                    let snap = metrics.snapshot(None);
                    assert_eq!(snap.backend_stats[0].total_commands.get(), 0);
                    assert_eq!(snap.backend_stats[1].total_commands.get(), b1_expected);
                    assert_eq!(snap.backend_stats[2].total_commands.get(), b2_expected);

                    let cached_avail = cache.get(&msg_id).await.map_or_else(
                        ArticleAvailability::new,
                        |entry| entry.availability(),
                    );
                    assert!(
                        cached_avail.should_try_slot(crate::cache::AvailabilitySlot::new(0).unwrap())
                    );
                    if b1_expected == 1 {
                        assert_eq!(
                            !cached_avail
                                .should_try_slot(crate::cache::AvailabilitySlot::new(1).unwrap()),
                            b1_outcome == 1
                        );
                    }
                    if b2_expected == 1 {
                        assert_eq!(
                            !cached_avail
                                .should_try_slot(crate::cache::AvailabilitySlot::new(2).unwrap()),
                            b2_outcome == 1
                        );
                    }

                    s0.abort();
                    s1.abort();
                    s2.abort();
                });
            }
        }
    }

    #[derive(Clone, Copy)]
    enum DirectRetryPath {
        Buffered,
        Tls,
        #[cfg(target_os = "linux")]
        Splice,
    }

    #[derive(Clone, Copy)]
    enum SetupOrExchangeScenario {
        CapacityRefusal482,
        AuthFailure502,
        PoolExhausted,
        TransientEofRecovers,
        AfterClientDeliveryEof,
    }

    async fn run_direct_retry_scenario(path: DirectRetryPath, scenario: SetupOrExchangeScenario) {
        use super::ArticleLookupBudget;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let use_tls = matches!(path, DirectRetryPath::Tls);
        let transfer_mode = match path {
            DirectRetryPath::Buffered | DirectRetryPath::Tls => {
                crate::session::handlers::PassthroughTransferMode::Buffered
            }
            #[cfg(target_os = "linux")]
            DirectRetryPath::Splice => {
                crate::session::handlers::PassthroughTransferMode::SpliceLargeBodies
            }
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let accepts_for_server = Arc::clone(&accept_count);
        let body_commands = Arc::new(AtomicUsize::new(0));
        let bodies_for_server = Arc::clone(&body_commands);
        let acceptor = use_tls.then(crate::session::multiline_framing::test_tls_acceptor);

        let server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let _ = stream.set_nodelay(true);
                let conn_idx = accepts_for_server.fetch_add(1, Ordering::SeqCst);
                let bodies = Arc::clone(&bodies_for_server);
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Some(acceptor) = acceptor {
                        let Ok(tls) = acceptor.accept(stream).await else {
                            return;
                        };
                        serve_retry_scenario_stream(tls, conn_idx, scenario, bodies).await;
                    } else {
                        serve_retry_scenario_stream(stream, conn_idx, scenario, bodies).await;
                    }
                });
            }
        });

        async fn serve_retry_scenario_stream<S>(
            stream: S,
            conn_idx: usize,
            scenario: SetupOrExchangeScenario,
            bodies: Arc<AtomicUsize>,
        ) where
            S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
        {
            use crate::protocol::RequestKind;
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

            let mut reader = BufReader::new(stream);
            if reader.get_mut().write_all(b"200 Ready\r\n").await.is_err() {
                return;
            }
            let _ = reader.get_mut().flush().await;
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let parsed = RequestContext::parse(line.as_bytes());
                        let kind = parsed.as_ref().map(RequestContext::kind);
                        match kind {
                            Some(RequestKind::AuthInfo) => {
                                let upper = line.to_ascii_uppercase();
                                let reply = if upper.contains("USER") {
                                    b"381 Password required\r\n".as_slice()
                                } else {
                                    match scenario {
                                        SetupOrExchangeScenario::CapacityRefusal482 => {
                                            b"482 Too many connections\r\n".as_slice()
                                        }
                                        SetupOrExchangeScenario::AuthFailure502 => {
                                            b"502 Authentication failed\r\n".as_slice()
                                        }
                                        _ => b"281 Authentication accepted\r\n".as_slice(),
                                    }
                                };
                                if reader.get_mut().write_all(reply).await.is_err() {
                                    break;
                                }
                                let _ = reader.get_mut().flush().await;
                            }
                            Some(RequestKind::Mode) => {
                                if reader.get_mut().write_all(b"200 reader\r\n").await.is_err() {
                                    break;
                                }
                                let _ = reader.get_mut().flush().await;
                            }
                            Some(RequestKind::Compress) => {
                                if reader
                                    .get_mut()
                                    .write_all(b"500 unsupported\r\n")
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                let _ = reader.get_mut().flush().await;
                            }
                            Some(RequestKind::Body) => {
                                bodies.fetch_add(1, Ordering::SeqCst);
                                match scenario {
                                    SetupOrExchangeScenario::TransientEofRecovers
                                        if conn_idx == 0 =>
                                    {
                                        // Drop before sending any response bytes.
                                        return;
                                    }
                                    SetupOrExchangeScenario::AfterClientDeliveryEof => {
                                        // Deliver status + partial multiline body, then EOF.
                                        let _ = reader
                                            .get_mut()
                                            .write_all(
                                                b"222 0 <after@example.com> body\r\npartial chunk\r\n",
                                            )
                                            .await;
                                        let _ = reader.get_mut().flush().await;
                                        return;
                                    }
                                    _ => {
                                        let _ = reader
                                            .get_mut()
                                            .write_all(
                                                b"222 0 <ok@example.com> body\r\npayload\r\n.\r\n",
                                            )
                                            .await;
                                        let _ = reader.get_mut().flush().await;
                                    }
                                }
                            }
                            _ => {
                                if reader.get_mut().write_all(b"200 ok\r\n").await.is_err() {
                                    break;
                                }
                                let _ = reader.get_mut().flush().await;
                            }
                        }
                    }
                }
            }
        }

        let mut builder = DeadpoolConnectionProvider::builder("127.0.0.1", port).max_connections(1);
        if matches!(
            scenario,
            SetupOrExchangeScenario::CapacityRefusal482 | SetupOrExchangeScenario::AuthFailure502
        ) {
            builder = builder.username("user").password("pass");
        }
        if use_tls {
            builder = builder.tls_config(
                crate::tls::TlsConfig::builder()
                    .enabled(true)
                    .verify_cert(false)
                    .build(),
            );
        }
        let provider = builder.build().unwrap();
        let held = if matches!(scenario, SetupOrExchangeScenario::PoolExhausted) {
            Some(provider.checkout_connection_guard().await.unwrap())
        } else {
            None
        };

        let router = router_with_backend(provider.clone());
        let session = test_session();
        let (mut client_writer, mut client_read, _client_write) = client_writer_pair().await;

        let mut request = request_context(b"BODY <retry-policy@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();

        let (result, elapsed) = if matches!(scenario, SetupOrExchangeScenario::PoolExhausted) {
            tokio::time::pause();
            let started = tokio::time::Instant::now();
            let mut state = ArticleAttemptState {
                availability: &mut availability,
                client_to_backend_bytes: &mut client_to_backend_bytes,
                backend_connection: &mut backend_connection,
                unavailable_backends: &mut unavailable_backends,
                lookup_budget: Some(ArticleLookupBudget::start()),
            };
            let res = session
                .try_backend_for_article_with_transfer_mode(
                    &router,
                    &mut request,
                    &mut client_writer,
                    &mut state,
                    false,
                    transfer_mode,
                )
                .await;
            let elapsed = started.elapsed();
            tokio::time::resume();
            (res, elapsed)
        } else {
            let started = tokio::time::Instant::now();
            let mut state = ArticleAttemptState {
                availability: &mut availability,
                client_to_backend_bytes: &mut client_to_backend_bytes,
                backend_connection: &mut backend_connection,
                unavailable_backends: &mut unavailable_backends,
                lookup_budget: Some(ArticleLookupBudget::start()),
            };
            let res = session
                .try_backend_for_article_with_transfer_mode(
                    &router,
                    &mut request,
                    &mut client_writer,
                    &mut state,
                    false,
                    transfer_mode,
                )
                .await;
            (res, started.elapsed())
        };

        if let Some(lease) = backend_connection.take() {
            lease.complete_success();
        }
        drop(client_writer);

        match scenario {
            SetupOrExchangeScenario::CapacityRefusal482
            | SetupOrExchangeScenario::AuthFailure502 => {
                assert!(matches!(
                    result,
                    Ok(BackendAttemptResult::BackendUnavailable)
                ));
                assert_eq!(
                    accept_count.load(Ordering::SeqCst),
                    1,
                    "setup refusal must not retry on the same backend"
                );
                assert_eq!(unavailable_backends.bits(), 0b0000_0001);
            }
            SetupOrExchangeScenario::PoolExhausted => {
                assert!(matches!(
                    result,
                    Ok(BackendAttemptResult::BackendUnavailable)
                ));
                assert!(
                    elapsed >= crate::constants::timeout::ARTICLE_POOL_WAIT
                        && elapsed
                            < crate::constants::timeout::ARTICLE_POOL_WAIT
                                + Duration::from_millis(500),
                    "PoolExhausted must fail after a single ARTICLE_POOL_WAIT without retry, elapsed={elapsed:?}"
                );
                assert_eq!(
                    accept_count.load(Ordering::SeqCst),
                    1,
                    "only the held connection should have been opened"
                );
                assert_eq!(unavailable_backends.bits(), 0b0000_0001);
            }
            SetupOrExchangeScenario::TransientEofRecovers => {
                assert!(
                    matches!(result, Ok(BackendAttemptResult::Success)),
                    "transient EOF before delivery must recover on single retry"
                );
                assert_eq!(accept_count.load(Ordering::SeqCst), 2);
                assert_eq!(body_commands.load(Ordering::SeqCst), 2);
                let mut client_reader = BufReader::new(&mut client_read);
                let mut status_line = String::new();
                client_reader.read_line(&mut status_line).await.unwrap();
                assert_eq!(
                    StatusCode::parse(status_line.as_bytes()).map(|c| c.as_u16()),
                    Some(222)
                );
            }
            SetupOrExchangeScenario::AfterClientDeliveryEof => {
                let err = result.err().expect("after-delivery EOF must return error");
                assert!(
                    err.blocks_another_response(),
                    "after-delivery EOF must block another response, got {err:?}"
                );
                assert_eq!(
                    accept_count.load(Ordering::SeqCst),
                    1,
                    "after-delivery EOF must never retry on the same backend"
                );
                assert_eq!(body_commands.load(Ordering::SeqCst), 1);
            }
        }

        if let Some(held) = held {
            held.release();
        }
        server.abort();
    }

    #[tokio::test]
    async fn direct_retry_skips_refusals_and_pool_exhaustion_across_buffered_tls_and_splice() {
        let paths = [
            DirectRetryPath::Buffered,
            DirectRetryPath::Tls,
            #[cfg(target_os = "linux")]
            DirectRetryPath::Splice,
        ];
        let scenarios = [
            SetupOrExchangeScenario::CapacityRefusal482,
            SetupOrExchangeScenario::AuthFailure502,
            SetupOrExchangeScenario::PoolExhausted,
            SetupOrExchangeScenario::TransientEofRecovers,
            SetupOrExchangeScenario::AfterClientDeliveryEof,
        ];
        for path in paths {
            for scenario in scenarios {
                run_direct_retry_scenario(path, scenario).await;
            }
        }
    }

    #[tokio::test]
    async fn direct_tls_handshake_eof_retries_once_while_cert_failure_skips_retry() {
        use super::ArticleLookupBudget;
        use crate::protocol::RequestKind;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        // 1. Transient EOF during TLS handshake (peer closes TCP before ServerHello) retries once and recovers.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let accepts_for_server = Arc::clone(&accept_count);
        let acceptor = crate::session::multiline_framing::test_tls_acceptor();

        let eof_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let _ = stream.set_nodelay(true);
                let idx = accepts_for_server.fetch_add(1, Ordering::SeqCst);
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if idx == 0 {
                        // Drop TCP socket mid-handshake before TLS completes.
                        drop(stream);
                        return;
                    }
                    let Ok(tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let mut reader = BufReader::new(tls);
                    if reader.get_mut().write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let _ = reader.get_mut().flush().await;
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let reply = match RequestContext::parse(line.as_bytes()).map(|r| r.kind()) {
                            Some(RequestKind::Compress) => b"500 unsupported\r\n".as_slice(),
                            Some(RequestKind::Body) => {
                                b"222 0 <tls-eof@example.com> body\r\npayload\r\n.\r\n".as_slice()
                            }
                            _ => b"200 ok\r\n".as_slice(),
                        };
                        if reader.get_mut().write_all(reply).await.is_err() {
                            break;
                        }
                        let _ = reader.get_mut().flush().await;
                        line.clear();
                    }
                });
            }
        });

        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .tls_config(
                crate::tls::TlsConfig::builder()
                    .enabled(true)
                    .verify_cert(false)
                    .build(),
            )
            .build()
            .unwrap();
        let router = router_with_backend(provider);
        let session = test_session();
        let (mut client_writer, mut client_read, _client_write) = client_writer_pair().await;
        let mut request = request_context(b"BODY <tls-eof@example.com>\r\n");
        let mut availability = ArticleAvailability::new();
        let mut client_to_backend_bytes = ClientToBackendBytes::zero();
        let mut backend_connection = None;
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut state = ArticleAttemptState {
            availability: &mut availability,
            client_to_backend_bytes: &mut client_to_backend_bytes,
            backend_connection: &mut backend_connection,
            unavailable_backends: &mut unavailable_backends,
            lookup_budget: Some(ArticleLookupBudget::start()),
        };

        let result = session
            .try_backend_for_article_with_transfer_mode(
                &router,
                &mut request,
                &mut client_writer,
                &mut state,
                false,
                crate::session::handlers::PassthroughTransferMode::Buffered,
            )
            .await;
        assert!(matches!(result, Ok(BackendAttemptResult::Success)));
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "transient EOF during TLS handshake must retry once and recover"
        );
        if let Some(lease) = backend_connection.take() {
            lease.complete_success();
        }
        drop(client_writer);
        let mut reader = BufReader::new(&mut client_read);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).await.unwrap();
        assert_eq!(
            StatusCode::parse(status_line.as_bytes()).map(|c| c.as_u16()),
            Some(222)
        );
        eof_server.abort();

        // 2. Permanent TLS certificate verification failure must skip same-backend retry.
        let cert_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cert_port = cert_listener.local_addr().unwrap().port();
        let cert_accepts = Arc::new(AtomicUsize::new(0));
        let cert_accepts_server = Arc::clone(&cert_accepts);
        let cert_acceptor = crate::session::multiline_framing::test_tls_acceptor();

        let cert_server = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = cert_listener.accept().await else {
                    break;
                };
                cert_accepts_server.fetch_add(1, Ordering::SeqCst);
                let acceptor = cert_acceptor.clone();
                tokio::spawn(async move {
                    let _ = acceptor.accept(stream).await;
                });
            }
        });

        let strict_provider = DeadpoolConnectionProvider::builder("127.0.0.1", cert_port)
            .max_connections(1)
            .tls_config(
                crate::tls::TlsConfig::builder()
                    .enabled(true)
                    .verify_cert(true)
                    .build(),
            )
            .build()
            .unwrap();
        let strict_router = router_with_backend(strict_provider);
        let (mut client_writer2, _client_read2, _client_write2) = client_writer_pair().await;
        let mut request2 = request_context(b"BODY <tls-cert@example.com>\r\n");
        let mut availability2 = ArticleAvailability::new();
        let mut c2b2 = ClientToBackendBytes::zero();
        let mut backend_conn2 = None;
        let mut unavailable2 = SuppressedBackends::empty();
        let mut state2 = ArticleAttemptState {
            availability: &mut availability2,
            client_to_backend_bytes: &mut c2b2,
            backend_connection: &mut backend_conn2,
            unavailable_backends: &mut unavailable2,
            lookup_budget: Some(ArticleLookupBudget::start()),
        };

        let result2 = session
            .try_backend_for_article_with_transfer_mode(
                &strict_router,
                &mut request2,
                &mut client_writer2,
                &mut state2,
                false,
                crate::session::handlers::PassthroughTransferMode::Buffered,
            )
            .await;
        assert!(matches!(
            result2,
            Ok(BackendAttemptResult::BackendUnavailable)
        ));
        assert_eq!(
            cert_accepts.load(Ordering::SeqCst),
            1,
            "certificate verification failure must not retry on the same backend"
        );
        cert_server.abort();
    }

    #[tokio::test]
    async fn start_stat_probe_caps_exchange_at_precheck_query_not_lookup_budget() {
        use futures::StreamExt;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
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
                                Some(b"500 unsupported\r\n".as_slice())
                            }
                            Some(crate::protocol::RequestKind::Date) => {
                                Some(b"111 20260526120000\r\n".as_slice())
                            }
                            // Stay silent on STAT to verify PRECHECK_QUERY caps the wait.
                            Some(crate::protocol::RequestKind::Stat) => None,
                            _ => Some(b"200 OK\r\n".as_slice()),
                        };
                        if let Some(reply) = reply
                            && write_half.write_all(reply).await.is_err()
                        {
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
        let router = router_with_backend(provider);
        let session = test_session();
        let stat = request_context(b"STAT <silent-stat@example.com>\r\n");
        let mut probes = super::StatPrefetch::default();
        let budget =
            super::ArticleLookupBudget::from_duration(crate::constants::timeout::ARTICLE_LOOKUP);

        let started = tokio::time::Instant::now();
        session.start_stat_probe(
            &mut probes,
            super::StatProbeStart {
                router: &router,
                id: BackendId::from_index(0),
                stat: &stat,
                budget: Some(budget),
                transport_failure: super::RetryStatProbeOutcome::Unavailable,
                checkout_policy: super::StatProbeCheckoutPolicy::WaitWithinBudget(None),
            },
        );
        let (backend_id, join_res) = probes.tasks.next().await.expect("probe task spawned");
        let outcome = join_res.expect("probe task joined");
        let elapsed = started.elapsed();

        assert_eq!(backend_id, BackendId::from_index(0));
        assert!(matches!(
            outcome,
            super::RetryStatProbeOutcome::Inconclusive
        ));
        assert!(
            elapsed >= crate::constants::timeout::PRECHECK_QUERY
                && elapsed
                    < crate::constants::timeout::PRECHECK_QUERY + std::time::Duration::from_secs(1),
            "STAT probe must time out at PRECHECK_QUERY rather than 20s ARTICLE_LOOKUP, elapsed={elapsed:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn prefer_idle_pool_falls_back_immediately_when_slot_race_lost() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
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
                            Some(crate::protocol::RequestKind::Quit) => {
                                let _ = write_half.write_all(b"205 Bye\r\n").await;
                                break;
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
            .max_connections(2)
            .build()
            .unwrap();
        // Warm two connections: hold one as a healthy cached lease, leave one idle so
        // `status.available > 0`, then verify losing the checkout race does not wait 2s.
        let lease_conn = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let _racer_conn = provider.checkout_connection_guard().await.unwrap();

        let session = test_session();
        let request = request_context(b"ARTICLE <race@example.com>\r\n");
        let mut lease = BackendLease::new(BackendId::from_index(0), lease_conn);
        lease.reuse = crate::session::handlers::BatchLeaseReuse::PreferIdlePool;
        let mut backend_connection = Some(lease);
        let wait_deadline =
            Some(tokio::time::Instant::now() + crate::constants::timeout::ARTICLE_POOL_WAIT);

        let started = tokio::time::Instant::now();
        let chosen = session
            .checkout_direct_backend_connection_with_wait_deadline(
                &provider,
                BackendId::from_index(0),
                &request,
                &mut backend_connection,
                wait_deadline,
            )
            .await
            .expect("falls back to healthy cached lease");
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "PreferIdlePool must fall back immediately without waiting ARTICLE_POOL_WAIT, elapsed={elapsed:?}"
        );
        assert!(backend_connection.is_none());
        chosen.release_idle();
        server.abort();
    }

    #[tokio::test]
    async fn wait_for_tier_slot_registers_backpressure_wait_on_active_tier() {
        let mut selector =
            BackendSelector::with_strategy(crate::config::BackendSelectionStrategy::LeastLoaded);
        let p0 = DeadpoolConnectionProvider::new(
            "127.0.0.1".to_string(),
            119,
            "b0".to_string(),
            1,
            None,
            None,
        );
        let p1 = DeadpoolConnectionProvider::new(
            "127.0.0.1".to_string(),
            119,
            "b1".to_string(),
            1,
            None,
            None,
        );
        let id0 = selector.add_backend(
            crate::types::ServerName::try_new("b0".to_string()).unwrap(),
            p0.clone(),
            0,
        );
        let id1 = selector.add_backend(
            crate::types::ServerName::try_new("b1".to_string()).unwrap(),
            p1.clone(),
            0,
        );
        // Saturate both tier-0 peers so route_article_or_wait returns WaitForTierSlot.
        selector.mark_backend_pending(id0);
        selector.mark_backend_pending(id1);
        let router = Arc::new(selector);

        let notify_b0 = p0.idle_lease_release_notified();
        tokio::pin!(notify_b0);
        notify_b0.as_mut().enable();

        let session = test_session();
        let mut request = request_context(b"BODY <bp-wait@example.com>\r\n");
        let (mut client_writer, _client_read, _client_write) = client_writer_pair().await;
        let mut availability = ArticleAvailability::new();
        let mut c2b = ClientToBackendBytes::zero();
        let mut backend_conn = None;
        let mut unavailable = SuppressedBackends::empty();
        let task = tokio::spawn({
            let router = Arc::clone(&router);
            async move {
                let mut state = ArticleAttemptState {
                    availability: &mut availability,
                    client_to_backend_bytes: &mut c2b,
                    backend_connection: &mut backend_conn,
                    unavailable_backends: &mut unavailable,
                    lookup_budget: Some(super::ArticleLookupBudget::from_duration(
                        std::time::Duration::from_millis(200),
                    )),
                };
                session
                    .try_backend_for_article_with_options(
                        &router,
                        &mut request,
                        &mut client_writer,
                        &mut state,
                        super::AttemptDispatchOptions {
                            is_retry_attempt: false,
                            transfer_mode:
                                crate::session::handlers::PassthroughTransferMode::Buffered,
                            detached_missing: None,
                        },
                    )
                    .await
            }
        });

        tokio::time::timeout(std::time::Duration::from_millis(100), notify_b0)
            .await
            .expect("WaitForTierSlot must notify retained idle batch leases via enter_backpressure_wait");
        let _ = task.await;
    }
}
