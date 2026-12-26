//! Availability-aware routing for article lookup commands.
//!
//! ARTICLE, BODY, HEAD, and STAT requests with a message-id share the same
//! negative availability facts: a backend that returned 430 for that article is
//! skipped until the entry expires.

use super::{BackendLease, release_backend_lease};

use crate::cache::ArticleAvailability;
use crate::command::CommandHandler;
use crate::router::backend_queue::{EnqueueOutcome, PipelineRequestOutcome, QueuedPipelineRequest};
use crate::router::{ArticleRouteDecision, BackendSelector, RouteRequest, SuppressedBackends};
use crate::session::ClientSession;
use crate::session::SessionError;
use crate::session::handlers::cache_operations::{
    CacheLookupResult, write_cached_article_response,
};
use crate::session::handlers::command_execution::{
    ArticleAttemptState, ArticleLookupBudget, AuthoritativeArticleMissing, BackendAttemptResult,
};
use crate::session::handlers::pipeline_worker::{
    PipelineWorkerContext, spawn_backend_pipeline_worker,
};
use crate::types::{BackendToClientBytes, ClientToBackendBytes};
use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::oneshot;
use tracing::{debug, trace, warn};

use crate::protocol::RequestContext;
use crate::session::precheck;

/// Client-side write state shared across cache, precheck, and direct routing paths.
pub(super) struct RequestExecutionIo<'a> {
    pub(super) client_writer: &'a mut crate::session::ClientWriter,
    pub(super) backend_connection: &'a mut Option<BackendLease>,
    pub(super) client_to_backend_bytes: &'a mut ClientToBackendBytes,
    pub(super) backend_to_client_bytes: &'a mut BackendToClientBytes,
    pub(super) transfer_mode: &'a mut super::PassthroughTransferMode,
}

/// Outcome of attempting one request through cross-client backend pipelining.
enum PipelineAttemptDecision {
    Completed,
    RetryNext { confirmed_430: bool },
    NoRetryableBackend,
    FallbackDirect,
}

/// Result of preparing a request before pipeline/direct backend execution.
pub(super) enum PreparedRequest {
    /// The response was already written to the client.
    Served,
    /// Continue with backend routing using resolved availability state.
    Continue {
        availability: Option<ArticleAvailability>,
    },
}

impl ClientSession {
    /// Route a single lookup request to a backend and execute it.
    ///
    /// This function is `pub(super)` to allow reuse of per-command routing logic by sibling handler modules
    /// (such as `hybrid.rs`) that also need to route commands.
    pub(super) async fn route_and_execute_request(
        &self,
        router: Arc<BackendSelector>,
        request: &mut RequestContext,
        mut io: RequestExecutionIo<'_>,
    ) -> Result<(), SessionError> {
        self.log_route_request(request);

        let preloaded_cache = match crate::command::CommandHandler::article_lookup_request(request)
        {
            Some(lookup) => {
                self.cache
                    .get_request_message_id(lookup.message_id().as_str())
                    .await
            }
            None => None,
        };
        let preloaded_availability = preloaded_cache
            .as_ref()
            .map(|cached| cached.to_availability());
        let availability = match self
            .prepare_request_execution(
                &router,
                request,
                &mut io,
                preloaded_cache,
                preloaded_availability,
            )
            .await?
        {
            PreparedRequest::Served => return Ok(()),
            PreparedRequest::Continue { availability } => availability,
        };

        self.execute_article_retry_loop(&router, request, availability, &mut io)
            .await
    }

    fn log_route_request(&self, request: &RequestContext) {
        debug!(
            "Client {} ENTERED route_and_execute_request: kind={:?}, verb={:?}",
            self.client_addr,
            request.kind(),
            request.verb()
        );
        debug!(
            "Client {} msg_id={:?}, payload_policy={:?}",
            self.client_addr,
            request.message_id(),
            self.cache.payload_policy()
        );
    }

    pub(super) async fn prepare_request_execution(
        &self,
        router: &Arc<BackendSelector>,
        request: &mut RequestContext,
        io: &mut RequestExecutionIo<'_>,
        preloaded_cache: Option<crate::cache::CachedArticle>,
        preloaded_availability: Option<ArticleAvailability>,
    ) -> Result<PreparedRequest, SessionError> {
        let availability = {
            let client_write = io.client_writer.get_mut();
            match self
                .try_serve_from_cached(
                    request,
                    router,
                    client_write,
                    io.backend_to_client_bytes,
                    preloaded_cache,
                    io.backend_connection,
                )
                .await?
            {
                CacheLookupResult::Hit => return Ok(PreparedRequest::Served),
                CacheLookupResult::PartialHit => request
                    .cache_availability()
                    .map(Self::request_cache_availability),
                CacheLookupResult::Miss => None,
            }
        };
        let mut availability = availability.or(preloaded_availability).or_else(|| {
            request
                .message_id_value()
                .is_some()
                .then(ArticleAvailability::new)
        });
        if self
            .try_adaptive_precheck(router, request, io, availability.as_mut())
            .await?
        {
            return Ok(PreparedRequest::Served);
        }

        Ok(PreparedRequest::Continue { availability })
    }

    const fn request_cache_availability(
        availability: crate::protocol::RequestCacheAvailability,
    ) -> ArticleAvailability {
        ArticleAvailability::from_missing_bits(availability.missing_bits())
    }

    pub(super) fn refresh_request_availability_with_detached(
        &self,
        request: &RequestContext,
        detached_missing: Option<&std::sync::atomic::AtomicUsize>,
        availability: &mut ArticleAvailability,
    ) {
        let mut missing_bits = availability.missing_bits();
        if let Some(detached) = detached_missing {
            missing_bits |= detached.load(Ordering::Acquire);
        }
        if let Some(lookup) = crate::command::CommandHandler::article_lookup_request(request)
            && let Some(fresh) = self
                .cache
                .availability_for_request_message_id(lookup.message_id().as_str())
        {
            missing_bits |= fresh.missing_bits();
        }
        if missing_bits != availability.missing_bits() {
            *availability = ArticleAvailability::from_missing_bits(missing_bits);
        }
    }

    fn refresh_request_availability(
        &self,
        request: &RequestContext,
        availability: &mut ArticleAvailability,
    ) {
        self.refresh_request_availability_with_detached(request, None, availability);
    }

    async fn try_adaptive_precheck(
        &self,
        router: &Arc<BackendSelector>,
        request: &RequestContext,
        io: &mut RequestExecutionIo<'_>,
        availability: Option<&mut ArticleAvailability>,
    ) -> Result<bool, SessionError> {
        if !self.adaptive_precheck || !(request.is_stat() || request.is_head()) {
            return Ok(false);
        }
        if request.is_head() && !self.cache.stores_payload_responses() {
            return Ok(false);
        }
        let Some(msg_id) = request.message_id_value() else {
            return Ok(false);
        };
        let Some(availability) = availability else {
            return Ok(false);
        };

        release_backend_lease(io.backend_connection);
        let deps = self.precheck_deps(router);
        let Some(response) = precheck::precheck(&deps, request, &msg_id, availability).await else {
            self.refresh_request_availability(request, availability);
            return Ok(false);
        };

        let client_write = io.client_writer.get_mut();
        let bytes_written = match response {
            precheck::PrecheckResponse::Cached(entry) => {
                if let Some(write) = write_cached_article_response(
                    &mut *client_write,
                    &entry,
                    request.kind(),
                    msg_id.as_str(),
                    io.backend_connection,
                )
                .await
                .map_err(|e| SessionError::from(anyhow::Error::from(e)))?
                {
                    write.wire_len.get()
                } else {
                    let merged =
                        availability.missing_bits() | entry.to_availability().missing_bits();
                    *availability = ArticleAvailability::from_missing_bits(merged);
                    return Ok(false);
                }
            }
            precheck::PrecheckResponse::Direct(response) => {
                Self::write_precheck_direct_response(&mut *client_write, response).await?
            }
        };
        *io.backend_to_client_bytes = io.backend_to_client_bytes.add(bytes_written);
        self.record_user_command();
        self.record_user_bytes_transferred(
            request.request_wire_len().as_u64(),
            bytes_written as u64,
        );
        Ok(true)
    }

    async fn write_precheck_direct_response<W>(
        client_write: &mut W,
        response: precheck::DirectResponse,
    ) -> Result<usize, SessionError>
    where
        W: AsyncWrite + Unpin,
    {
        let len = match response {
            precheck::DirectResponse::Framed(response) => {
                let len = response.len();
                response
                    .write_to(client_write)
                    .await
                    .map_err(|e| SessionError::from(anyhow::Error::from(e)))?;
                len
            }
            precheck::DirectResponse::SingleLine(response) => {
                let len = response.len();
                client_write
                    .write_all(&response)
                    .await
                    .map_err(|e| SessionError::from(anyhow::Error::from(e)))?;
                len
            }
        };
        client_write
            .flush()
            .await
            .map(|()| len)
            .map_err(|e| SessionError::from(anyhow::Error::from(e)))
    }

    async fn write_backend_error_response<W>(client_write: &mut W) -> Result<usize, SessionError>
    where
        W: AsyncWrite + Unpin,
    {
        client_write
            .write_all(crate::protocol::BACKEND_ERROR)
            .await
            .map_err(|e| SessionError::from(anyhow::Error::from(e)))?;
        client_write
            .flush()
            .await
            .map(|()| crate::protocol::BACKEND_ERROR.len())
            .map_err(|e| SessionError::from(anyhow::Error::from(e)))
    }

    async fn execute_article_retry_loop(
        &self,
        router: &Arc<BackendSelector>,
        request: &mut RequestContext,
        availability: Option<ArticleAvailability>,
        io: &mut RequestExecutionIo<'_>,
    ) -> Result<(), SessionError> {
        self.execute_article_retry_loop_with_budget_and_suppressed(
            router,
            request,
            availability,
            SuppressedBackends::empty(),
            io,
            ArticleLookupBudget::from_duration(self.article_lookup_timeout),
        )
        .await
    }

    pub(super) async fn execute_article_retry_loop_with_suppressed(
        &self,
        router: &Arc<BackendSelector>,
        request: &mut RequestContext,
        availability: Option<ArticleAvailability>,
        initial_suppressed: SuppressedBackends,
        io: &mut RequestExecutionIo<'_>,
    ) -> Result<(), SessionError> {
        self.execute_article_retry_loop_with_budget_and_suppressed(
            router,
            request,
            availability,
            initial_suppressed,
            io,
            ArticleLookupBudget::from_duration(self.article_lookup_timeout),
        )
        .await
    }

    #[cfg(test)]
    async fn execute_article_retry_loop_with_budget(
        &self,
        router: &Arc<BackendSelector>,
        request: &mut RequestContext,
        availability: Option<ArticleAvailability>,
        io: &mut RequestExecutionIo<'_>,
        budget: ArticleLookupBudget,
    ) -> Result<(), SessionError> {
        self.execute_article_retry_loop_with_budget_and_suppressed(
            router,
            request,
            availability,
            SuppressedBackends::empty(),
            io,
            budget,
        )
        .await
    }

    async fn execute_article_retry_loop_with_budget_and_suppressed(
        &self,
        router: &Arc<BackendSelector>,
        request: &mut RequestContext,
        availability: Option<ArticleAvailability>,
        initial_suppressed: SuppressedBackends,
        io: &mut RequestExecutionIo<'_>,
        budget: ArticleLookupBudget,
    ) -> Result<(), SessionError> {
        trace!(
            "Client {} starting availability routing for request kind={:?}, verb={:?}",
            self.client_addr,
            request.kind(),
            request.verb()
        );

        let mut availability = availability.unwrap_or_default();
        let mut unavailable_backends = initial_suppressed;
        let mut has_confirmed_430 = availability.has_availability_info();
        let mut probes = None;
        let mut first_attempt = true;
        let mut deferred = 0;
        let mut retry_stat_sweep_done = false;
        trace!(
            "Client {} availability routing: missing_bits={:08b}, backend_count={}",
            self.client_addr,
            availability.missing_bits(),
            router.backend_count().get()
        );

        while !availability.all_exhausted(router.availability_mask()) {
            if budget.is_exhausted() {
                debug!(
                    client = %self.client_addr,
                    msg_id = ?request.message_id_value(),
                    "Article lookup budget expired before client delivery; returning 403"
                );
                release_backend_lease(io.backend_connection);
                let bytes_written = {
                    let client_write = io.client_writer.get_mut();
                    Self::write_backend_error_response(client_write).await?
                };
                *io.backend_to_client_bytes = io.backend_to_client_bytes.add(bytes_written);
                self.record_user_command();
                self.record_user_bytes_transferred(
                    request.request_wire_len().as_u64(),
                    bytes_written as u64,
                );
                return Ok(());
            }

            let is_first_attempt = first_attempt;
            if first_attempt && !has_confirmed_430 {
                probes = self.spawn_non_primary_tier_stat_prefetch(
                    router,
                    request,
                    &availability,
                    unavailable_backends,
                    Some(budget),
                );
            }
            first_attempt = false;

            if !is_first_attempt {
                // Pick up detached STAT probe and concurrent-request 430s before
                // dispatching another probe or backend attempt, without triggering
                // a full payload lookup or mutating cache hit/miss counters.
                self.refresh_request_availability_with_detached(
                    request,
                    probes.as_ref().and_then(|p| p.detached_missing_mask()),
                    &mut availability,
                );
                if availability.all_exhausted(router.availability_mask()) {
                    break;
                }
            }

            if has_confirmed_430 {
                unavailable_backends.resume_deferred(deferred);
                let mut state = ArticleAttemptState {
                    availability: &mut availability,
                    client_to_backend_bytes: io.client_to_backend_bytes,
                    backend_connection: io.backend_connection,
                    unavailable_backends: &mut unavailable_backends,
                    lookup_budget: Some(budget),
                };
                if !retry_stat_sweep_done {
                    probes = self.parallel_retry_stat_sweep(router, request, &mut state, probes);
                    retry_stat_sweep_done = true;
                }
                if let Some(probes) = &mut probes {
                    let had_pending = probes.has_pending();
                    let pending = probes.wait_for_eligible(router, &mut state).await;
                    deferred = unavailable_backends.defer_pending(pending);
                    if had_pending {
                        self.refresh_request_availability_with_detached(
                            request,
                            probes.detached_missing_mask(),
                            &mut availability,
                        );
                    }
                }
                if availability.all_exhausted(router.availability_mask()) {
                    break;
                }
                if budget.is_exhausted() {
                    continue;
                }
            }

            if self.should_use_backend_pipeline(
                router,
                request,
                &availability,
                unavailable_backends,
            ) {
                match self
                    .try_backend_pipeline_attempt(
                        router,
                        request,
                        io,
                        &mut availability,
                        &mut unavailable_backends,
                        budget,
                    )
                    .await?
                {
                    PipelineAttemptDecision::Completed => return Ok(()),
                    PipelineAttemptDecision::RetryNext { confirmed_430 } => {
                        if confirmed_430 {
                            has_confirmed_430 = true;
                        }
                        continue;
                    }
                    PipelineAttemptDecision::NoRetryableBackend => {
                        release_backend_lease(io.backend_connection);
                        let bytes_written = {
                            let client_write = io.client_writer.get_mut();
                            Self::write_backend_error_response(client_write).await?
                        };
                        *io.backend_to_client_bytes = io.backend_to_client_bytes.add(bytes_written);
                        self.record_user_command();
                        self.record_user_bytes_transferred(
                            request.request_wire_len().as_u64(),
                            bytes_written as u64,
                        );
                        return Ok(());
                    }
                    PipelineAttemptDecision::FallbackDirect => {}
                }
            }

            let attempt = self
                .try_backend_for_article_with_options(
                    router,
                    request,
                    io.client_writer,
                    &mut ArticleAttemptState {
                        availability: &mut availability,
                        client_to_backend_bytes: io.client_to_backend_bytes,
                        backend_connection: io.backend_connection,
                        unavailable_backends: &mut unavailable_backends,
                        lookup_budget: Some(budget),
                    },
                    super::command_execution::AttemptDispatchOptions {
                        is_retry_attempt: has_confirmed_430 && probes.is_none(),
                        transfer_mode: *io.transfer_mode,
                        detached_missing: probes.as_ref().and_then(|p| p.detached_missing_mask()),
                    },
                )
                .await;
            match attempt {
                Ok(BackendAttemptResult::Success) => {
                    let response = request
                        .response_metadata()
                        .expect("successful direct attempt records response metadata");
                    io.transfer_mode.observe_passthrough_response(
                        request,
                        response.status(),
                        response.wire_len().get() as u64,
                        self.cache.stores_payload_responses(),
                    );
                    *io.backend_to_client_bytes =
                        io.backend_to_client_bytes.add(response.wire_len().get());
                    return Ok(());
                }
                Ok(BackendAttemptResult::ArticleNotFound { missing }) => {
                    has_confirmed_430 = true;
                    let backend_id = missing.backend_id();
                    trace!(
                        "Client {} backend {:?} returned 430 during retry",
                        self.client_addr, backend_id
                    );
                }
                Ok(BackendAttemptResult::BackendUnavailable) => {}
                Ok(BackendAttemptResult::NoRetryableBackend) => {
                    release_backend_lease(io.backend_connection);
                    let bytes_written = {
                        let client_write = io.client_writer.get_mut();
                        Self::write_backend_error_response(client_write).await?
                    };
                    *io.backend_to_client_bytes = io.backend_to_client_bytes.add(bytes_written);
                    self.record_user_command();
                    self.record_user_bytes_transferred(
                        request.request_wire_len().as_u64(),
                        bytes_written as u64,
                    );
                    return Ok(());
                }
                Err(e @ SessionError::ClientDisconnect(_)) => {
                    debug!(
                        "Client {} disconnected during article retry for {:?}",
                        self.client_addr,
                        request.message_id_value()
                    );
                    return Err(e);
                }
                Err(error) if error.blocks_another_response() => {
                    debug!(
                        client = %self.client_addr,
                        error = %error,
                        "Response already reached the client; not sending another response"
                    );
                    return Err(error);
                }
                Err(SessionError::Backend(e)) => {
                    warn!(
                        client = %self.client_addr,
                        error = %e,
                        "Backend error during article retry (will try next backend)"
                    );
                }
            }
        }

        trace!(
            "Client {} all backends exhausted for {:?}, sending 430",
            self.client_addr,
            request.message_id_value()
        );
        release_backend_lease(io.backend_connection);
        {
            let client_write = io.client_writer.get_mut();
            self.send_430_to_client(client_write, io.backend_to_client_bytes)
                .await?;
        }
        self.record_user_command();
        self.record_user_bytes_transferred(
            request.request_wire_len().as_u64(),
            crate::protocol::NO_SUCH_ARTICLE.len() as u64,
        );

        Ok(())
    }

    fn should_use_backend_pipeline(
        &self,
        router: &BackendSelector,
        request: &RequestContext,
        availability: &ArticleAvailability,
        suppressed_backends: SuppressedBackends,
    ) -> bool {
        if CommandHandler::article_lookup_request(request).is_none() {
            return false;
        }
        let Some(active_clients) = self.active_clients.as_ref() else {
            return false;
        };
        let concurrent_clients = active_clients.load(Ordering::Relaxed);
        let Some(tier_capacity) =
            router.active_pipelined_tier_capacity(availability, suppressed_backends)
        else {
            return false;
        };
        concurrent_clients > tier_capacity
    }

    async fn try_backend_pipeline_attempt(
        &self,
        router: &Arc<BackendSelector>,
        request: &mut RequestContext,
        io: &mut RequestExecutionIo<'_>,
        availability: &mut ArticleAvailability,
        unavailable_backends: &mut SuppressedBackends,
        budget: ArticleLookupBudget,
    ) -> Result<PipelineAttemptDecision, SessionError> {
        // Release any direct-path retained lease so pipeline workers can use the full pool.
        release_backend_lease(io.backend_connection);

        let route_request = RouteRequest::new(self.client_id)
            .with_availability(availability)
            .suppressing_backends(*unavailable_backends);

        let article_backend = match router.route_article_or_delay(&route_request) {
            Ok(ArticleRouteDecision::Selected(backend)) => backend,
            Ok(ArticleRouteDecision::BackpressureDelay(delay)) => {
                let _backpressure_wait = router.enter_backpressure_wait(&route_request);
                if !budget.sleep_capped(delay).await {
                    return Ok(PipelineAttemptDecision::NoRetryableBackend);
                }
                return Ok(PipelineAttemptDecision::RetryNext {
                    confirmed_430: false,
                });
            }
            Err(_) => return Ok(PipelineAttemptDecision::NoRetryableBackend),
        };

        let backend_id = article_backend.backend_id();
        let guard = BackendSelector::guard_for_routed_backend(Arc::clone(router), backend_id);

        let (Some(queue), Some(provider)) = (
            router.get_backend_queue(backend_id).cloned(),
            router.backend_provider(backend_id).cloned(),
        ) else {
            drop(guard);
            return Ok(PipelineAttemptDecision::FallbackDirect);
        };

        let Some(detached_writer) = io.client_writer.take_detached() else {
            drop(guard);
            return Ok(PipelineAttemptDecision::FallbackDirect);
        };

        let owned_request = std::mem::replace(request, RequestContext::from_verb_args(b"", b""));
        let (tx, mut rx) = oneshot::channel();
        let queued = QueuedPipelineRequest::with_deadline(
            owned_request,
            detached_writer,
            self.client_addr,
            tx,
            budget.deadline(),
        );
        let lookup = Arc::clone(&queued.lookup);

        let needs_worker_spawn = match queue.try_enqueue(queued) {
            EnqueueOutcome::Enqueued { needs_worker_spawn } => needs_worker_spawn,
            EnqueueOutcome::Rejected(returned) => {
                drop(returned);
                io.client_writer.restore_detached(
                    lookup
                        .take_writer()
                        .expect("rejected request owns its writer"),
                );
                *request = lookup.into_request();
                drop(guard);
                return Ok(PipelineAttemptDecision::FallbackDirect);
            }
        };

        self.metrics.record_pipeline_enqueue();

        if needs_worker_spawn {
            spawn_backend_pipeline_worker(PipelineWorkerContext {
                router: Arc::clone(router),
                backend_id,
                tier: self.tier_for_backend(backend_id),
                queue,
                provider,
                metrics: self.metrics.clone(),
                buffer_pool: self.buffer_pool.clone(),
                cache: Arc::clone(&self.cache),
                pipeline_write_idle: self.pipeline_write_idle_timeout,
            });
        }

        let outcome = match tokio::time::timeout_at(budget.deadline(), &mut rx).await {
            Ok(outcome) => outcome,
            Err(_) => {
                if let Some(writer) = lookup.take_writer() {
                    rx.close();
                    io.client_writer.restore_detached(writer);
                    *request = lookup.into_request();
                    return Ok(PipelineAttemptDecision::NoRetryableBackend);
                }
                // The worker owns the response. Its status read uses the same
                // deadline, but delivery may already have started.
                rx.await
            }
        };
        guard.complete();
        *request = lookup.into_request();

        match outcome {
            Ok(PipelineRequestOutcome::Completed {
                client_writer,
                status_code,
                wire_len,
                sent_wire_len,
            }) => {
                io.client_writer.restore_detached(client_writer);
                self.record_user_command();
                self.record_user_bytes_transferred(sent_wire_len, wire_len as u64);
                *io.client_to_backend_bytes = io
                    .client_to_backend_bytes
                    .add(usize::try_from(sent_wire_len).unwrap_or(usize::MAX));
                *io.backend_to_client_bytes = io.backend_to_client_bytes.add(wire_len);
                io.transfer_mode.observe_passthrough_response(
                    request,
                    status_code,
                    wire_len as u64,
                    self.cache.stores_payload_responses(),
                );
                Ok(PipelineAttemptDecision::Completed)
            }
            Ok(PipelineRequestOutcome::ArticleNotFound {
                client_writer,
                status_code,
                sent_wire_len,
            }) => {
                io.client_writer.restore_detached(client_writer);
                *io.client_to_backend_bytes = io
                    .client_to_backend_bytes
                    .add(usize::try_from(sent_wire_len).unwrap_or(usize::MAX));
                let confirmed_430 = if let Ok(missing) =
                    AuthoritativeArticleMissing::from_status_code(article_backend, status_code)
                {
                    self.record_authoritative_missing_for_request(&missing, request, availability)
                        .await;
                    true
                } else {
                    false
                };
                Ok(PipelineAttemptDecision::RetryNext { confirmed_430 })
            }
            Ok(PipelineRequestOutcome::LookupRefused {
                client_writer,
                status_code,
                sent_wire_len,
            }) => {
                io.client_writer.restore_detached(client_writer);
                *io.client_to_backend_bytes = io
                    .client_to_backend_bytes
                    .add(usize::try_from(sent_wire_len).unwrap_or(usize::MAX));
                debug!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    status_code = status_code.as_u16(),
                    "Backend pipeline lookup refused before client delivery; suppressing backend"
                );
                unavailable_backends.suppress(backend_id);
                Ok(PipelineAttemptDecision::RetryNext {
                    confirmed_430: false,
                })
            }
            Ok(PipelineRequestOutcome::BackendRetryable {
                client_writer,
                sent_wire_len,
                reason,
            }) => {
                io.client_writer.restore_detached(client_writer);
                if sent_wire_len > 0 {
                    *io.client_to_backend_bytes = io
                        .client_to_backend_bytes
                        .add(usize::try_from(sent_wire_len).unwrap_or(usize::MAX));
                }
                // A sibling's client write failure leaves this provider eligible
                // for a fresh connection within the original lookup budget.
                if let crate::router::backend_queue::PipelineInterruption::Backend(reason) = reason
                {
                    debug!(
                        client = %self.client_addr,
                        backend = backend_id.as_index(),
                        reason,
                        "Backend pipeline attempt failed before client delivery; retrying next backend"
                    );
                    unavailable_backends.suppress(backend_id);
                }
                Ok(PipelineAttemptDecision::RetryNext {
                    confirmed_430: false,
                })
            }
            Ok(PipelineRequestOutcome::TransferError {
                client_writer,
                error,
                sent_wire_len,
                client_bytes_written,
            }) => {
                let client_bytes_written = client_bytes_written.as_u64();
                io.client_writer.restore_detached(client_writer);
                if sent_wire_len > 0 {
                    *io.client_to_backend_bytes = io
                        .client_to_backend_bytes
                        .add(usize::try_from(sent_wire_len).unwrap_or(usize::MAX));
                }
                if client_bytes_written > 0 {
                    *io.backend_to_client_bytes = io
                        .backend_to_client_bytes
                        .add(usize::try_from(client_bytes_written).unwrap_or(usize::MAX));
                }
                if sent_wire_len > 0 || client_bytes_written > 0 {
                    self.record_user_bytes_transferred(sent_wire_len, client_bytes_written);
                }
                let session_error = SessionError::from(error);
                match session_error {
                    SessionError::ClientDisconnect(_) => Err(session_error),
                    err if err.blocks_another_response() => Err(err),
                    SessionError::Backend(err) => {
                        warn!(
                            client = %self.client_addr,
                            backend = backend_id.as_index(),
                            error = %err,
                            "Backend pipeline transfer error before delivery; retrying next backend"
                        );
                        unavailable_backends.suppress(backend_id);
                        Ok(PipelineAttemptDecision::RetryNext {
                            confirmed_430: false,
                        })
                    }
                }
            }
            Err(_) => Err(SessionError::Backend(anyhow::anyhow!(
                "backend pipeline worker exited before completing request"
            ))),
        }
    }

    /// Record 430 response in availability tracker.
    ///
    /// Note: `complete_command` is handled by [`crate::router::CommandGuard`] RAII, not here.
    pub(super) fn record_authoritative_article_missing(
        &self,
        missing: &AuthoritativeArticleMissing,
        availability: &mut crate::cache::ArticleAvailability,
    ) {
        let backend_id = missing.backend_id();
        availability.record_missing_slot(missing.availability_slot());

        // Track 430 responses in 4xx metrics for visibility in TUI
        // While 430 is normal retry behavior (not a failure), users want to see
        // these counted to understand backend article distribution
        self.metrics.record_error_4xx(backend_id);
    }

    /// Record an authoritative 430 in both request-local availability and the shared cache.
    pub(super) async fn record_authoritative_missing_for_request(
        &self,
        missing: &AuthoritativeArticleMissing,
        request: &RequestContext,
        availability: &mut crate::cache::ArticleAvailability,
    ) {
        self.record_authoritative_article_missing(missing, availability);
        if let Some(article_request) = CommandHandler::article_lookup_request(request) {
            self.cache
                .record_availability_missing(
                    article_request.message_id(),
                    missing.availability_slot(),
                )
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::cache::UnifiedCache;
    use crate::protocol::{RequestCacheAvailability, StatusCode};
    use crate::session::ClientSession;
    use crate::types::{BackendId, MessageId};
    use std::time::Duration;

    #[tokio::test]
    async fn status_fact_preserves_missing_backend_without_payload() {
        let cache = UnifiedCache::memory(1_000_000, Duration::from_secs(60));
        let msg_id = MessageId::from_borrowed("<ordered-success@example.com>").unwrap();

        cache
            .record_availability_missing(
                msg_id.clone(),
                crate::cache::AvailabilitySlot::new(0).unwrap(),
            )
            .await;
        cache
            .record_backend_has_status(
                msg_id.clone(),
                StatusCode::new(222),
                BackendId::from_index(1),
                crate::cache::ttl::CacheTier::new(0),
            )
            .await;
        cache.sync().await;

        let entry = cache
            .get(&msg_id)
            .await
            .expect("cache facts must preserve mixed success/missing availability");
        assert_eq!(entry.status_code(), StatusCode::new(222));
        assert_eq!(entry.payload_len().get(), 0);
        assert!(!entry.should_try_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
        assert!(entry.should_try_slot(crate::cache::AvailabilitySlot::new(1).unwrap()));
        assert_eq!(entry.availability().missing_bits(), 0b0000_0001);
    }

    #[test]
    fn request_cache_availability_discards_positive_checked_bits_for_retry() {
        let availability = ClientSession::request_cache_availability(
            RequestCacheAvailability::from_bits(0b0000_0110, 0b0000_0010),
        );

        assert!(availability.should_try_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
        assert!(!availability.should_try_slot(crate::cache::AvailabilitySlot::new(1).unwrap()));
        assert!(availability.should_try_slot(crate::cache::AvailabilitySlot::new(2).unwrap()));
        assert_eq!(availability.missing_bits(), 0b0000_0010);
    }

    mod prop_tests {
        use super::super::{ArticleAvailability, RequestExecutionIo, SuppressedBackends};
        use crate::auth::AuthHandler;
        use crate::cache::{AvailabilitySlot, UnifiedCache};
        use crate::config::BackendSelectionStrategy;
        use crate::metrics::MetricsCollector;
        use crate::pool::{BufferPool, DeadpoolConnectionProvider};
        use crate::protocol::{RequestContext, StatusCode};
        use crate::router::BackendSelector;
        use crate::session::ClientSession;
        use crate::session::handlers::PassthroughTransferMode;
        use crate::session::handlers::command_execution::{
            ArticleAttemptState, ArticleLookupBudget,
        };
        use crate::types::{
            BackendId, BackendToClientBytes, BufferSize, ClientAddress, ClientToBackendBytes,
            MessageId, ServerName,
        };
        use proptest::prelude::*;
        use std::net::SocketAddr;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::{TcpListener, TcpStream};

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum AttemptOutcome {
            Hit,
            Missing430,
            Refusal451,
            Refusal500,
            Refusal503,
            SessionFatal400,
            SessionFatal480,
            SessionFatal502,
            PoolExhausted,
            IoError,
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum LookupVerb {
            Article,
            Body,
            Head,
            Stat,
        }

        impl LookupVerb {
            const fn as_str(self) -> &'static str {
                match self {
                    Self::Article => "ARTICLE",
                    Self::Body => "BODY",
                    Self::Head => "HEAD",
                    Self::Stat => "STAT",
                }
            }

            const fn success_status(self) -> u16 {
                match self {
                    Self::Article => 220,
                    Self::Head => 221,
                    Self::Body => 222,
                    Self::Stat => 223,
                }
            }
        }

        #[derive(Debug, Clone)]
        struct BackendNodeSpec {
            tier: u8,
            cached_430: bool,
            outcome: AttemptOutcome,
        }

        fn attempt_outcome_strategy() -> impl Strategy<Value = AttemptOutcome> {
            prop_oneof![
                Just(AttemptOutcome::Hit),
                Just(AttemptOutcome::Missing430),
                Just(AttemptOutcome::Refusal451),
                Just(AttemptOutcome::Refusal500),
                Just(AttemptOutcome::Refusal503),
                Just(AttemptOutcome::SessionFatal400),
                Just(AttemptOutcome::SessionFatal480),
                Just(AttemptOutcome::SessionFatal502),
                Just(AttemptOutcome::PoolExhausted),
                Just(AttemptOutcome::IoError),
            ]
        }

        fn lookup_verb_strategy() -> impl Strategy<Value = LookupVerb> {
            prop_oneof![
                Just(LookupVerb::Article),
                Just(LookupVerb::Body),
                Just(LookupVerb::Head),
                Just(LookupVerb::Stat),
            ]
        }

        fn topology_strategy() -> impl Strategy<Value = Vec<BackendNodeSpec>> {
            prop::collection::vec((1usize..=2, any::<bool>()), 1..=3)
                .prop_flat_map(|tiers| {
                    let mut node_strategies = Vec::new();
                    for (tier_idx, (count, _)) in tiers.into_iter().enumerate() {
                        let tier = u8::try_from(tier_idx).unwrap();
                        for _ in 0..count {
                            node_strategies.push((
                                Just(tier),
                                any::<bool>(),
                                attempt_outcome_strategy(),
                            ));
                        }
                    }
                    node_strategies
                })
                .prop_map(|nodes| {
                    nodes
                        .into_iter()
                        .map(|(tier, cached_430, outcome)| BackendNodeSpec {
                            tier,
                            cached_430,
                            outcome,
                        })
                        .collect()
                })
        }

        async fn spawn_outcome_server(
            outcome: AttemptOutcome,
            body_attempts: Arc<AtomicUsize>,
            accepts: Arc<AtomicUsize>,
        ) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();

            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    accepts.fetch_add(1, Ordering::SeqCst);
                    let body_attempts = Arc::clone(&body_attempts);
                    tokio::spawn(async move {
                        let (read_half, mut write_half) = stream.into_split();
                        let mut reader = BufReader::new(read_half);
                        if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                            return;
                        }
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            match RequestContext::parse(line.as_bytes()).map(|req| req.kind()) {
                                Some(crate::protocol::RequestKind::Mode) => {
                                    let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                }
                                Some(crate::protocol::RequestKind::Quit) => {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                }
                                Some(crate::protocol::RequestKind::Date) => {
                                    let _ = write_half.write_all(b"111 20260526120000\r\n").await;
                                }
                                Some(
                                    kind @ (crate::protocol::RequestKind::Article
                                    | crate::protocol::RequestKind::Body
                                    | crate::protocol::RequestKind::Head
                                    | crate::protocol::RequestKind::Stat),
                                ) => {
                                    body_attempts.fetch_add(1, Ordering::SeqCst);
                                    match outcome {
                                        AttemptOutcome::Hit | AttemptOutcome::PoolExhausted => {
                                            let hit_bytes: &[u8] = match kind {
                                                crate::protocol::RequestKind::Article => {
                                                    b"220 0 <prop@example.com> art\r\nSubject: ok\r\n\r\npayload\r\n.\r\n"
                                                }
                                                crate::protocol::RequestKind::Head => {
                                                    b"221 0 <prop@example.com> head\r\nSubject: ok\r\n.\r\n"
                                                }
                                                crate::protocol::RequestKind::Body => {
                                                    b"222 0 <prop@example.com> body follows\r\npayload\r\n.\r\n"
                                                }
                                                crate::protocol::RequestKind::Stat => {
                                                    b"223 0 <prop@example.com> status\r\n"
                                                }
                                                _ => unreachable!(),
                                            };
                                            let _ = write_half.write_all(hit_bytes).await;
                                        }
                                        AttemptOutcome::Missing430 => {
                                            let _ = write_half
                                                .write_all(b"430 No such article\r\n")
                                                .await;
                                        }
                                        AttemptOutcome::Refusal451 => {
                                            let _ = write_half
                                                .write_all(b"451 Local error in processing\r\n")
                                                .await;
                                        }
                                        AttemptOutcome::Refusal500 => {
                                            let _ = write_half
                                                .write_all(b"500 Temporary error\r\n")
                                                .await;
                                        }
                                        AttemptOutcome::Refusal503 => {
                                            let _ = write_half
                                                .write_all(b"503 Feature unavailable\r\n")
                                                .await;
                                        }
                                        AttemptOutcome::SessionFatal400 => {
                                            let _ = write_half
                                                .write_all(b"400 Service unavailable\r\n")
                                                .await;
                                        }
                                        AttemptOutcome::SessionFatal480 => {
                                            let _ = write_half
                                                .write_all(b"480 Authentication required\r\n")
                                                .await;
                                        }
                                        AttemptOutcome::SessionFatal502 => {
                                            let _ = write_half
                                                .write_all(b"502 Access denied\r\n")
                                                .await;
                                        }
                                        AttemptOutcome::IoError => {
                                            drop(write_half);
                                            drop(reader);
                                            break;
                                        }
                                    }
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

            port
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                failure_persistence: None,
                ..ProptestConfig::with_cases(48)
            })]

            #[test]
            fn prop_article_retry_escalation_suppression_430_vs_503(
                specs in topology_strategy(),
                verb in lookup_verb_strategy(),
                seed_counter in 0usize..10_000usize,
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();

                rt.block_on(async move {
                    let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                    let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
                    let session = ClientSession::builder(
                        ClientAddress::from(addr),
                        BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                        Arc::new(AuthHandler::new(None, None).unwrap()),
                        MetricsCollector::new(specs.len().max(1)),
                    )
                    .with_cache(Arc::clone(&cache))
                    .build();

                    // Use LeastLoaded while keeping pool pressure free of queued commands
                    // unless a test explicitly injects pending backlog.
                    let mut router = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
                    let mut attempt_counters = Vec::with_capacity(specs.len());
                    let mut accept_counters = Vec::with_capacity(specs.len());
                    let mut providers = Vec::with_capacity(specs.len());

                    for spec in &specs {
                        let counter = Arc::new(AtomicUsize::new(0));
                        let accepts = Arc::new(AtomicUsize::new(0));
                        let port = spawn_outcome_server(
                            spec.outcome,
                            Arc::clone(&counter),
                            Arc::clone(&accepts),
                        )
                        .await;
                        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                            .max_connections(1)
                            .build()
                            .unwrap();
                        router.add_backend(
                            ServerName::try_new(format!("b-{}", attempt_counters.len())).unwrap(),
                            provider.clone(),
                            spec.tier,
                        );
                        providers.push(provider);
                        attempt_counters.push(counter);
                        accept_counters.push(accepts);
                    }
                    let router = Arc::new(router);

                    // Warm non-exhausted backends and hold the slot on PoolExhausted backends.
                    let mut held_guards = Vec::new();
                    for (idx, spec) in specs.iter().enumerate() {
                        if !spec.cached_430 && spec.outcome == AttemptOutcome::PoolExhausted {
                            let guard = providers[idx]
                                .checkout_connection_guard()
                                .await
                                .unwrap()
                                .activate();
                            held_guards.push(guard);
                        } else if !spec.cached_430 {
                            providers[idx]
                                .checkout_connection_guard()
                                .await
                                .unwrap()
                                .release();
                        }
                    }

                    let msg_text = format!("<prop-tier-{seed_counter}@example.com>");
                    let msg_id = MessageId::new(msg_text.clone()).unwrap();
                    for (idx, spec) in specs.iter().enumerate() {
                        if spec.cached_430 {
                            cache
                                .record_availability_missing(
                                    msg_id.clone(),
                                    AvailabilitySlot::new(idx).unwrap(),
                                )
                                .await;
                        }
                    }
                    cache.sync().await;

                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let client_port = listener.local_addr().unwrap().port();
                    let client_stream = TcpStream::connect(("127.0.0.1", client_port)).await.unwrap();
                    let (proxy_side, _) = listener.accept().await.unwrap();
                    let (_proxy_read, proxy_write) = proxy_side.into_split();
                    let (client_read, _client_write) = client_stream.into_split();
                    let mut client_writer = crate::session::ClientWriter::new(proxy_write);

                    let raw_cmd = format!("{} {msg_text}\r\n", verb.as_str());
                    let mut request = RequestContext::parse(raw_cmd.as_bytes()).unwrap();
                    let mut backend_connection = None;
                    let mut client_to_backend_bytes = ClientToBackendBytes::zero();
                    let mut backend_to_client_bytes = BackendToClientBytes::zero();
                    let mut transfer_mode = PassthroughTransferMode::Buffered;

                    let route = session
                        .route_and_execute_request(
                            Arc::clone(&router),
                            &mut request,
                            RequestExecutionIo {
                                client_writer: &mut client_writer,
                                backend_connection: &mut backend_connection,
                                client_to_backend_bytes: &mut client_to_backend_bytes,
                                backend_to_client_bytes: &mut backend_to_client_bytes,
                                transfer_mode: &mut transfer_mode,
                            },
                        );
                    // A saturated tier waits in the router before a pool checkout exists.
                    // Bound each idle clock jump so loopback I/O can become ready between timers.
                    let result = if held_guards.is_empty() {
                        route.await
                    } else {
                        tokio::time::pause();
                        let mut tick = tokio::time::interval(Duration::from_millis(1));
                        tokio::pin!(route);
                        let result = loop {
                            tokio::select! {
                                result = &mut route => break result,
                                _ = tick.tick() => {}
                            }
                        };
                        tokio::time::resume();
                        result
                    };
                    result.expect("route_and_execute_request should answer client cleanly");

                    if let Some(lease) = backend_connection.take() {
                        lease.complete_success();
                    }
                    drop(client_writer);
                    drop(held_guards);

                    let mut client_reader = BufReader::new(client_read);
                    let mut reply_line = String::new();
                    client_reader.read_line(&mut reply_line).await.unwrap();
                    let reply_status = StatusCode::parse(reply_line.as_bytes())
                        .expect("client must receive a valid NNTP status line");

                    cache.sync().await;
                    let cached_missing = cache
                        .get(&msg_id)
                        .await
                        .map_or(0usize, |entry| entry.availability().missing_bits());

                    // 1. Non-430 refusals, PoolExhausted, and IoError never record 430 bits.
                    for (idx, spec) in specs.iter().enumerate() {
                        let slot = AvailabilitySlot::new(idx).unwrap();
                        let bit_set = (cached_missing & slot.bit()) != 0;
                        if !spec.cached_430 && spec.outcome != AttemptOutcome::Missing430 {
                            assert!(
                                !bit_set,
                                "non-430 outcome {:?} recorded 430 bit on backend {}",
                                spec.outcome,
                                idx
                            );
                        }
                    }

                    // 2. A lower tier never receives attempts while any eligible current-tier
                    //    backend has not confirmed 430.
                    let max_tier = specs.iter().map(|s| s.tier).max().unwrap_or(0);
                    for tier in 0..=max_tier {
                        let lower_tier_attempted = specs.iter().enumerate().any(|(idx, s)| {
                            s.tier > tier && attempt_counters[idx].load(Ordering::SeqCst) > 0
                        });
                        if lower_tier_attempted {
                            let current_tier_all_430 = specs
                                .iter()
                                .enumerate()
                                .filter(|(_, s)| s.tier == tier)
                                .all(|(idx, _)| {
                                    (cached_missing & AvailabilitySlot::new(idx).unwrap().bit()) != 0
                                });
                            assert!(
                                current_tier_all_430,
                                "lower tier > {} received attempt before tier {} confirmed all 430",
                                tier,
                                tier
                            );
                        }
                    }

                    // 3. 430 is returned iff every eligible backend confirmed missing;
                    //    incomplete lookups answer 403.
                    let all_confirmed_missing = (0..specs.len())
                        .all(|idx| (cached_missing & AvailabilitySlot::new(idx).unwrap().bit()) != 0);
                    assert_eq!(
                        reply_status.is_article_missing(),
                        all_confirmed_missing,
                        "430 must be returned iff all backends confirmed missing; got status {} (missing={:b}, specs={:?})",
                        reply_status,
                        cached_missing,
                        specs
                    );

                    if !all_confirmed_missing {
                        let any_hit = specs.iter().enumerate().any(|(idx, s)| {
                            attempt_counters[idx].load(Ordering::SeqCst) > 0
                                && s.outcome == AttemptOutcome::Hit
                        });
                        if any_hit {
                            assert_eq!(reply_status.as_u16(), verb.success_status());
                        } else {
                            assert_eq!(
                                reply_status.as_u16(),
                                crate::protocol::codes::INTERNAL_FAULT,
                                "incomplete lookup must answer 403, got {}",
                                reply_status
                            );
                        }
                    }

                    // 4. Connection lifecycle: clean refusals reuse warmed connections;
                    //    session-fatal refusals retire them.
                    for (idx, spec) in specs.iter().enumerate() {
                        if attempt_counters[idx].load(Ordering::SeqCst) == 0 {
                            continue;
                        }
                        match spec.outcome {
                            AttemptOutcome::Refusal451
                            | AttemptOutcome::Refusal500
                            | AttemptOutcome::Refusal503 => {
                                providers[idx]
                                    .checkout_connection_guard()
                                    .await
                                    .unwrap()
                                    .release();
                                assert_eq!(
                                    accept_counters[idx].load(Ordering::SeqCst),
                                    1,
                                    "clean refusal {:?} must reuse warmed connection on backend {}",
                                    spec.outcome,
                                    idx
                                );
                            }
                            AttemptOutcome::SessionFatal400
                            | AttemptOutcome::SessionFatal480
                            | AttemptOutcome::SessionFatal502 => {
                                providers[idx]
                                    .checkout_connection_guard()
                                    .await
                                    .unwrap()
                                    .release();
                                assert_eq!(
                                    accept_counters[idx].load(Ordering::SeqCst),
                                    2,
                                    "session-fatal refusal {:?} must retire connection on backend {}",
                                    spec.outcome,
                                    idx
                                );
                            }
                            _ => {}
                        }
                    }
                });
            }
        }

        #[tokio::test]
        async fn adaptive_precheck_430_set_is_preserved_into_retry_loop() {
            let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
            let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(2),
            )
            .with_cache(Arc::clone(&cache))
            .with_adaptive_precheck(true)
            .build();

            let tier0_stat_attempts = Arc::new(AtomicUsize::new(0));
            let tier1_stat_attempts = Arc::new(AtomicUsize::new(0));

            let l0 = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let p0 = l0.local_addr().unwrap().port();
            let c0 = Arc::clone(&tier0_stat_attempts);
            tokio::spawn(async move {
                while let Ok((stream, _)) = l0.accept().await {
                    let c0 = Arc::clone(&c0);
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        if w.write_all(b"200 Ready\r\n").await.is_err() {
                            return;
                        }
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            match RequestContext::parse(line.as_bytes()).map(|req| req.kind()) {
                                Some(crate::protocol::RequestKind::Stat) => {
                                    c0.fetch_add(1, Ordering::SeqCst);
                                    let _ = w.write_all(b"430 No such article\r\n").await;
                                }
                                Some(crate::protocol::RequestKind::Quit) => {
                                    let _ = w.write_all(b"205 Goodbye\r\n").await;
                                    break;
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

            let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let p1 = l1.local_addr().unwrap().port();
            let c1 = Arc::clone(&tier1_stat_attempts);
            tokio::spawn(async move {
                while let Ok((stream, _)) = l1.accept().await {
                    let c1 = Arc::clone(&c1);
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        if w.write_all(b"200 Ready\r\n").await.is_err() {
                            return;
                        }
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            match RequestContext::parse(line.as_bytes()).map(|req| req.kind()) {
                                Some(crate::protocol::RequestKind::Stat) => {
                                    c1.fetch_add(1, Ordering::SeqCst);
                                    // Drop connection on STAT so precheck is inconclusive on tier 1.
                                    drop(w);
                                    break;
                                }
                                Some(crate::protocol::RequestKind::Quit) => {
                                    let _ = w.write_all(b"205 Goodbye\r\n").await;
                                    break;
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

            let mut router = BackendSelector::new();
            router.add_backend(
                ServerName::try_new("tier0".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
            );
            router.add_backend(
                ServerName::try_new("tier1".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                1,
            );
            let router = Arc::new(router);

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_port = listener.local_addr().unwrap().port();
            let client_stream = TcpStream::connect(("127.0.0.1", client_port))
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_proxy_read, proxy_write) = proxy_side.into_split();
            let (client_read, _client_write) = client_stream.into_split();
            let mut client_writer = crate::session::ClientWriter::new(proxy_write);

            let mut request =
                RequestContext::parse(b"STAT <precheck-430@example.com>\r\n").unwrap();
            let mut backend_connection = None;
            let mut client_to_backend_bytes = ClientToBackendBytes::zero();
            let mut backend_to_client_bytes = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            session
                .route_and_execute_request(
                    Arc::clone(&router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut client_to_backend_bytes,
                        backend_to_client_bytes: &mut backend_to_client_bytes,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();

            if let Some(lease) = backend_connection.take() {
                lease.complete_success();
            }
            drop(client_writer);

            let mut client_reader = BufReader::new(client_read);
            let mut reply_line = String::new();
            client_reader.read_line(&mut reply_line).await.unwrap();
            let status = StatusCode::parse(reply_line.as_bytes()).unwrap();
            assert_eq!(status.as_u16(), crate::protocol::codes::INTERNAL_FAULT);
            assert_eq!(
                tier0_stat_attempts.load(Ordering::SeqCst),
                1,
                "tier 0 already confirmed 430 in precheck and must not be re-queried by retry loop"
            );
            assert!(tier1_stat_attempts.load(Ordering::SeqCst) >= 1);
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Tier0StepOutcome {
            Hit222,
            Missing430,
            IoError,
            PoolExhausted,
            Refusal451,
            SessionFatal480,
        }

        fn tier0_step_strategy() -> impl Strategy<Value = Tier0StepOutcome> {
            prop_oneof![
                Just(Tier0StepOutcome::Hit222),
                Just(Tier0StepOutcome::Missing430),
                Just(Tier0StepOutcome::IoError),
                Just(Tier0StepOutcome::PoolExhausted),
                Just(Tier0StepOutcome::Refusal451),
                Just(Tier0StepOutcome::SessionFatal480),
            ]
        }

        async fn spawn_stat_and_body_server(
            body_outcome: Tier0StepOutcome,
            stat_reply: &'static [u8],
            stat_attempts: Arc<AtomicUsize>,
            body_attempts: Arc<AtomicUsize>,
        ) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();

            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let stat_attempts = Arc::clone(&stat_attempts);
                    let body_attempts = Arc::clone(&body_attempts);
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        if w.write_all(b"200 Ready\r\n").await.is_err() {
                            return;
                        }
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            match RequestContext::parse(line.as_bytes()).map(|req| req.kind()) {
                                Some(crate::protocol::RequestKind::Stat) => {
                                    stat_attempts.fetch_add(1, Ordering::SeqCst);
                                    if stat_reply.is_empty()
                                        || w.write_all(stat_reply).await.is_err()
                                    {
                                        break;
                                    }
                                }
                                Some(
                                    crate::protocol::RequestKind::Body
                                    | crate::protocol::RequestKind::Article,
                                ) => {
                                    body_attempts.fetch_add(1, Ordering::SeqCst);
                                    match body_outcome {
                                        Tier0StepOutcome::Hit222
                                        | Tier0StepOutcome::PoolExhausted => {
                                            let _ = w
                                                .write_all(
                                                    b"222 0 <gating@example.com> body follows\r\npayload\r\n.\r\n",
                                                )
                                                .await;
                                        }
                                        Tier0StepOutcome::Missing430 => {
                                            let _ = w.write_all(b"430 No such article\r\n").await;
                                        }
                                        Tier0StepOutcome::Refusal451 => {
                                            let _ = w
                                                .write_all(b"451 Local error in processing\r\n")
                                                .await;
                                        }
                                        Tier0StepOutcome::SessionFatal480 => {
                                            let _ = w
                                                .write_all(b"480 Authentication required\r\n")
                                                .await;
                                        }
                                        Tier0StepOutcome::IoError => {
                                            drop(w);
                                            drop(reader);
                                            break;
                                        }
                                    }
                                }
                                Some(crate::protocol::RequestKind::Date) => {
                                    let _ = w.write_all(b"111 20260526120000\r\n").await;
                                }
                                Some(crate::protocol::RequestKind::Quit) => {
                                    let _ = w.write_all(b"205 Goodbye\r\n").await;
                                    break;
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

            port
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                failure_persistence: None,
                ..ProptestConfig::with_cases(24)
            })]

            #[test]
            fn prop_stat_probe_gating_and_prefetch_once_across_outcome_sequences(
                tier0_outcomes in prop::collection::vec(tier0_step_strategy(), 2..=3),
                trigger_pipeline_backpressure in any::<bool>(),
                seed_counter in 0usize..10_000usize,
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();

                rt.block_on(async move {
                    let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                    let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
                    let active_clients = Arc::new(AtomicUsize::new(if trigger_pipeline_backpressure {
                        16
                    } else {
                        1
                    }));
                    let session = ClientSession::builder(
                        ClientAddress::from(addr),
                        BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                        Arc::new(AuthHandler::new(None, None).unwrap()),
                        MetricsCollector::new(tier0_outcomes.len() + 1),
                    )
                    .with_cache(Arc::clone(&cache))
                    .with_active_clients(Arc::clone(&active_clients))
                    .build();

                    let mut router = BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
                    let mut tier0_stat_counts = Vec::new();
                    let mut tier0_providers = Vec::new();

                    for (idx, &outcome) in tier0_outcomes.iter().enumerate() {
                        let stat_c = Arc::new(AtomicUsize::new(0));
                        let body_c = Arc::new(AtomicUsize::new(0));
                        let stat_reply = if outcome == Tier0StepOutcome::Missing430 {
                            b"430 No such article\r\n".as_slice()
                        } else {
                            b"223 0 <gating@example.com> status\r\n".as_slice()
                        };
                        let port = spawn_stat_and_body_server(
                            outcome,
                            stat_reply,
                            Arc::clone(&stat_c),
                            Arc::clone(&body_c),
                        )
                        .await;
                        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                            .max_connections(1)
                            .stat_missing(true)
                            .build()
                            .unwrap();
                        let queue = trigger_pipeline_backpressure.then(|| {
                            Arc::new(crate::router::backend_queue::BackendQueue::new(1, 1, 8))
                        });
                        router.add_backend_with_slot_and_queue(
                            ServerName::try_new(format!("t0-{idx}")).unwrap(),
                            provider.clone(),
                            0,
                            AvailabilitySlot::new(idx).unwrap(),
                            queue,
                        );
                        tier0_stat_counts.push(stat_c);
                        tier0_providers.push(provider);
                    }

                    // Backup tier 1 backend with stat_missing=true.
                    let tier1_stat_count = Arc::new(AtomicUsize::new(0));
                    let tier1_body_count = Arc::new(AtomicUsize::new(0));
                    let tier1_port = spawn_stat_and_body_server(
                        Tier0StepOutcome::Hit222,
                        b"223 0 <gating@example.com> status\r\n",
                        Arc::clone(&tier1_stat_count),
                        Arc::clone(&tier1_body_count),
                    )
                    .await;
                    let tier1_provider = DeadpoolConnectionProvider::builder("127.0.0.1", tier1_port)
                        .max_connections(1)
                        .stat_missing(true)
                        .build()
                        .unwrap();
                    let tier1_slot = AvailabilitySlot::new(tier0_outcomes.len()).unwrap();
                    router.add_backend_with_slot(
                        ServerName::try_new("t1-backup".to_string()).unwrap(),
                        tier1_provider,
                        1,
                        tier1_slot,
                    );
                    let router = Arc::new(router);

                    // Hold PoolExhausted backends before pausing time.
                    let mut held_guards = Vec::new();
                    for (idx, &outcome) in tier0_outcomes.iter().enumerate() {
                        if outcome == Tier0StepOutcome::PoolExhausted {
                            let guard = tier0_providers[idx]
                                .checkout_connection_guard()
                                .await
                                .unwrap()
                                .activate();
                            held_guards.push(guard);
                        }
                    }

                    // Connect client sockets before pausing tokio time, then push pending above
                    // hard queue depth (pipeline_window=1 + hard_limit=1 => pending >= 3).
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let client_port = listener.local_addr().unwrap().port();
                    let client_stream = TcpStream::connect(("127.0.0.1", client_port)).await.unwrap();
                    let (proxy_side, _) = listener.accept().await.unwrap();
                    let (_proxy_read, proxy_write) = proxy_side.into_split();
                    let (client_read, _client_write) = client_stream.into_split();
                    let mut client_writer = crate::session::ClientWriter::new(proxy_write);

                    tokio::time::pause();

                    if trigger_pipeline_backpressure {
                        for idx in 0..tier0_outcomes.len() {
                            let id = crate::types::BackendId::from_index(idx);
                            router.mark_backend_pending(id);
                            router.mark_backend_pending(id);
                            router.mark_backend_pending(id);
                        }
                        assert!(
                            router
                                .queue_backpressure_delay_for_article(
                                    &ArticleAvailability::default(),
                                    SuppressedBackends::empty(),
                                )
                                .is_some(),
                            "3 pending items must exceed hard depth 1 + 1"
                        );
                        let r_rel = Arc::clone(&router);
                        let count = tier0_outcomes.len();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                            for idx in 0..count {
                                let id = crate::types::BackendId::from_index(idx);
                                r_rel.complete_command(id);
                                r_rel.complete_command(id);
                                r_rel.complete_command(id);
                            }
                        });
                    }

                    let raw_cmd = format!("BODY <gating-{seed_counter}@example.com>\r\n");
                    let mut request = RequestContext::parse(raw_cmd.as_bytes()).unwrap();
                    let mut backend_connection = None;
                    let mut client_to_backend_bytes = ClientToBackendBytes::zero();
                    let mut backend_to_client_bytes = BackendToClientBytes::zero();
                    let mut transfer_mode = PassthroughTransferMode::Buffered;

                    session
                        .route_and_execute_request(
                            Arc::clone(&router),
                            &mut request,
                            RequestExecutionIo {
                                client_writer: &mut client_writer,
                                backend_connection: &mut backend_connection,
                                client_to_backend_bytes: &mut client_to_backend_bytes,
                                backend_to_client_bytes: &mut backend_to_client_bytes,
                                transfer_mode: &mut transfer_mode,
                            },
                        )
                        .await
                        .unwrap();

                    if let Some(lease) = backend_connection.take() {
                        lease.complete_success();
                    }
                    // Yield so spawned lower-tier prefetch task can run its single probe.
                    for _ in 0..16 {
                        tokio::task::yield_now().await;
                    }
                    drop(client_writer);
                    drop(held_guards);
                    tokio::time::resume();

                    let mut client_reader = BufReader::new(client_read);
                    let mut reply_line = String::new();
                    client_reader.read_line(&mut reply_line).await.unwrap();
                    let reply_status = StatusCode::parse(reply_line.as_bytes()).unwrap();
                    assert!(reply_status.as_u16() >= 200);

                    let msg_id =
                        MessageId::new(format!("<gating-{seed_counter}@example.com>")).unwrap();
                    cache.sync().await;
                    let cached_missing = cache
                        .get(&msg_id)
                        .await
                        .map_or(0usize, |entry| entry.availability().missing_bits());

                    // Check whether any 430 was actually confirmed by tier 0 during this request.
                    let any_confirmed_430 = tier0_outcomes
                        .iter()
                        .enumerate()
                        .any(|(idx, &o)| o == Tier0StepOutcome::Missing430 && (cached_missing & AvailabilitySlot::new(idx).unwrap().bit()) != 0);

                    let total_tier0_stats: usize = tier0_stat_counts
                        .iter()
                        .map(|c| c.load(Ordering::SeqCst))
                        .sum();
                    let t1_stats = tier1_stat_count.load(Ordering::SeqCst);

                    if !any_confirmed_430 {
                        // Without a confirmed 430:
                        // - retry STAT sweep and pre-lookup STAT probes must NEVER fire on tier 0
                        // - lower-tier prefetch fires at most once
                        assert_eq!(
                            total_tier0_stats, 0,
                            "STAT sweep or pre-lookup STAT probe fired without a confirmed 430! (outcomes={:?}, pipeline_bp={}, tier0_stats={:?})",
                            tier0_outcomes,
                            trigger_pipeline_backpressure,
                            tier0_stat_counts.iter().map(|c| c.load(Ordering::SeqCst)).collect::<Vec<_>>()
                        );
                        assert!(
                            t1_stats <= 1,
                            "lower-tier prefetch fired more than once ({t1_stats} times) without a 430"
                        );
                        assert_eq!(
                            tier1_body_count.load(Ordering::SeqCst),
                            0,
                            "backup tier must never receive BODY attempts without confirmed tier-0 430s"
                        );
                    } else {
                        assert!(t1_stats <= 1, "duplicate backup STAT after a miss");
                    }

                    // Fatal / unavailable / PoolExhausted backends never record 430 bits.
                    for (idx, &outcome) in tier0_outcomes.iter().enumerate() {
                        if outcome != Tier0StepOutcome::Missing430 {
                            assert_eq!(
                                cached_missing & AvailabilitySlot::new(idx).unwrap().bit(),
                                0,
                                "non-430 outcome {:?} recorded 430 bit",
                                outcome
                            );
                        }
                    }

                    router.shutdown_pipeline_queues();
                });
            }
        }

        #[derive(Clone, Copy, PartialEq)]
        enum Peer {
            BusySibling,
            RecoveredBackup,
            EarlierMiss,
            EarlierRefusal,
            EarlierTimeout,
        }

        #[tokio::test]
        async fn retry_uses_prefetched_hit_while_another_backup_is_busy() {
            check_prefetched_hit(Peer::BusySibling).await;
        }

        #[tokio::test]
        async fn failed_stat_prefetch_allows_a_fresh_body_without_another_stat() {
            check_prefetched_hit(Peer::RecoveredBackup).await;
        }

        #[tokio::test]
        async fn prefetched_hit_requires_a_confirmed_miss_in_every_earlier_tier() {
            for peer in [
                Peer::EarlierMiss,
                Peer::EarlierRefusal,
                Peer::EarlierTimeout,
            ] {
                check_prefetched_hit(peer).await;
            }
        }

        async fn check_prefetched_hit(peer: Peer) {
            let mut router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            let stats = [0; 3].map(|_| Arc::new(AtomicUsize::new(0)));
            let bodies = [0; 3].map(|_| Arc::new(AtomicUsize::new(0)));
            let mut held = None;
            for idx in 0..3 {
                let hit = idx == 1;
                let refused = idx == 2 && peer == Peer::EarlierRefusal;
                let port = spawn_stat_and_body_server(
                    if hit {
                        Tier0StepOutcome::Hit222
                    } else if refused {
                        Tier0StepOutcome::Refusal451
                    } else {
                        Tier0StepOutcome::Missing430
                    },
                    if hit && peer == Peer::RecoveredBackup {
                        b""
                    } else if hit {
                        b"223 0 <gating@example.com> status\r\n"
                    } else if refused {
                        b"451 Local error\r\n"
                    } else {
                        b"430 Missing\r\n"
                    },
                    stats[idx].clone(),
                    bodies[idx].clone(),
                )
                .await;
                let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .max_connections(if idx == 1 { 2 } else { 1 })
                    .stat_missing(true)
                    .build()
                    .unwrap();
                if idx == 1 {
                    let first = provider.checkout_connection_guard().await.unwrap();
                    let second = provider.checkout_connection_guard().await.unwrap();
                    first.release();
                    second.release();
                }
                if idx == 2 && matches!(peer, Peer::BusySibling | Peer::EarlierTimeout) {
                    held = Some(provider.checkout_connection_guard().await.unwrap());
                }
                router.add_backend_with_slot(
                    ServerName::try_new(format!("b{idx}")).unwrap(),
                    provider,
                    if hit && peer != Peer::BusySibling {
                        2
                    } else {
                        u8::from(idx != 0)
                    },
                    AvailabilitySlot::new(idx).unwrap(),
                );
            }
            let router = Arc::new(router);
            let addr: SocketAddr = "127.0.0.1:9999".parse().unwrap();
            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(3),
            )
            .build();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (proxy, _) = listener.accept().await.unwrap();
            let mut writer = crate::session::ClientWriter::new(proxy.into_split().1);
            let mut request = RequestContext::parse(b"BODY <gating@example.com>\r\n").unwrap();
            let mut lease = None;
            let budget = if peer == Peer::EarlierTimeout {
                Duration::from_millis(250)
            } else {
                Duration::from_secs(5)
            };
            // Keep the busy single-slot backend unavailable until delivery.
            tokio::time::timeout(
                Duration::from_secs(2),
                session.execute_article_retry_loop_with_budget(
                    &router,
                    &mut request,
                    None,
                    &mut RequestExecutionIo {
                        client_writer: &mut writer,
                        backend_connection: &mut lease,
                        client_to_backend_bytes: &mut ClientToBackendBytes::zero(),
                        backend_to_client_bytes: &mut BackendToClientBytes::zero(),
                        transfer_mode: &mut PassthroughTransferMode::Buffered,
                    },
                    ArticleLookupBudget::from_duration(budget),
                ),
            )
            .await
            .expect("eligible fetch stalled")
            .unwrap();
            let mut status = String::new();
            BufReader::new(client).read_line(&mut status).await.unwrap();
            let success = matches!(
                peer,
                Peer::BusySibling | Peer::EarlierMiss | Peer::RecoveredBackup
            );
            assert_eq!(
                StatusCode::parse(status.as_bytes()).unwrap().as_u16(),
                if success { 222 } else { 403 }
            );
            if let Some(conn) = held {
                conn.release();
            }
            assert_eq!(
                router.backend_load(BackendId::from_index(2)).unwrap().get(),
                0,
                "speculative work must not queue behind a busy backup"
            );
            assert_eq!(stats[1].load(Ordering::SeqCst), 1);
            assert_eq!(
                stats[2].load(Ordering::SeqCst),
                0,
                "backup retry must not duplicate a speculative STAT or queue behind a busy pool"
            );
            assert_eq!(bodies[1].load(Ordering::SeqCst), usize::from(success));
            assert_eq!(
                bodies[2].load(Ordering::SeqCst),
                usize::from(matches!(
                    peer,
                    Peer::EarlierMiss | Peer::EarlierRefusal | Peer::RecoveredBackup
                )),
                "client retry attempts should preserve the earlier refusal behavior"
            );
        }

        #[tokio::test]
        async fn blocked_backup_stat_does_not_block_direct_retry_or_use_last_idle_slot() {
            let primary_stats = Arc::new(AtomicUsize::new(0));
            let primary_bodies = Arc::new(AtomicUsize::new(0));
            let primary_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Missing430,
                b"430 No such article\r\n",
                Arc::clone(&primary_stats),
                Arc::clone(&primary_bodies),
            )
            .await;

            let backup_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let backup_port = backup_listener.local_addr().unwrap().port();
            let backup_stats = Arc::new(AtomicUsize::new(0));
            let backup_bodies = Arc::new(AtomicUsize::new(0));
            let server_stats = Arc::clone(&backup_stats);
            let server_bodies = Arc::clone(&backup_bodies);
            tokio::spawn(async move {
                while let Ok((stream, _)) = backup_listener.accept().await {
                    let stats = Arc::clone(&server_stats);
                    let bodies = Arc::clone(&server_bodies);
                    tokio::spawn(async move {
                        let (reader, mut writer) = stream.into_split();
                        let mut reader = BufReader::new(reader);
                        if writer.write_all(b"200 Ready\r\n").await.is_err() {
                            return;
                        }
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            match RequestContext::parse(line.as_bytes()).map(|req| req.kind()) {
                                Some(crate::protocol::RequestKind::Stat) => {
                                    stats.fetch_add(1, Ordering::SeqCst);
                                    std::future::pending::<()>().await;
                                }
                                Some(crate::protocol::RequestKind::Body) => {
                                    bodies.fetch_add(1, Ordering::SeqCst);
                                    let response = crate::session::build_test_multiline_response(
                                        "222 0 <gating@example.com> body follows\r\n",
                                        7,
                                    );
                                    let _ = writer.write_all(&response).await;
                                }
                                Some(crate::protocol::RequestKind::Quit) => {
                                    let _ = writer.write_all(b"205 Bye\r\n").await;
                                    break;
                                }
                                _ => {
                                    let _ = writer.write_all(b"200 OK\r\n").await;
                                }
                            }
                            line.clear();
                        }
                    });
                }
            });

            let backup = DeadpoolConnectionProvider::builder("127.0.0.1", backup_port)
                .max_connections(2)
                .stat_missing(true)
                .build()
                .unwrap();
            let first = backup.checkout_connection_guard().await.unwrap();
            let second = backup.checkout_connection_guard().await.unwrap();
            first.release();
            second.release();

            let mut router = BackendSelector::new();
            router.add_backend_with_slot(
                ServerName::try_new("primary".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", primary_port)
                    .max_connections(1)
                    .stat_missing(true)
                    .build()
                    .unwrap(),
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("backup".to_string()).unwrap(),
                backup,
                1,
                AvailabilitySlot::new(1).unwrap(),
            );
            let router = Arc::new(router);
            let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
            let session = ClientSession::builder(
                ClientAddress::from("127.0.0.1:9999".parse::<SocketAddr>().unwrap()),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(2),
            )
            .with_cache(Arc::clone(&cache))
            .build();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (proxy, _) = listener.accept().await.unwrap();
            let mut writer = crate::session::ClientWriter::new(proxy.into_split().1);
            let mut request = RequestContext::parse(b"BODY <gating@example.com>\r\n").unwrap();
            session
                .execute_article_retry_loop_with_budget(
                    &router,
                    &mut request,
                    None,
                    &mut RequestExecutionIo {
                        client_writer: &mut writer,
                        backend_connection: &mut None,
                        client_to_backend_bytes: &mut ClientToBackendBytes::zero(),
                        backend_to_client_bytes: &mut BackendToClientBytes::zero(),
                        transfer_mode: &mut PassthroughTransferMode::Buffered,
                    },
                    ArticleLookupBudget::from_duration(Duration::from_secs(3)),
                )
                .await
                .unwrap();

            let mut status = String::new();
            BufReader::new(client).read_line(&mut status).await.unwrap();
            assert_eq!(StatusCode::parse(status.as_bytes()).unwrap().as_u16(), 222);
            assert_eq!(primary_stats.load(Ordering::SeqCst), 0);
            assert_eq!(primary_bodies.load(Ordering::SeqCst), 1);
            assert_eq!(backup_stats.load(Ordering::SeqCst), 1);
            assert_eq!(backup_bodies.load(Ordering::SeqCst), 1);
            let cached = cache
                .get(&MessageId::new("<gating@example.com>".to_string()).unwrap())
                .await;
            assert!(!cached.is_some_and(|entry| {
                entry
                    .availability()
                    .is_missing_slot(AvailabilitySlot::new(1).unwrap())
            }));
        }

        #[tokio::test]
        async fn stat_sweep_exhaustion_returns_430_and_zero_attempt_loop_records_user_command() {
            let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
            let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();

            let p0_stat = Arc::new(AtomicUsize::new(0));
            let p0_body = Arc::new(AtomicUsize::new(0));
            let p1_stat = Arc::new(AtomicUsize::new(0));
            let p1_body = Arc::new(AtomicUsize::new(0));
            let p2_stat = Arc::new(AtomicUsize::new(0));
            let p2_body = Arc::new(AtomicUsize::new(0));

            let port0 = spawn_stat_and_body_server(
                Tier0StepOutcome::Missing430,
                b"430 No such article\r\n",
                Arc::clone(&p0_stat),
                Arc::clone(&p0_body),
            )
            .await;
            let port1 = spawn_stat_and_body_server(
                Tier0StepOutcome::Missing430,
                b"430 No such article\r\n",
                Arc::clone(&p1_stat),
                Arc::clone(&p1_body),
            )
            .await;
            let port2 = spawn_stat_and_body_server(
                Tier0StepOutcome::Missing430,
                b"430 No such article\r\n",
                Arc::clone(&p2_stat),
                Arc::clone(&p2_body),
            )
            .await;

            let mut router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            for (idx, port) in [port0, port1, port2].into_iter().enumerate() {
                let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .max_connections(1)
                    .stat_missing(true)
                    .build()
                    .unwrap();
                router.add_backend_with_slot(
                    ServerName::try_new(format!("b{idx}")).unwrap(),
                    provider,
                    u8::from(idx == 2),
                    AvailabilitySlot::new(idx).unwrap(),
                );
            }
            let router = Arc::new(router);

            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(3),
            )
            .with_cache(Arc::clone(&cache))
            .build();

            let msg_text = "<sweep-exhaust-430@example.com>";
            let msg_id = MessageId::new(msg_text.to_string()).unwrap();
            cache
                .record_availability_missing(msg_id.clone(), AvailabilitySlot::new(0).unwrap())
                .await;
            cache.sync().await;

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_port = listener.local_addr().unwrap().port();
            let client_stream = TcpStream::connect(("127.0.0.1", client_port))
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_proxy_read, proxy_write) = proxy_side.into_split();
            let (client_read, _client_write) = client_stream.into_split();
            let mut client_writer = crate::session::ClientWriter::new(proxy_write);

            let raw_cmd = format!("BODY {msg_text}\r\n");
            let mut request = RequestContext::parse(raw_cmd.as_bytes()).unwrap();
            let mut backend_connection = None;
            let mut client_to_backend_bytes = ClientToBackendBytes::zero();
            let mut backend_to_client_bytes = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            // Partial cached 430 enters parallel_retry_stat_sweep with zero direct attempts:
            // sweep exhausts remaining backends and returns 430 (not 403), recording 1 user command.
            session
                .route_and_execute_request(
                    Arc::clone(&router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut client_to_backend_bytes,
                        backend_to_client_bytes: &mut backend_to_client_bytes,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();

            assert_eq!(session.user_metrics().total_commands(), 1);
            assert_eq!(p1_stat.load(Ordering::SeqCst), 1);
            assert_eq!(p1_body.load(Ordering::SeqCst), 0);

            // Second call enters execute_article_retry_loop with all backends already exhausted:
            // must also return 430 and increment user_stats.total_commands to 2.
            let mut request2 = RequestContext::parse(raw_cmd.as_bytes()).unwrap();
            session
                .execute_article_retry_loop(
                    &router,
                    &mut request2,
                    Some(ArticleAvailability::from_missing_bits(0b111)),
                    &mut RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut client_to_backend_bytes,
                        backend_to_client_bytes: &mut backend_to_client_bytes,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();
            assert_eq!(session.user_metrics().total_commands(), 2);

            drop(client_writer);
            let mut client_reader = BufReader::new(client_read);
            let mut line1 = String::new();
            let mut line2 = String::new();
            client_reader.read_line(&mut line1).await.unwrap();
            client_reader.read_line(&mut line2).await.unwrap();
            assert_eq!(StatusCode::parse(line1.as_bytes()).unwrap().as_u16(), 430);
            assert_eq!(StatusCode::parse(line2.as_bytes()).unwrap().as_u16(), 430);
        }

        #[tokio::test]
        async fn dirty_stat_probe_and_pipeline_session_fatal_retire_connections_cleanly() {
            let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
            let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();

            // 1. Pre-lookup STAT miss probe on a backend sending Dirty430 must retire the dirty
            //    connection while preserving the authoritative 430 missing bit.
            let backup_stat = Arc::new(AtomicUsize::new(0));
            let backup_body = Arc::new(AtomicUsize::new(0));

            let dirty_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dirty_port = dirty_listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((stream, _)) = dirty_listener.accept().await {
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
                                Some(
                                    crate::protocol::RequestKind::Article
                                    | crate::protocol::RequestKind::Body
                                    | crate::protocol::RequestKind::Head
                                    | crate::protocol::RequestKind::Stat,
                                ) => {
                                    let _ = w
                                        .write_all(b"430 No such article\r\n223 0 <extra@example.com> status\r\n")
                                        .await;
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
            let backup_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Hit222,
                b"223 0 <x@example.com> status\r\n",
                Arc::clone(&backup_stat),
                Arc::clone(&backup_body),
            )
            .await;

            let dirty_provider = DeadpoolConnectionProvider::builder("127.0.0.1", dirty_port)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();
            let backup_provider = DeadpoolConnectionProvider::builder("127.0.0.1", backup_port)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();

            let mut router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            router.add_backend_with_slot(
                ServerName::try_new("t0-dirty".to_string()).unwrap(),
                dirty_provider.clone(),
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("t1-backup".to_string()).unwrap(),
                backup_provider,
                1,
                AvailabilitySlot::new(1).unwrap(),
            );
            let router = Arc::new(router);

            let msg_text = "<dirty-stat@example.com>";
            let msg_id = MessageId::new(msg_text.to_string()).unwrap();
            cache
                .record_availability_missing(msg_id.clone(), AvailabilitySlot::new(1).unwrap())
                .await;
            cache.sync().await;

            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(2),
            )
            .with_cache(Arc::clone(&cache))
            .build();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_port = listener.local_addr().unwrap().port();
            let client_stream = TcpStream::connect(("127.0.0.1", client_port))
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_proxy_read, proxy_write) = proxy_side.into_split();
            let (client_read, _client_write) = client_stream.into_split();
            let mut client_writer = crate::session::ClientWriter::new(proxy_write);

            let raw_cmd = format!("BODY {msg_text}\r\n");
            let mut request = RequestContext::parse(raw_cmd.as_bytes()).unwrap();
            let mut backend_connection = None;
            let mut client_to_backend_bytes = ClientToBackendBytes::zero();
            let mut backend_to_client_bytes = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            session
                .route_and_execute_request(
                    Arc::clone(&router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut client_to_backend_bytes,
                        backend_to_client_bytes: &mut backend_to_client_bytes,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();

            assert_eq!(dirty_provider.status_counts().size, 0);
            cache.sync().await;
            let cached_missing = cache
                .get(&msg_id)
                .await
                .map_or(0usize, |entry| entry.availability().missing_bits());
            assert_ne!(
                cached_missing & AvailabilitySlot::new(0).unwrap().bit(),
                0,
                "dirty STAT probe 430 must preserve authoritative missing bit"
            );

            drop(client_writer);
            let mut client_reader = BufReader::new(client_read);
            let mut line = String::new();
            client_reader.read_line(&mut line).await.unwrap();
            assert_eq!(StatusCode::parse(line.as_bytes()).unwrap().as_u16(), 430);

            // 2. Cross-client pipeline path receiving 480 must retire the backend connection.
            let fatal_stat = Arc::new(AtomicUsize::new(0));
            let fatal_body = Arc::new(AtomicUsize::new(0));
            let fatal_port = spawn_stat_and_body_server(
                Tier0StepOutcome::SessionFatal480,
                b"223 0 <x@example.com> status\r\n",
                Arc::clone(&fatal_stat),
                Arc::clone(&fatal_body),
            )
            .await;
            let fatal_provider = DeadpoolConnectionProvider::builder("127.0.0.1", fatal_port)
                .max_connections(1)
                .build()
                .unwrap();
            let queue = Arc::new(crate::router::backend_queue::BackendQueue::new(1, 2, 8));
            let mut p_router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            p_router.add_backend_with_slot_and_queue(
                ServerName::try_new("p-fatal".to_string()).unwrap(),
                fatal_provider.clone(),
                0,
                AvailabilitySlot::new(0).unwrap(),
                Some(queue),
            );
            let p_router = Arc::new(p_router);

            let p_session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(1),
            )
            .with_cache(Arc::clone(&cache))
            .with_active_clients(Arc::new(AtomicUsize::new(4)))
            .build();

            let p_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let p_port = p_listener.local_addr().unwrap().port();
            let p_client = TcpStream::connect(("127.0.0.1", p_port)).await.unwrap();
            let (p_proxy, _) = p_listener.accept().await.unwrap();
            let (_pr, pw) = p_proxy.into_split();
            let (_cr, _cw) = p_client.into_split();
            let mut p_writer = crate::session::ClientWriter::new(pw);
            let mut p_req = RequestContext::parse(b"BODY <fatal-pipe@example.com>\r\n").unwrap();
            let mut p_conn = None;
            let mut p_c2b = ClientToBackendBytes::zero();
            let mut p_b2c = BackendToClientBytes::zero();
            let mut p_mode = PassthroughTransferMode::Buffered;

            p_session
                .route_and_execute_request(
                    Arc::clone(&p_router),
                    &mut p_req,
                    RequestExecutionIo {
                        client_writer: &mut p_writer,
                        backend_connection: &mut p_conn,
                        client_to_backend_bytes: &mut p_c2b,
                        backend_to_client_bytes: &mut p_b2c,
                        transfer_mode: &mut p_mode,
                    },
                )
                .await
                .unwrap();

            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                fatal_provider.status_counts().size,
                0,
                "pipeline 480 must retire the session-fatal connection instead of returning it to the pool"
            );
            p_router.shutdown_pipeline_queues();
        }

        #[tokio::test]
        async fn article_retry_budget_bounds_wait_for_tier_slot_and_recovers_when_freed() {
            let tier0_stat = Arc::new(AtomicUsize::new(0));
            let tier0_body = Arc::new(AtomicUsize::new(0));
            let tier0_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Hit222,
                b"223 0 <budget@example.com> status\r\n",
                Arc::clone(&tier0_stat),
                Arc::clone(&tier0_body),
            )
            .await;
            let tier1_stat = Arc::new(AtomicUsize::new(0));
            let tier1_body = Arc::new(AtomicUsize::new(0));
            let tier1_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Hit222,
                b"223 0 <budget@example.com> status\r\n",
                Arc::clone(&tier1_stat),
                Arc::clone(&tier1_body),
            )
            .await;

            let tier0_provider = DeadpoolConnectionProvider::builder("127.0.0.1", tier0_port)
                .max_connections(1)
                .build()
                .unwrap();
            let tier0_peer_provider = DeadpoolConnectionProvider::builder("127.0.0.1", tier0_port)
                .max_connections(1)
                .build()
                .unwrap();
            let tier1_provider = DeadpoolConnectionProvider::builder("127.0.0.1", tier1_port)
                .max_connections(1)
                .build()
                .unwrap();

            // Pre-open both tier-0 connections before pausing virtual time so
            // TCP setup does not race with paused-time auto-advance.
            let held_conn = tier0_provider.checkout_connection_guard().await.unwrap();
            let held_peer_conn = tier0_peer_provider
                .checkout_connection_guard()
                .await
                .unwrap();

            // WaitForTierSlot applies to multi-backend least-loaded tiers when every
            // eligible backend in the tier already has pending >= max_connections.
            let mut router = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
            router.add_backend_with_slot(
                ServerName::try_new("tier0-a".to_string()).unwrap(),
                tier0_provider.clone(),
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("tier0-b".to_string()).unwrap(),
                tier0_peer_provider,
                0,
                AvailabilitySlot::new(1).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("tier1".to_string()).unwrap(),
                tier1_provider,
                1,
                AvailabilitySlot::new(2).unwrap(),
            );
            let router = Arc::new(router);
            // Hold pending command guards on both tier-0 peers so route_article_or_wait returns WaitForTierSlot.
            let held_pending = BackendSelector::guard_for_manual_backend(
                Arc::clone(&router),
                BackendId::from_index(0),
            );
            let _held_peer_pending = BackendSelector::guard_for_manual_backend(
                Arc::clone(&router),
                BackendId::from_index(1),
            );
            let avail_check = ArticleAvailability::new();
            assert!(
                matches!(
                    router.route_article_or_wait(
                        &crate::router::RouteRequest::new(crate::types::ClientId::new())
                            .with_availability(&avail_check)
                    ),
                    Ok(crate::router::ArticleDispatchDecision::WaitForTierSlot)
                ),
                "multi-backend saturated least-loaded tier 0 must enter WaitForTierSlot"
            );

            let cache = Arc::new(UnifiedCache::availability(std::time::Duration::from_secs(
                60,
            )));
            let addr: SocketAddr = "127.0.0.1:19400".parse().unwrap();
            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(3),
            )
            .with_cache(Arc::clone(&cache))
            .build();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let (proxy_stream, _) = listener.accept().await.unwrap();
            let (_pr, pw) = proxy_stream.into_split();
            let (cr, _cw) = client.into_split();
            let mut client_writer = crate::session::ClientWriter::new(pw);
            let mut request = RequestContext::parse(b"BODY <budget-wait@example.com>\r\n").unwrap();
            let mut backend_connection = None;
            let mut c2b = ClientToBackendBytes::zero();
            let mut b2c = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            tokio::time::pause();

            let budget_duration = std::time::Duration::from_secs(3);
            let started = tokio::time::Instant::now();
            session
                .execute_article_retry_loop_with_budget(
                    &router,
                    &mut request,
                    None,
                    &mut RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut c2b,
                        backend_to_client_bytes: &mut b2c,
                        transfer_mode: &mut transfer_mode,
                    },
                    ArticleLookupBudget::from_duration(budget_duration),
                )
                .await
                .unwrap();
            let elapsed = started.elapsed();

            assert!(
                elapsed >= budget_duration
                    && elapsed < budget_duration + std::time::Duration::from_secs(1),
                "WaitForTierSlot must stop at the shared lookup budget, elapsed={elapsed:?}"
            );
            assert_eq!(
                tier1_body.load(Ordering::SeqCst),
                0,
                "strict tier ordering must not touch tier 1 when tier 0 is saturated"
            );
            let msg_id = MessageId::new("<budget-wait@example.com>".to_string()).unwrap();
            assert!(
                cache.get(&msg_id).await.is_none(),
                "budget expiry must never record a synthetic 430 miss"
            );

            drop(client_writer);
            let mut reader = BufReader::new(cr);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(
                StatusCode::parse(line.as_bytes()).unwrap().as_u16(),
                403,
                "budget expiry with unconfirmed providers must return 403, got: {line}"
            );

            // Now verify releasing the held slot lets a subsequent lookup succeed within budget.
            tokio::time::resume();
            let client2 = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let (proxy_stream2, _) = listener.accept().await.unwrap();
            let (_pr2, pw2) = proxy_stream2.into_split();
            let (cr2, _cw2) = client2.into_split();
            let mut client_writer2 = crate::session::ClientWriter::new(pw2);
            let mut request2 =
                RequestContext::parse(b"BODY <budget-wait@example.com>\r\n").unwrap();
            let mut backend_connection2 = None;
            let mut c2b2 = ClientToBackendBytes::zero();
            let mut b2c2 = BackendToClientBytes::zero();
            let mut transfer_mode2 = PassthroughTransferMode::Buffered;

            let releaser = tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                held_conn.release();
                held_pending.complete();
            });

            session
                .execute_article_retry_loop_with_budget(
                    &router,
                    &mut request2,
                    None,
                    &mut RequestExecutionIo {
                        client_writer: &mut client_writer2,
                        backend_connection: &mut backend_connection2,
                        client_to_backend_bytes: &mut c2b2,
                        backend_to_client_bytes: &mut b2c2,
                        transfer_mode: &mut transfer_mode2,
                    },
                    ArticleLookupBudget::from_duration(std::time::Duration::from_secs(5)),
                )
                .await
                .unwrap();
            releaser.await.unwrap();
            if let Some(lease) = backend_connection2.take() {
                lease.connection.complete_success();
            }

            drop(client_writer2);
            let mut reader2 = BufReader::new(cr2);
            let mut line2 = String::new();
            reader2.read_line(&mut line2).await.unwrap();
            assert_eq!(
                StatusCode::parse(line2.as_bytes()).unwrap().as_u16(),
                222,
                "lookup should succeed once tier 0 slot frees before budget expires, got: {line2}"
            );
            held_peer_conn.release();
        }

        #[tokio::test]
        async fn article_retry_budget_bounds_repeated_pipeline_backpressure_delay() {
            assert_pipeline_wait_budget(PipelineAdmission::Backpressure).await;
        }

        #[tokio::test]
        async fn queued_lookup_reclaims_writer_when_worker_stays_busy() {
            assert_pipeline_wait_budget(PipelineAdmission::Queued).await;
        }

        enum PipelineAdmission {
            Backpressure,
            Queued,
        }

        async fn assert_pipeline_wait_budget(admission: PipelineAdmission) {
            let backend_stat = Arc::new(AtomicUsize::new(0));
            let backend_body = Arc::new(AtomicUsize::new(0));
            let backend_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Hit222,
                b"223 0 <bp@example.com> status\r\n",
                Arc::clone(&backend_stat),
                Arc::clone(&backend_body),
            )
            .await;

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", backend_port)
                .max_connections(1)
                .build()
                .unwrap();
            let queue = Arc::new(crate::router::backend_queue::BackendQueue::new(1, 1, 8));
            let mut router = BackendSelector::new();
            router.add_backend_with_slot_and_queue(
                ServerName::try_new("bp-backend".to_string()).unwrap(),
                provider,
                0,
                AvailabilitySlot::new(0).unwrap(),
                Some(Arc::clone(&queue)),
            );
            let router = Arc::new(router);
            // Hold pending guards above pipeline_window + hard_limit (1 + 1 = 2)
            // so route_article_or_delay returns BackpressureDelay on every iteration.
            let guard_count = match admission {
                PipelineAdmission::Backpressure => 4,
                PipelineAdmission::Queued => 0,
            };
            let _busy = match admission {
                PipelineAdmission::Backpressure => None,
                PipelineAdmission::Queued => Some(queue.enter_busy()),
            };
            let _held_guards: Vec<_> = (0..guard_count)
                .map(|_| {
                    BackendSelector::guard_for_manual_backend(
                        Arc::clone(&router),
                        BackendId::from_index(0),
                    )
                })
                .collect();

            let cache = Arc::new(UnifiedCache::availability(std::time::Duration::from_secs(
                60,
            )));
            let addr: SocketAddr = "127.0.0.1:19401".parse().unwrap();
            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(1),
            )
            .with_cache(Arc::clone(&cache))
            .with_active_clients(Arc::new(AtomicUsize::new(8)))
            .build();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let (proxy_stream, _) = listener.accept().await.unwrap();
            let (_pr, pw) = proxy_stream.into_split();
            let (cr, _cw) = client.into_split();
            let mut client_writer = crate::session::ClientWriter::new(pw);
            let mut request = RequestContext::parse(b"BODY <bp@example.com>\r\n").unwrap();
            let mut backend_connection = None;
            let mut c2b = ClientToBackendBytes::zero();
            let mut b2c = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            tokio::time::pause();

            let budget_duration = std::time::Duration::from_secs(2);
            let started = tokio::time::Instant::now();
            session
                .execute_article_retry_loop_with_budget(
                    &router,
                    &mut request,
                    None,
                    &mut RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut c2b,
                        backend_to_client_bytes: &mut b2c,
                        transfer_mode: &mut transfer_mode,
                    },
                    ArticleLookupBudget::from_duration(budget_duration),
                )
                .await
                .unwrap();
            let elapsed = started.elapsed();

            assert!(
                elapsed >= budget_duration
                    && elapsed < budget_duration + std::time::Duration::from_secs(1),
                "pipeline wait must settle at lookup budget, elapsed={elapsed:?}"
            );

            drop(client_writer);
            let mut reader = BufReader::new(cr);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(
                StatusCode::parse(line.as_bytes()).unwrap().as_u16(),
                403,
                "pipeline budget expiry must return 403, got: {line}"
            );
            if let PipelineAdmission::Queued = admission {
                let mut expired = queue.try_pop().expect("request waited behind busy worker");
                assert!(!expired.is_client_waiting());
                assert!(!expired.claim_writer(), "worker must not send a late reply");
                assert_eq!(request.message_id(), Some("<bp@example.com>"));
            }
            router.shutdown_pipeline_queues();
        }

        #[tokio::test]
        async fn checkout_with_wait_deadline_bounds_stateful_loan_and_cleans_waiters() {
            let backend_stat = Arc::new(AtomicUsize::new(0));
            let backend_body = Arc::new(AtomicUsize::new(0));
            let backend_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Hit222,
                b"223 0 <loan@example.com> status\r\n",
                Arc::clone(&backend_stat),
                Arc::clone(&backend_body),
            )
            .await;

            let provider = DeadpoolConnectionProvider::builder("127.0.0.1", backend_port)
                .max_connections(1)
                .build()
                .unwrap();
            let held = provider.checkout_connection_guard().await.unwrap();
            let request = RequestContext::parse(b"ARTICLE <loan@example.com>\r\n").unwrap();

            tokio::time::pause();
            let wait = std::time::Duration::from_millis(500);
            let started = tokio::time::Instant::now();
            let err = provider
                .checkout_connection_guard_for_request_with_wait_deadline(
                    &request,
                    Some(started + wait),
                )
                .await
                .err()
                .expect("saturated pool must respect bounded wait deadline");
            let elapsed = started.elapsed();

            assert!(
                matches!(
                    err,
                    crate::connection_error::ConnectionError::PoolExhausted { .. }
                ),
                "expected PoolExhausted, got {err:?}"
            );
            assert!(
                elapsed >= wait && elapsed < wait + std::time::Duration::from_millis(200),
                "checkout wait should expire at outer deadline ({wait:?}), elapsed={elapsed:?}"
            );
            assert!(
                !provider.has_checkout_waiters(),
                "checkout waiter count must return to zero after deadline expiry"
            );
            assert!(
                !provider.has_waiting_stateful_borrowers(),
                "stateful borrower waiter count must return to zero after deadline expiry"
            );
            held.release();
        }

        #[tokio::test]
        async fn saturated_tier0_peer_fails_over_to_healthy_peer_within_lookup_budget() {
            let busy_stat = Arc::new(AtomicUsize::new(0));
            let busy_body = Arc::new(AtomicUsize::new(0));
            let busy_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Hit222,
                b"223 0 <failover@example.com> status\r\n",
                Arc::clone(&busy_stat),
                Arc::clone(&busy_body),
            )
            .await;

            let healthy_stat = Arc::new(AtomicUsize::new(0));
            let healthy_body = Arc::new(AtomicUsize::new(0));
            let healthy_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Hit222,
                b"223 0 <failover@example.com> status\r\n",
                Arc::clone(&healthy_stat),
                Arc::clone(&healthy_body),
            )
            .await;

            let busy_provider = DeadpoolConnectionProvider::builder("127.0.0.1", busy_port)
                .max_connections(1)
                .build()
                .unwrap();
            let healthy_provider = DeadpoolConnectionProvider::builder("127.0.0.1", healthy_port)
                .max_connections(1)
                .build()
                .unwrap();

            // Hold the only slot on busy_provider and warm healthy_provider before pausing time.
            let held_busy = busy_provider.checkout_connection_guard().await.unwrap();
            healthy_provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .release();

            let mut router = BackendSelector::new();
            router.add_backend(
                ServerName::try_new("busy-tier0".to_string()).unwrap(),
                busy_provider.clone(),
                0,
            );
            router.add_backend(
                ServerName::try_new("healthy-tier0".to_string()).unwrap(),
                healthy_provider.clone(),
                0,
            );
            let router = Arc::new(router);
            let cache = Arc::new(UnifiedCache::availability(Duration::from_secs(60)));
            let addr: SocketAddr = "127.0.0.1:19402".parse().unwrap();
            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(4),
            )
            .with_cache(Arc::clone(&cache))
            .build();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_port = listener.local_addr().unwrap().port();
            let client_stream = TcpStream::connect(("127.0.0.1", client_port))
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_proxy_read, proxy_write) = proxy_side.into_split();
            let (client_read, _client_write) = client_stream.into_split();
            let mut client_writer = crate::session::ClientWriter::new(proxy_write);

            let mut request = RequestContext::parse(b"BODY <failover@example.com>\r\n").unwrap();
            let mut backend_connection = None;
            let mut client_to_backend_bytes = ClientToBackendBytes::zero();
            let mut backend_to_client_bytes = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            tokio::time::pause();
            let started = tokio::time::Instant::now();
            let result = {
                let route = session.route_and_execute_request(
                    Arc::clone(&router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut client_to_backend_bytes,
                        backend_to_client_bytes: &mut backend_to_client_bytes,
                        transfer_mode: &mut transfer_mode,
                    },
                );
                let mut tick = tokio::time::interval(Duration::from_millis(5));
                tokio::pin!(route);
                loop {
                    tokio::select! {
                        res = &mut route => break res,
                        _ = tick.tick() => {}
                    }
                }
            };
            let elapsed = started.elapsed();
            tokio::time::resume();

            result.expect("lookup should fail over to healthy peer");
            if let Some(lease) = backend_connection.take() {
                lease.complete_success();
            }
            drop(client_writer);

            let mut client_reader = BufReader::new(client_read);
            let mut status_line = String::new();
            client_reader.read_line(&mut status_line).await.unwrap();
            assert_eq!(
                StatusCode::parse(status_line.as_bytes()).map(|code| code.as_u16()),
                Some(222),
                "healthy peer should serve 222 body, got: {status_line}"
            );
            assert!(
                elapsed < crate::constants::timeout::CONNECTION,
                "saturated peer checkout must fail over well under CONNECTION ({:?}), elapsed={elapsed:?}",
                crate::constants::timeout::CONNECTION
            );
            assert_eq!(healthy_body.load(Ordering::SeqCst), 1);
            assert_eq!(busy_body.load(Ordering::SeqCst), 0);
            assert!(!busy_provider.has_checkout_waiters());
            assert!(!busy_provider.has_waiting_stateful_borrowers());
            assert_eq!(
                router.backend_load(BackendId::from_index(0)).unwrap().get(),
                0
            );
            assert_eq!(
                router.backend_load(BackendId::from_index(1)).unwrap().get(),
                0
            );

            held_busy.release();
        }

        #[tokio::test]
        async fn saturated_backup_stat_sweep_leaves_backup_eligible_and_usable_after_slot_frees() {
            let tier0_stat = Arc::new(AtomicUsize::new(0));
            let tier0_body = Arc::new(AtomicUsize::new(0));
            let tier0_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Missing430,
                b"430 no such article\r\n",
                Arc::clone(&tier0_stat),
                Arc::clone(&tier0_body),
            )
            .await;

            let backup_stat = Arc::new(AtomicUsize::new(0));
            let backup_body = Arc::new(AtomicUsize::new(0));
            let backup_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Hit222,
                b"223 0 <busy-backup@example.com> status\r\n",
                Arc::clone(&backup_stat),
                Arc::clone(&backup_body),
            )
            .await;

            let tier2_stat = Arc::new(AtomicUsize::new(0));
            let tier2_body = Arc::new(AtomicUsize::new(0));
            let tier2_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Hit222,
                b"223 0 <busy-backup@example.com> status\r\n",
                Arc::clone(&tier2_stat),
                Arc::clone(&tier2_body),
            )
            .await;

            // Closed port to prove setup refusal is NOT conflated with PoolExhausted.
            let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let closed_port = closed_listener.local_addr().unwrap().port();
            drop(closed_listener);

            let tier0_provider = DeadpoolConnectionProvider::builder("127.0.0.1", tier0_port)
                .max_connections(1)
                .build()
                .unwrap();
            let backup_provider = DeadpoolConnectionProvider::builder("127.0.0.1", backup_port)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();
            let refused_provider = DeadpoolConnectionProvider::builder("127.0.0.1", closed_port)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();
            let tier2_provider = DeadpoolConnectionProvider::builder("127.0.0.1", tier2_port)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();

            // Saturate tier1 backup before pausing time.
            let held_backup = backup_provider.checkout_connection_guard().await.unwrap();

            let mut router = BackendSelector::new();
            router.add_backend(
                ServerName::try_new("tier0".to_string()).unwrap(),
                tier0_provider,
                0,
            );
            router.add_backend(
                ServerName::try_new("tier1-busy".to_string()).unwrap(),
                backup_provider.clone(),
                1,
            );
            router.add_backend(
                ServerName::try_new("tier1-refused".to_string()).unwrap(),
                refused_provider,
                1,
            );
            router.add_backend(
                ServerName::try_new("tier2".to_string()).unwrap(),
                tier2_provider,
                2,
            );
            let router = Arc::new(router);
            let cache = Arc::new(UnifiedCache::availability(Duration::from_secs(60)));
            let addr: SocketAddr = "127.0.0.1:19402".parse().unwrap();
            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(4),
            )
            .with_cache(Arc::clone(&cache))
            .build();

            let mut request = RequestContext::parse(b"BODY <busy-backup@example.com>\r\n").unwrap();
            let mut availability = ArticleAvailability::new();
            availability.record_missing_slot(AvailabilitySlot::new(0).unwrap());
            let mut unavailable_backends = SuppressedBackends::empty();
            let mut client_to_backend_bytes = ClientToBackendBytes::zero();
            let mut backend_connection = None;

            // Phase 1: STAT sweep hits saturated backup -> bounded at PROBE_POOL_WAIT, inconclusive.
            // Refused backup fails setup -> suppressed (not conflated with PoolExhausted).
            tokio::time::pause();
            let started = tokio::time::Instant::now();
            let mut state = ArticleAttemptState {
                availability: &mut availability,
                client_to_backend_bytes: &mut client_to_backend_bytes,
                backend_connection: &mut backend_connection,
                unavailable_backends: &mut unavailable_backends,
                lookup_budget: Some(ArticleLookupBudget::start()),
            };
            session
                .drain_retry_stat_sweep(&router, &request, &mut state)
                .await
                .unwrap();
            let sweep_elapsed = started.elapsed();
            tokio::time::resume();

            let busy_id = BackendId::from_index(1);
            let refused_id = BackendId::from_index(2);
            let busy_slot = AvailabilitySlot::new(1).unwrap();
            assert!(
                sweep_elapsed >= crate::constants::timeout::PROBE_POOL_WAIT
                    && sweep_elapsed
                        < crate::constants::timeout::PROBE_POOL_WAIT + Duration::from_secs(1),
                "busy backup STAT probe must be bounded at PROBE_POOL_WAIT ({:?}), elapsed={sweep_elapsed:?}",
                crate::constants::timeout::PROBE_POOL_WAIT
            );
            assert!(
                !unavailable_backends.contains(busy_id),
                "PoolExhausted STAT probe must leave busy backup eligible"
            );
            assert!(
                unavailable_backends.contains(refused_id),
                "setup failure must remain suppressed and distinct from PoolExhausted"
            );
            assert!(
                !availability.is_missing_slot(busy_slot),
                "PoolExhausted STAT probe must not record a 430 bit"
            );
            assert_eq!(router.backend_load(busy_id).unwrap().get(), 0);
            assert_eq!(router.backend_load(refused_id).unwrap().get(), 0);
            assert!(!backup_provider.has_checkout_waiters());

            // Phase 2: Free the backup slot and prove a normal eligible lookup uses tier1-busy (not tier2).
            held_backup.release();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_port = listener.local_addr().unwrap().port();
            let client_stream = TcpStream::connect(("127.0.0.1", client_port))
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_proxy_read, proxy_write) = proxy_side.into_split();
            let (client_read, _client_write) = client_stream.into_split();
            let mut client_writer = crate::session::ClientWriter::new(proxy_write);
            let mut backend_to_client_bytes = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            session
                .execute_article_retry_loop_with_suppressed(
                    &router,
                    &mut request,
                    Some(availability),
                    unavailable_backends,
                    &mut RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut client_to_backend_bytes,
                        backend_to_client_bytes: &mut backend_to_client_bytes,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .expect("normal lookup should succeed on freed backup");
            if let Some(lease) = backend_connection.take() {
                lease.complete_success();
            }
            drop(client_writer);

            let mut client_reader = BufReader::new(client_read);
            let mut status_line = String::new();
            client_reader.read_line(&mut status_line).await.unwrap();
            assert_eq!(
                StatusCode::parse(status_line.as_bytes()).map(|code| code.as_u16()),
                Some(222),
                "freed tier1 backup should serve the article, got: {status_line}"
            );
            assert_eq!(backup_body.load(Ordering::SeqCst), 1);
            assert_eq!(
                tier2_body.load(Ordering::SeqCst),
                0,
                "tier 2 must not be unlocked when tier 1 backup only hit PoolExhausted"
            );
            assert_eq!(router.backend_load(busy_id).unwrap().get(), 0);
        }

        #[tokio::test]
        async fn silent_backend_article_lookup_settles_at_article_deadline_without_fresh_retry() {
            assert_silent_lookup_deadline(None, None).await;
        }

        #[tokio::test]
        async fn silent_pipeline_backend_respects_original_lookup_deadline() {
            let queue = Arc::new(crate::router::backend_queue::BackendQueue::new(2, 4, 8));
            assert_silent_lookup_deadline(Some(queue), None).await;
        }

        #[tokio::test]
        async fn configured_article_lookup_timeout_extends_direct_lookup_past_default() {
            assert_silent_lookup_deadline(None, Some(Duration::from_secs(25))).await;
        }

        #[tokio::test]
        async fn configured_article_lookup_timeout_extends_pipeline_lookup_past_default() {
            let queue = Arc::new(crate::router::backend_queue::BackendQueue::new(2, 4, 8));
            assert_silent_lookup_deadline(Some(queue), Some(Duration::from_secs(25))).await;
        }

        async fn assert_silent_lookup_deadline(
            queue: Option<Arc<crate::router::backend_queue::BackendQueue>>,
            configured_timeout: Option<Duration>,
        ) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let body_attempts = Arc::new(AtomicUsize::new(0));
            let attempts_for_server = Arc::clone(&body_attempts);

            let server_task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let attempts = Arc::clone(&attempts_for_server);
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        if w.write_all(b"200 Ready\r\n").await.is_err() {
                            return;
                        }
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            if let Some(req) = RequestContext::parse(line.as_bytes()) {
                                match req.kind() {
                                    crate::protocol::RequestKind::Compress => {
                                        let _ = w.write_all(b"500 Not supported\r\n").await;
                                    }
                                    crate::protocol::RequestKind::Mode => {
                                        let _ = w.write_all(b"200 Posting allowed\r\n").await;
                                    }
                                    crate::protocol::RequestKind::Date => {
                                        let _ = w.write_all(b"111 20261206120000\r\n").await;
                                    }
                                    crate::protocol::RequestKind::Body
                                    | crate::protocol::RequestKind::Article => {
                                        attempts.fetch_add(1, Ordering::SeqCst);
                                        std::future::pending::<()>().await;
                                    }
                                    _ => {}
                                }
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
            // Warm one pooled connection before pausing virtual time so TCP connect
            // does not race with virtual-time auto-advance.
            let warm = provider.checkout_connection_guard().await.unwrap();
            warm.release();

            let mut router = BackendSelector::new();
            router.add_backend_with_slot_and_queue(
                ServerName::try_new("silent-backend".to_string()).unwrap(),
                provider,
                0,
                AvailabilitySlot::new(0).unwrap(),
                queue,
            );
            let router = Arc::new(router);

            let cache = Arc::new(UnifiedCache::availability(Duration::from_secs(60)));
            let addr: SocketAddr = "127.0.0.1:19402".parse().unwrap();
            let mut session_builder = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(1),
            )
            .with_cache(Arc::clone(&cache))
            .with_active_clients(Arc::new(AtomicUsize::new(3)));
            if let Some(timeout) = configured_timeout {
                session_builder = session_builder.with_article_lookup_timeout(timeout);
            }
            let session = session_builder.build();
            let expected_budget =
                configured_timeout.unwrap_or(crate::constants::timeout::ARTICLE_LOOKUP);

            let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_port = client_listener.local_addr().unwrap().port();
            let client = TcpStream::connect(("127.0.0.1", client_port))
                .await
                .unwrap();
            let (proxy_stream, _) = client_listener.accept().await.unwrap();
            let (_pr, pw) = proxy_stream.into_split();
            let (cr, _cw) = client.into_split();
            let mut client_writer = crate::session::ClientWriter::new(pw);
            let mut request =
                RequestContext::parse(b"BODY <silent-deadline@example.com>\r\n").unwrap();
            let mut backend_connection = None;
            let mut c2b = ClientToBackendBytes::zero();
            let mut b2c = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            tokio::time::pause();

            let started = tokio::time::Instant::now();
            session
                .execute_article_retry_loop(
                    &router,
                    &mut request,
                    None,
                    &mut RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut c2b,
                        backend_to_client_bytes: &mut b2c,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();
            let elapsed = started.elapsed();

            assert!(
                elapsed >= expected_budget && elapsed < expected_budget + Duration::from_secs(1),
                "silent backend must settle at expected lookup budget ({expected_budget:?}) instead of 2*BACKEND_READ, elapsed={elapsed:?}",
            );
            assert_eq!(
                body_attempts.load(Ordering::SeqCst),
                1,
                "fresh retry must be skipped when remaining lookup budget < MIN_FRESH_RETRY_BUDGET"
            );

            drop(client_writer);
            let mut reader = BufReader::new(cr);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(
                StatusCode::parse(line.as_bytes()).unwrap().as_u16(),
                403,
                "silent lookup settling at article deadline must return 403, got: {line}"
            );
            router.shutdown_pipeline_queues();
            server_task.abort();
        }

        #[tokio::test]
        async fn parallel_retry_stat_sweep_keeps_deadline_expired_backends_unsuppressed() {
            async fn spawn_silent_stat_server() -> u16 {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            if w.write_all(b"200 Ready\r\n").await.is_err() {
                                return;
                            }
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                                if let Some(req) = RequestContext::parse(line.as_bytes()) {
                                    match req.kind() {
                                        crate::protocol::RequestKind::Compress => {
                                            let _ = w.write_all(b"500 Not supported\r\n").await;
                                        }
                                        crate::protocol::RequestKind::Mode => {
                                            let _ = w.write_all(b"200 Posting allowed\r\n").await;
                                        }
                                        crate::protocol::RequestKind::Stat => {
                                            std::future::pending::<()>().await;
                                        }
                                        _ => {}
                                    }
                                }
                                line.clear();
                            }
                        });
                    }
                });
                port
            }

            let port1 = spawn_silent_stat_server().await;
            let port2 = spawn_silent_stat_server().await;
            let p1 = DeadpoolConnectionProvider::builder("127.0.0.1", port1)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();
            let p2 = DeadpoolConnectionProvider::builder("127.0.0.1", port2)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();
            // Warm connections before pausing virtual time.
            p1.checkout_connection_guard().await.unwrap().release();
            p2.checkout_connection_guard().await.unwrap().release();

            let mut router = BackendSelector::new();
            router.add_backend_with_slot(
                ServerName::try_new("sweep-silent-1".to_string()).unwrap(),
                p1,
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("sweep-silent-2".to_string()).unwrap(),
                p2,
                0,
                AvailabilitySlot::new(1).unwrap(),
            );
            let router = Arc::new(router);

            let addr: SocketAddr = "127.0.0.1:19403".parse().unwrap();
            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(2),
            )
            .build();

            let request = RequestContext::parse(b"BODY <sweep-timeout@example.com>\r\n").unwrap();
            let mut availability = ArticleAvailability::new();
            let mut c2b = ClientToBackendBytes::zero();
            let mut backend_connection = None;
            let mut unavailable_backends = SuppressedBackends::empty();

            tokio::time::pause();
            let sweep_budget = Duration::from_secs(2);
            let started = tokio::time::Instant::now();
            session
                .drain_retry_stat_sweep(
                    &router,
                    &request,
                    &mut crate::session::handlers::command_execution::ArticleAttemptState {
                        availability: &mut availability,
                        client_to_backend_bytes: &mut c2b,
                        backend_connection: &mut backend_connection,
                        unavailable_backends: &mut unavailable_backends,
                        lookup_budget: Some(ArticleLookupBudget::from_duration(sweep_budget)),
                    },
                )
                .await
                .unwrap();
            let elapsed = started.elapsed();

            assert!(
                elapsed >= sweep_budget && elapsed < sweep_budget + Duration::from_secs(1),
                "parallel STAT sweep must bound silent probes by lookup deadline, elapsed={elapsed:?}"
            );
            assert_eq!(
                unavailable_backends.bits(),
                0,
                "deadline-expired backends in parallel_retry_stat_sweep must stay unsuppressed"
            );
            assert_eq!(
                availability.missing_bits(),
                0,
                "deadline-expired STAT probes must never record 430 misses"
            );
        }

        #[tokio::test]
        async fn foreground_retry_stat_probe_disconnect_falls_through_to_fresh_body_attempt() {
            assert_foreground_retry_stat_probe_error_falls_through_to_body(None).await;
        }

        #[tokio::test]
        async fn foreground_retry_stat_probe_session_fatal_falls_through_to_fresh_body_attempt() {
            assert_foreground_retry_stat_probe_error_falls_through_to_body(Some(
                b"400 Idle timeout\r\n",
            ))
            .await;
        }

        async fn assert_foreground_retry_stat_probe_error_falls_through_to_body(
            stat_error_reply: Option<&'static [u8]>,
        ) {
            let tier0_stat = Arc::new(AtomicUsize::new(0));
            let tier0_body = Arc::new(AtomicUsize::new(0));
            let tier0_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Missing430,
                b"430 no such article\r\n",
                Arc::clone(&tier0_stat),
                Arc::clone(&tier0_body),
            )
            .await;

            // Tier 1a: first connection fails STAT (disconnect or session-fatal 400),
            // fresh second connection serves BODY 222.
            let flaky_accepts = Arc::new(AtomicUsize::new(0));
            let flaky_stats = Arc::new(AtomicUsize::new(0));
            let flaky_bodies = Arc::new(AtomicUsize::new(0));
            let flaky_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let flaky_port = flaky_listener.local_addr().unwrap().port();
            let flaky_server = tokio::spawn({
                let accepts = Arc::clone(&flaky_accepts);
                let stats = Arc::clone(&flaky_stats);
                let bodies = Arc::clone(&flaky_bodies);
                async move {
                    while let Ok((stream, _)) = flaky_listener.accept().await {
                        let conn_num = accepts.fetch_add(1, Ordering::SeqCst);
                        let stats = Arc::clone(&stats);
                        let bodies = Arc::clone(&bodies);
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            if w.write_all(b"200 Ready\r\n").await.is_err() {
                                return;
                            }
                            let mut reader = BufReader::new(r);
                            let mut line = String::new();
                            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                                if let Some(req) = RequestContext::parse(line.as_bytes()) {
                                    match req.kind() {
                                        crate::protocol::RequestKind::Compress => {
                                            let _ = w.write_all(b"500 Not supported\r\n").await;
                                        }
                                        crate::protocol::RequestKind::Mode => {
                                            let _ = w.write_all(b"200 Posting allowed\r\n").await;
                                        }
                                        crate::protocol::RequestKind::Date => {
                                            let _ = w.write_all(b"111 20261226120000\r\n").await;
                                        }
                                        crate::protocol::RequestKind::Stat => {
                                            stats.fetch_add(1, Ordering::SeqCst);
                                            if conn_num == 0 {
                                                if let Some(reply) = stat_error_reply {
                                                    let _ = w.write_all(reply).await;
                                                }
                                                return;
                                            }
                                            let _ = w
                                                .write_all(
                                                    b"223 0 <m8-retry-stat@example.com> status\r\n",
                                                )
                                                .await;
                                        }
                                        crate::protocol::RequestKind::Body => {
                                            bodies.fetch_add(1, Ordering::SeqCst);
                                            let _ = w
                                                .write_all(
                                                    b"222 0 <m8-retry-stat@example.com> body\r\nrecovered body\r\n.\r\n",
                                                )
                                                .await;
                                        }
                                        _ => {
                                            let _ = w.write_all(b"200 OK\r\n").await;
                                        }
                                    }
                                }
                                line.clear();
                            }
                        });
                    }
                }
            });

            // Tier 1b: second stat_missing candidate so parallel_retry_stat_sweep runs.
            let peer_stat = Arc::new(AtomicUsize::new(0));
            let peer_body = Arc::new(AtomicUsize::new(0));
            let peer_port = spawn_stat_and_body_server(
                Tier0StepOutcome::Missing430,
                b"430 no such article\r\n",
                Arc::clone(&peer_stat),
                Arc::clone(&peer_body),
            )
            .await;

            let tier0_provider = DeadpoolConnectionProvider::builder("127.0.0.1", tier0_port)
                .max_connections(1)
                .build()
                .unwrap();
            let flaky_provider = DeadpoolConnectionProvider::builder("127.0.0.1", flaky_port)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();
            let peer_provider = DeadpoolConnectionProvider::builder("127.0.0.1", peer_port)
                .max_connections(1)
                .stat_missing(true)
                .build()
                .unwrap();

            // Pre-warm the flaky pooled socket so the retry STAT probe hits conn_num == 0.
            flaky_provider
                .checkout_connection_guard()
                .await
                .unwrap()
                .release();

            let mut router = BackendSelector::new();
            router.add_backend_with_slot(
                ServerName::try_new("tier0-primary".to_string()).unwrap(),
                tier0_provider,
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("tier0-flaky".to_string()).unwrap(),
                flaky_provider,
                0,
                AvailabilitySlot::new(1).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("tier0-peer".to_string()).unwrap(),
                peer_provider,
                0,
                AvailabilitySlot::new(2).unwrap(),
            );
            let router = Arc::new(router);
            let cache = Arc::new(UnifiedCache::availability(Duration::from_secs(60)));
            let addr: SocketAddr = "127.0.0.1:19404".parse().unwrap();
            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(3),
            )
            .with_cache(Arc::clone(&cache))
            .build();

            let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_port = client_listener.local_addr().unwrap().port();
            let client_stream = TcpStream::connect(("127.0.0.1", client_port))
                .await
                .unwrap();
            let (proxy_side, _) = client_listener.accept().await.unwrap();
            let (_pr, pw) = proxy_side.into_split();
            let (mut client_read, _cw) = client_stream.into_split();
            let mut client_writer = crate::session::ClientWriter::new(pw);
            let mut request =
                RequestContext::parse(b"BODY <m8-retry-stat@example.com>\r\n").unwrap();
            let mut backend_connection = None;
            let mut c2b = ClientToBackendBytes::zero();
            let mut b2c = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            session
                .route_and_execute_request(
                    Arc::clone(&router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut c2b,
                        backend_to_client_bytes: &mut b2c,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .expect("route_and_execute_request should succeed");
            if let Some(lease) = backend_connection.take() {
                lease.complete_success();
            }
            drop(client_writer);

            let reply = crate::session::multiline_framing::TestResponseReader::new()
                .read_response(&mut client_read, request.kind())
                .await
                .unwrap();
            assert_eq!(
                StatusCode::parse(reply.as_bytes()).map(|code| code.as_u16()),
                Some(222),
                "flaky retry STAT probe must fall through and fetch BODY on a fresh connection"
            );
            assert_eq!(flaky_stats.load(Ordering::SeqCst), 1);
            assert_eq!(flaky_bodies.load(Ordering::SeqCst), 1);
            assert!(
                flaky_accepts.load(Ordering::SeqCst) >= 2,
                "BODY retry must open a fresh connection after STAT probe connection failed"
            );
            cache.sync().await;
            let flaky_slot = AvailabilitySlot::new(1).unwrap();
            assert!(
                cache
                    .availability_for_request_message_id("<m8-retry-stat@example.com>")
                    .is_none_or(|avail| !avail.is_missing_slot(flaky_slot)),
                "failed retry STAT probe must never record a false 430"
            );
            flaky_server.abort();
        }

        async fn spawn_fixed_reply_server(
            reply: &'static [u8],
        ) -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let accepts = Arc::new(AtomicUsize::new(0));
            let commands = Arc::new(AtomicUsize::new(0));
            let accepts_clone = Arc::clone(&accepts);
            let commands_clone = Arc::clone(&commands);

            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    accepts_clone.fetch_add(1, Ordering::SeqCst);
                    let commands_clone = Arc::clone(&commands_clone);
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
                                Some(
                                    crate::protocol::RequestKind::Article
                                    | crate::protocol::RequestKind::Body
                                    | crate::protocol::RequestKind::Head
                                    | crate::protocol::RequestKind::Stat,
                                ) => {
                                    commands_clone.fetch_add(1, Ordering::SeqCst);
                                    if reply.is_empty() || w.write_all(reply).await.is_err() {
                                        break;
                                    }
                                }
                                Some(crate::protocol::RequestKind::Date) => {
                                    if reply == b"500 Date refused\r\n" {
                                        commands_clone.fetch_add(1, Ordering::SeqCst);
                                        if w.write_all(reply).await.is_err() {
                                            break;
                                        }
                                    } else {
                                        let _ = w.write_all(b"111 20261206120000\r\n").await;
                                    }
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

            (port, accepts, commands)
        }

        #[tokio::test]
        async fn direct_lookup_refusal_fails_over_within_tier_across_verbs_and_reuses_clean_conn() {
            struct RefusalCase {
                raw_cmd: &'static [u8],
                refusal_reply: &'static [u8],
                success_reply: &'static [u8],
                expected_status: u16,
            }

            let cases = [
                RefusalCase {
                    raw_cmd: b"ARTICLE <refusal-art@example.com>\r\n",
                    refusal_reply: b"451 Local error in processing\r\n",
                    success_reply:
                        b"220 0 <refusal-art@example.com> article\r\nSubject: ok\r\n\r\nbody\r\n.\r\n",
                    expected_status: 220,
                },
                RefusalCase {
                    raw_cmd: b"HEAD <refusal-head@example.com>\r\n",
                    refusal_reply: b"500 Temporary backend error\r\n",
                    success_reply: b"221 0 <refusal-head@example.com> head\r\nSubject: ok\r\n.\r\n",
                    expected_status: 221,
                },
                RefusalCase {
                    raw_cmd: b"BODY <refusal-body@example.com>\r\n",
                    refusal_reply: b"503 Feature unavailable\r\n",
                    success_reply: b"222 0 <refusal-body@example.com> body\r\nbody\r\n.\r\n",
                    expected_status: 222,
                },
                RefusalCase {
                    raw_cmd: b"STAT <refusal-stat@example.com>\r\n",
                    refusal_reply: b"451 Local error in processing\r\n",
                    success_reply: b"223 0 <refusal-stat@example.com> status\r\n",
                    expected_status: 223,
                },
            ];

            for RefusalCase {
                raw_cmd,
                refusal_reply,
                success_reply,
                expected_status,
            } in cases
            {
                let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                let (p0, b0_accepts, b0_cmds) = spawn_fixed_reply_server(refusal_reply).await;
                let (p1, _b1_accepts, b1_cmds) = spawn_fixed_reply_server(success_reply).await;

                let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                    .max_connections(1)
                    .build()
                    .unwrap();
                let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                    .max_connections(1)
                    .build()
                    .unwrap();
                // Warm backend 0 connection so we can verify clean refusal reuses it.
                prov0.checkout_connection_guard().await.unwrap().release();
                assert_eq!(b0_accepts.load(Ordering::SeqCst), 1);

                let mut router =
                    BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
                router.add_backend_with_slot(
                    ServerName::try_new("tier0-refuse".to_string()).unwrap(),
                    prov0.clone(),
                    0,
                    AvailabilitySlot::new(0).unwrap(),
                );
                router.add_backend_with_slot(
                    ServerName::try_new("tier0-hit".to_string()).unwrap(),
                    prov1,
                    0,
                    AvailabilitySlot::new(1).unwrap(),
                );
                let router = Arc::new(router);

                let addr: SocketAddr = "127.0.0.1:19410".parse().unwrap();
                let session = ClientSession::builder(
                    ClientAddress::from(addr),
                    BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                    Arc::new(AuthHandler::new(None, None).unwrap()),
                    MetricsCollector::new(2),
                )
                .with_cache(Arc::clone(&cache))
                .build();

                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                    .await
                    .unwrap();
                let (proxy_side, _) = listener.accept().await.unwrap();
                let (_proxy_read, proxy_write) = proxy_side.into_split();
                let (client_read, _client_write) = client_stream.into_split();
                let mut client_writer = crate::session::ClientWriter::new(proxy_write);

                let mut request = RequestContext::parse(raw_cmd).unwrap();
                let msg_id = request.message_id_value().unwrap().to_owned();
                let mut backend_connection = None;
                let mut c2b = ClientToBackendBytes::zero();
                let mut b2c = BackendToClientBytes::zero();
                let mut transfer_mode = PassthroughTransferMode::Buffered;

                session
                    .route_and_execute_request(
                        Arc::clone(&router),
                        &mut request,
                        RequestExecutionIo {
                            client_writer: &mut client_writer,
                            backend_connection: &mut backend_connection,
                            client_to_backend_bytes: &mut c2b,
                            backend_to_client_bytes: &mut b2c,
                            transfer_mode: &mut transfer_mode,
                        },
                    )
                    .await
                    .unwrap();
                if let Some(lease) = backend_connection.take() {
                    lease.complete_success();
                }
                drop(client_writer);

                let mut client_reader = BufReader::new(client_read);
                let mut line = String::new();
                client_reader.read_line(&mut line).await.unwrap();
                let got_status = StatusCode::parse(line.as_bytes()).unwrap().as_u16();
                assert_eq!(
                    got_status,
                    expected_status,
                    "refusal must fail over to same-tier peer for {:?}",
                    std::str::from_utf8(raw_cmd)
                );
                assert_eq!(b0_cmds.load(Ordering::SeqCst), 1);
                assert_eq!(b1_cmds.load(Ordering::SeqCst), 1);

                cache.sync().await;
                let missing_bits = cache
                    .get(&msg_id)
                    .await
                    .map_or(0usize, |entry| entry.availability().missing_bits());
                assert_eq!(
                    missing_bits & AvailabilitySlot::new(0).unwrap().bit(),
                    0,
                    "lookup refusal must never record a 430 missing bit"
                );

                // Clean single-line refusal must return the healthy connection to the pool.
                prov0.checkout_connection_guard().await.unwrap().release();
                assert_eq!(
                    b0_accepts.load(Ordering::SeqCst),
                    1,
                    "clean refusal must reuse backend connection"
                );
            }
        }

        #[tokio::test]
        async fn direct_lookup_session_fatal_refusal_retires_conn_and_fails_over() {
            for refusal_reply in [
                b"400 Service temporarily unavailable\r\n".as_slice(),
                b"480 Authentication required\r\n".as_slice(),
                b"502 Access denied\r\n".as_slice(),
            ] {
                let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                let (p0, b0_accepts, b0_cmds) = spawn_fixed_reply_server(refusal_reply).await;
                let (p1, _b1_accepts, b1_cmds) = spawn_fixed_reply_server(
                    b"222 0 <fatal-failover@example.com> body\r\npayload\r\n.\r\n",
                )
                .await;

                let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                    .max_connections(1)
                    .build()
                    .unwrap();
                let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                    .max_connections(1)
                    .build()
                    .unwrap();
                prov0.checkout_connection_guard().await.unwrap().release();
                assert_eq!(b0_accepts.load(Ordering::SeqCst), 1);

                let mut router =
                    BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
                router.add_backend_with_slot(
                    ServerName::try_new("tier0-fatal".to_string()).unwrap(),
                    prov0.clone(),
                    0,
                    AvailabilitySlot::new(0).unwrap(),
                );
                router.add_backend_with_slot(
                    ServerName::try_new("tier0-peer".to_string()).unwrap(),
                    prov1,
                    0,
                    AvailabilitySlot::new(1).unwrap(),
                );
                let router = Arc::new(router);

                let addr: SocketAddr = "127.0.0.1:19411".parse().unwrap();
                let session = ClientSession::builder(
                    ClientAddress::from(addr),
                    BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                    Arc::new(AuthHandler::new(None, None).unwrap()),
                    MetricsCollector::new(2),
                )
                .with_cache(Arc::clone(&cache))
                .build();

                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                    .await
                    .unwrap();
                let (proxy_side, _) = listener.accept().await.unwrap();
                let (_proxy_read, proxy_write) = proxy_side.into_split();
                let (client_read, _client_write) = client_stream.into_split();
                let mut client_writer = crate::session::ClientWriter::new(proxy_write);

                let mut request =
                    RequestContext::parse(b"BODY <fatal-failover@example.com>\r\n").unwrap();
                let msg_id = request.message_id_value().unwrap().to_owned();
                let mut backend_connection = None;
                let mut c2b = ClientToBackendBytes::zero();
                let mut b2c = BackendToClientBytes::zero();
                let mut transfer_mode = PassthroughTransferMode::Buffered;

                session
                    .route_and_execute_request(
                        Arc::clone(&router),
                        &mut request,
                        RequestExecutionIo {
                            client_writer: &mut client_writer,
                            backend_connection: &mut backend_connection,
                            client_to_backend_bytes: &mut c2b,
                            backend_to_client_bytes: &mut b2c,
                            transfer_mode: &mut transfer_mode,
                        },
                    )
                    .await
                    .unwrap();
                if let Some(lease) = backend_connection.take() {
                    lease.complete_success();
                }
                drop(client_writer);

                let mut client_reader = BufReader::new(client_read);
                let mut line = String::new();
                client_reader.read_line(&mut line).await.unwrap();
                assert_eq!(StatusCode::parse(line.as_bytes()).unwrap().as_u16(), 222);
                assert_eq!(b0_cmds.load(Ordering::SeqCst), 1);
                assert_eq!(b1_cmds.load(Ordering::SeqCst), 1);

                cache.sync().await;
                let missing_bits = cache
                    .get(&msg_id)
                    .await
                    .map_or(0usize, |entry| entry.availability().missing_bits());
                assert_eq!(missing_bits, 0);

                // Session-fatal refusal must retire the connection so next checkout dials fresh.
                prov0.checkout_connection_guard().await.unwrap().release();
                assert_eq!(
                    b0_accepts.load(Ordering::SeqCst),
                    2,
                    "session-fatal refusal {:?} must retire backend connection",
                    std::str::from_utf8(refusal_reply)
                );
            }
        }

        #[tokio::test]
        async fn direct_lookup_refusal_replies_503_without_escalating_or_recording_430() {
            let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
            let (p0, _, b0_cmds) = spawn_fixed_reply_server(b"451 Local error\r\n").await;
            let (p1, _, b1_cmds) = spawn_fixed_reply_server(b"430 No such article\r\n").await;
            let (p2, _, b2_cmds) =
                spawn_fixed_reply_server(b"222 0 <tier-block@example.com> body\r\nok\r\n.\r\n")
                    .await;

            let mut router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            router.add_backend_with_slot(
                ServerName::try_new("t0-refuse".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("t0-missing".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
                AvailabilitySlot::new(1).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("t1-backup".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", p2)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                1,
                AvailabilitySlot::new(2).unwrap(),
            );
            let router = Arc::new(router);

            let addr: SocketAddr = "127.0.0.1:19412".parse().unwrap();
            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(3),
            )
            .with_cache(Arc::clone(&cache))
            .build();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_proxy_read, proxy_write) = proxy_side.into_split();
            let (client_read, _client_write) = client_stream.into_split();
            let mut client_writer = crate::session::ClientWriter::new(proxy_write);

            let mut request = RequestContext::parse(b"BODY <tier-block@example.com>\r\n").unwrap();
            let msg_id = request.message_id_value().unwrap().to_owned();
            let mut backend_connection = None;
            let mut c2b = ClientToBackendBytes::zero();
            let mut b2c = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            session
                .route_and_execute_request(
                    Arc::clone(&router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut c2b,
                        backend_to_client_bytes: &mut b2c,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();
            drop(client_writer);

            let mut client_reader = BufReader::new(client_read);
            let mut line = String::new();
            client_reader.read_line(&mut line).await.unwrap();
            assert_eq!(
                StatusCode::parse(line.as_bytes()).unwrap().as_u16(),
                crate::protocol::codes::INTERNAL_FAULT,
                "tier blocked by 451 + 430 must reply 403, got: {line}"
            );
            assert_eq!(b0_cmds.load(Ordering::SeqCst), 1);
            assert_eq!(b1_cmds.load(Ordering::SeqCst), 1);
            assert_eq!(
                b2_cmds.load(Ordering::SeqCst),
                0,
                "refusal in tier 0 must not escalate to tier 1"
            );

            cache.sync().await;
            let missing_bits = cache
                .get(&msg_id)
                .await
                .map_or(0usize, |entry| entry.availability().missing_bits());
            assert_eq!(missing_bits & AvailabilitySlot::new(0).unwrap().bit(), 0);
            assert_ne!(missing_bits & AvailabilitySlot::new(1).unwrap().bit(), 0);
        }

        #[tokio::test]
        async fn direct_non_message_id_and_malformed_lines_keep_existing_semantics() {
            // 1. Stateless command (DATE) returning 500 is forwarded directly without failover.
            let (p0, _, b0_cmds) = spawn_fixed_reply_server(b"500 Date refused\r\n").await;
            let (p1, _, b1_cmds) = spawn_fixed_reply_server(b"111 20261206120000\r\n").await;
            let mut router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            router.add_backend_with_slot(
                ServerName::try_new("b0".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("b1".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
                AvailabilitySlot::new(1).unwrap(),
            );
            let router = Arc::new(router);

            let addr: SocketAddr = "127.0.0.1:19413".parse().unwrap();
            let session = ClientSession::builder(
                ClientAddress::from(addr),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(2),
            )
            .build();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_proxy_read, proxy_write) = proxy_side.into_split();
            let (client_read, _client_write) = client_stream.into_split();
            let mut client_writer = crate::session::ClientWriter::new(proxy_write);

            let mut request = RequestContext::parse(b"DATE\r\n").unwrap();
            let mut backend_connection = None;
            let mut c2b = ClientToBackendBytes::zero();
            let mut b2c = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            session
                .route_and_execute_request(
                    Arc::clone(&router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut c2b,
                        backend_to_client_bytes: &mut b2c,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();
            if let Some(lease) = backend_connection.take() {
                lease.complete_success();
            }
            drop(client_writer);

            let mut client_reader = BufReader::new(client_read);
            let mut line = String::new();
            client_reader.read_line(&mut line).await.unwrap();
            assert_eq!(StatusCode::parse(line.as_bytes()).unwrap().as_u16(), 500);
            assert_eq!(b0_cmds.load(Ordering::SeqCst), 1);
            assert_eq!(b1_cmds.load(Ordering::SeqCst), 0);

            // 2. Numeric ARTICLE 999 returning 423 is preserved without lookup refusal failover.
            let (n0, _, n0_cmds) =
                spawn_fixed_reply_server(b"423 No article with that number\r\n").await;
            let (n1, _, n1_cmds) =
                spawn_fixed_reply_server(b"220 999 <num@example.com>\r\nbody\r\n.\r\n").await;
            let mut num_router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            num_router.add_backend_with_slot(
                ServerName::try_new("n0".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", n0)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            num_router.add_backend_with_slot(
                ServerName::try_new("n1".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", n1)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
                AvailabilitySlot::new(1).unwrap(),
            );
            let num_router = Arc::new(num_router);

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_proxy_read, proxy_write) = proxy_side.into_split();
            let (client_read, _client_write) = client_stream.into_split();
            let mut client_writer = crate::session::ClientWriter::new(proxy_write);

            let mut request = RequestContext::parse(b"ARTICLE 999\r\n").unwrap();
            let mut backend_connection = None;
            let mut c2b = ClientToBackendBytes::zero();
            let mut b2c = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            session
                .route_and_execute_request(
                    Arc::clone(&num_router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut c2b,
                        backend_to_client_bytes: &mut b2c,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();
            if let Some(lease) = backend_connection.take() {
                lease.complete_success();
            }
            drop(client_writer);

            let mut client_reader = BufReader::new(client_read);
            let mut line = String::new();
            client_reader.read_line(&mut line).await.unwrap();
            assert_eq!(StatusCode::parse(line.as_bytes()).unwrap().as_u16(), 423);
            assert_eq!(n0_cmds.load(Ordering::SeqCst), 1);
            assert_eq!(n1_cmds.load(Ordering::SeqCst), 0);

            // 3. Malformed backend response still fails over cleanly via invalid-response handling.
            let (m0, _, m0_cmds) = spawn_fixed_reply_server(b"NOT_AN_NNTP_STATUS\r\n").await;
            let (m1, _, m1_cmds) =
                spawn_fixed_reply_server(b"222 0 <malformed@example.com> body\r\nok\r\n.\r\n")
                    .await;
            let mut mal_router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            mal_router.add_backend_with_slot(
                ServerName::try_new("m0".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", m0)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            mal_router.add_backend_with_slot(
                ServerName::try_new("m1".to_string()).unwrap(),
                DeadpoolConnectionProvider::builder("127.0.0.1", m1)
                    .max_connections(1)
                    .build()
                    .unwrap(),
                0,
                AvailabilitySlot::new(1).unwrap(),
            );
            let mal_router = Arc::new(mal_router);

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_proxy_read, proxy_write) = proxy_side.into_split();
            let (client_read, _client_write) = client_stream.into_split();
            let mut client_writer = crate::session::ClientWriter::new(proxy_write);

            let mut request = RequestContext::parse(b"BODY <malformed@example.com>\r\n").unwrap();
            let mut backend_connection = None;
            let mut c2b = ClientToBackendBytes::zero();
            let mut b2c = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            session
                .route_and_execute_request(
                    Arc::clone(&mal_router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut c2b,
                        backend_to_client_bytes: &mut b2c,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();
            if let Some(lease) = backend_connection.take() {
                lease.complete_success();
            }
            drop(client_writer);

            let mut client_reader = BufReader::new(client_read);
            let mut line = String::new();
            client_reader.read_line(&mut line).await.unwrap();
            assert_eq!(StatusCode::parse(line.as_bytes()).unwrap().as_u16(), 222);
            assert_eq!(m0_cmds.load(Ordering::SeqCst), 1);
            assert_eq!(m1_cmds.load(Ordering::SeqCst), 1);
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum PipelineItemOutcome {
            Hit,
            Missing430,
            CleanRefusal451,
            CleanRefusal500,
            SessionFatal480,
            SessionFatal502,
        }

        impl PipelineItemOutcome {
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

        fn pipeline_item_outcome_strategy() -> impl Strategy<Value = PipelineItemOutcome> {
            prop_oneof![
                Just(PipelineItemOutcome::Hit),
                Just(PipelineItemOutcome::Missing430),
                Just(PipelineItemOutcome::CleanRefusal451),
                Just(PipelineItemOutcome::CleanRefusal500),
                Just(PipelineItemOutcome::SessionFatal480),
                Just(PipelineItemOutcome::SessionFatal502),
            ]
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum PipelinePeerOutcome {
            Hit,
            Missing430,
            CleanRefusal451,
        }

        fn pipeline_peer_outcome_strategy() -> impl Strategy<Value = PipelinePeerOutcome> {
            prop_oneof![
                Just(PipelinePeerOutcome::Hit),
                Just(PipelinePeerOutcome::Missing430),
                Just(PipelinePeerOutcome::CleanRefusal451),
            ]
        }

        async fn spawn_pipeline_script_server<F>(
            responder: F,
        ) -> (u16, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>)
        where
            F: Fn(crate::protocol::RequestKind, &str) -> (&'static [u8], bool)
                + Send
                + Sync
                + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let accepts = Arc::new(AtomicUsize::new(0));
            let lookup_cmds = Arc::new(AtomicUsize::new(0));
            let fatal_replies = Arc::new(AtomicUsize::new(0));
            let accepts_clone = Arc::clone(&accepts);
            let lookup_cmds_clone = Arc::clone(&lookup_cmds);
            let fatal_replies_clone = Arc::clone(&fatal_replies);
            let responder = Arc::new(responder);

            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    accepts_clone.fetch_add(1, Ordering::SeqCst);
                    let lookup_cmds_clone = Arc::clone(&lookup_cmds_clone);
                    let fatal_replies_clone = Arc::clone(&fatal_replies_clone);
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
                                    kind @ (crate::protocol::RequestKind::Article
                                    | crate::protocol::RequestKind::Body
                                    | crate::protocol::RequestKind::Head
                                    | crate::protocol::RequestKind::Stat),
                                ) => {
                                    lookup_cmds_clone.fetch_add(1, Ordering::SeqCst);
                                    let msg_id = parsed
                                        .as_ref()
                                        .and_then(RequestContext::message_id)
                                        .unwrap_or("");
                                    let (reply, is_fatal) = responder(kind, msg_id);
                                    if is_fatal {
                                        fatal_replies_clone.fetch_add(1, Ordering::SeqCst);
                                    }
                                    if reply.is_empty() || w.write_all(reply).await.is_err() {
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

            (port, accepts, lookup_cmds, fatal_replies)
        }

        fn hit_reply_for_kind(kind: crate::protocol::RequestKind) -> &'static [u8] {
            match kind {
                crate::protocol::RequestKind::Article => {
                    b"220 0 <pw@example.com> art\r\nSubject: ok\r\n\r\npayload\r\n.\r\n"
                }
                crate::protocol::RequestKind::Head => {
                    b"221 0 <pw@example.com> head\r\nSubject: ok\r\n.\r\n"
                }
                crate::protocol::RequestKind::Body => {
                    b"222 0 <pw@example.com> body\r\npayload\r\n.\r\n"
                }
                crate::protocol::RequestKind::Stat => b"223 0 <pw@example.com> status\r\n",
                _ => b"200 OK\r\n",
            }
        }

        #[tokio::test]
        async fn pipeline_worker_clean_refusal_fails_over_within_tier_and_preserves_siblings() {
            let (p0, b0_accepts, _b0_cmds, _) =
                spawn_pipeline_script_server(|kind, msg_id| match msg_id {
                    "<pw-hit0@example.com>" | "<pw-hit3@example.com>" => {
                        (hit_reply_for_kind(kind), false)
                    }
                    "<pw-refuse-stat@example.com>" => (b"451 Local error in processing\r\n", false),
                    "<pw-block@example.com>" => (b"500 Temporary error\r\n", false),
                    _ => (b"430 No such article\r\n", false),
                })
                .await;
            let (p1, _b1_accepts, _b1_cmds, _) =
                spawn_pipeline_script_server(|kind, msg_id| match msg_id {
                    "<pw-block@example.com>" => (b"430 No such article\r\n", false),
                    _ => (hit_reply_for_kind(kind), false),
                })
                .await;
            let (p2, _b2_accepts, b2_cmds, _) =
                spawn_pipeline_script_server(|kind, _| (hit_reply_for_kind(kind), false)).await;

            let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
            let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                .max_connections(1)
                .build()
                .unwrap();
            let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                .max_connections(2)
                .build()
                .unwrap();
            let prov2 = DeadpoolConnectionProvider::builder("127.0.0.1", p2)
                .max_connections(1)
                .build()
                .unwrap();
            prov0.checkout_connection_guard().await.unwrap().release();
            assert_eq!(b0_accepts.load(Ordering::SeqCst), 1);

            let mut router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            router.add_backend_with_slot_and_queue(
                ServerName::try_new("t0-pw-0".to_string()).unwrap(),
                prov0.clone(),
                0,
                AvailabilitySlot::new(0).unwrap(),
                Some(Arc::new(crate::router::backend_queue::BackendQueue::new(
                    1, 4, 16,
                ))),
            );
            router.add_backend_with_slot_and_queue(
                ServerName::try_new("t0-pw-1".to_string()).unwrap(),
                prov1,
                0,
                AvailabilitySlot::new(1).unwrap(),
                Some(Arc::new(crate::router::backend_queue::BackendQueue::new(
                    2, 4, 16,
                ))),
            );
            router.add_backend_with_slot(
                ServerName::try_new("t1-backup".to_string()).unwrap(),
                prov2,
                1,
                AvailabilitySlot::new(2).unwrap(),
            );
            let router = Arc::new(router);
            let active_clients = Arc::new(AtomicUsize::new(16));

            let requests: [&[u8]; 4] = [
                b"BODY <pw-hit0@example.com>\r\n",
                b"STAT <pw-refuse-stat@example.com>\r\n",
                b"BODY <pw-block@example.com>\r\n",
                b"HEAD <pw-hit3@example.com>\r\n",
            ];
            let expected_codes = [222u16, 223, crate::protocol::codes::INTERNAL_FAULT, 221];

            let mut tasks = Vec::new();
            for (idx, raw_cmd) in requests.into_iter().enumerate() {
                let router = Arc::clone(&router);
                let cache = Arc::clone(&cache);
                let active_clients = Arc::clone(&active_clients);
                tasks.push(async move {
                    let addr: SocketAddr = format!("127.0.0.1:{}", 19500 + idx).parse().unwrap();
                    let session = ClientSession::builder(
                        ClientAddress::from(addr),
                        BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                        Arc::new(AuthHandler::new(None, None).unwrap()),
                        MetricsCollector::new(3),
                    )
                    .with_cache(cache)
                    .with_active_clients(active_clients)
                    .build();

                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                        .await
                        .unwrap();
                    let (proxy_side, _) = listener.accept().await.unwrap();
                    let (_pr, pw) = proxy_side.into_split();
                    let (cr, _cw) = client_stream.into_split();
                    let mut client_writer = crate::session::ClientWriter::new(pw);

                    let mut request = RequestContext::parse(raw_cmd).unwrap();
                    let mut backend_connection = None;
                    let mut c2b = ClientToBackendBytes::zero();
                    let mut b2c = BackendToClientBytes::zero();
                    let mut transfer_mode = PassthroughTransferMode::Buffered;

                    session
                        .route_and_execute_request(
                            router,
                            &mut request,
                            RequestExecutionIo {
                                client_writer: &mut client_writer,
                                backend_connection: &mut backend_connection,
                                client_to_backend_bytes: &mut c2b,
                                backend_to_client_bytes: &mut b2c,
                                transfer_mode: &mut transfer_mode,
                            },
                        )
                        .await
                        .unwrap();
                    if let Some(lease) = backend_connection.take() {
                        lease.complete_success();
                    }
                    drop(client_writer);

                    let mut reader = BufReader::new(cr);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    StatusCode::parse(line.as_bytes()).unwrap().as_u16()
                });
            }

            let got_codes = futures::future::join_all(tasks).await;
            assert_eq!(got_codes, expected_codes);
            assert_eq!(
                b2_cmds.load(Ordering::SeqCst),
                0,
                "pipeline worker refusal must never unlock tier 1"
            );

            cache.sync().await;
            let block_id = MessageId::new("<pw-block@example.com>".to_string()).unwrap();
            let block_bits = cache
                .get(&block_id)
                .await
                .map_or(0usize, |e| e.availability().missing_bits());
            assert_eq!(block_bits & AvailabilitySlot::new(0).unwrap().bit(), 0);
            assert_ne!(block_bits & AvailabilitySlot::new(1).unwrap().bit(), 0);

            let stat_id = MessageId::new("<pw-refuse-stat@example.com>".to_string()).unwrap();
            let stat_bits = cache
                .get(&stat_id)
                .await
                .map_or(0usize, |e| e.availability().missing_bits());
            assert_eq!(stat_bits & AvailabilitySlot::new(0).unwrap().bit(), 0);

            router.shutdown_pipeline_queues();
            tokio::time::sleep(Duration::from_millis(20)).await;
            prov0.checkout_connection_guard().await.unwrap().release();
            assert_eq!(
                b0_accepts.load(Ordering::SeqCst),
                1,
                "clean refusal in pipeline worker must keep the warmed connection alive"
            );
        }

        #[tokio::test]
        async fn pipeline_worker_session_fatal_refusal_retires_lease_and_recovers_siblings() {
            let (p0, b0_accepts, _b0_cmds, _) =
                spawn_pipeline_script_server(|kind, msg_id| match msg_id {
                    "<pw-fatal@example.com>" => (b"480 Authentication required\r\n", true),
                    _ => (hit_reply_for_kind(kind), false),
                })
                .await;
            let (p1, _b1_accepts, _b1_cmds, _) =
                spawn_pipeline_script_server(|kind, _| (hit_reply_for_kind(kind), false)).await;

            let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
            let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                .max_connections(1)
                .build()
                .unwrap();
            let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                .max_connections(2)
                .build()
                .unwrap();
            prov0.checkout_connection_guard().await.unwrap().release();
            assert_eq!(b0_accepts.load(Ordering::SeqCst), 1);

            let mut router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            router.add_backend_with_slot_and_queue(
                ServerName::try_new("t0-pw-fatal".to_string()).unwrap(),
                prov0.clone(),
                0,
                AvailabilitySlot::new(0).unwrap(),
                Some(Arc::new(crate::router::backend_queue::BackendQueue::new(
                    1, 4, 16,
                ))),
            );
            router.add_backend_with_slot_and_queue(
                ServerName::try_new("t0-pw-peer".to_string()).unwrap(),
                prov1,
                0,
                AvailabilitySlot::new(1).unwrap(),
                Some(Arc::new(crate::router::backend_queue::BackendQueue::new(
                    2, 4, 16,
                ))),
            );
            let router = Arc::new(router);
            let active_clients = Arc::new(AtomicUsize::new(16));

            let requests: [&[u8]; 4] = [
                b"BODY <pw-fatal@example.com>\r\n",
                b"STAT <pw-sib1@example.com>\r\n",
                b"BODY <pw-sib2@example.com>\r\n",
                b"HEAD <pw-sib3@example.com>\r\n",
            ];
            let expected_codes = [222u16, 223, 222, 221];

            let mut tasks = Vec::new();
            for (idx, raw_cmd) in requests.into_iter().enumerate() {
                let router = Arc::clone(&router);
                let cache = Arc::clone(&cache);
                let active_clients = Arc::clone(&active_clients);
                tasks.push(async move {
                    let addr: SocketAddr = format!("127.0.0.1:{}", 19520 + idx).parse().unwrap();
                    let session = ClientSession::builder(
                        ClientAddress::from(addr),
                        BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                        Arc::new(AuthHandler::new(None, None).unwrap()),
                        MetricsCollector::new(2),
                    )
                    .with_cache(cache)
                    .with_active_clients(active_clients)
                    .build();

                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                        .await
                        .unwrap();
                    let (proxy_side, _) = listener.accept().await.unwrap();
                    let (_pr, pw) = proxy_side.into_split();
                    let (cr, _cw) = client_stream.into_split();
                    let mut client_writer = crate::session::ClientWriter::new(pw);

                    let mut request = RequestContext::parse(raw_cmd).unwrap();
                    let mut backend_connection = None;
                    let mut c2b = ClientToBackendBytes::zero();
                    let mut b2c = BackendToClientBytes::zero();
                    let mut transfer_mode = PassthroughTransferMode::Buffered;

                    session
                        .route_and_execute_request(
                            router,
                            &mut request,
                            RequestExecutionIo {
                                client_writer: &mut client_writer,
                                backend_connection: &mut backend_connection,
                                client_to_backend_bytes: &mut c2b,
                                backend_to_client_bytes: &mut b2c,
                                transfer_mode: &mut transfer_mode,
                            },
                        )
                        .await
                        .unwrap();
                    if let Some(lease) = backend_connection.take() {
                        lease.complete_success();
                    }
                    drop(client_writer);

                    let mut reader = BufReader::new(cr);
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    StatusCode::parse(line.as_bytes()).unwrap().as_u16()
                });
            }

            let got_codes = futures::future::join_all(tasks).await;
            assert_eq!(got_codes, expected_codes);

            cache.sync().await;
            let fatal_id = MessageId::new("<pw-fatal@example.com>".to_string()).unwrap();
            let fatal_bits = cache
                .get(&fatal_id)
                .await
                .map_or(0usize, |e| e.availability().missing_bits());
            assert_eq!(fatal_bits, 0);

            router.shutdown_pipeline_queues();
            tokio::time::sleep(Duration::from_millis(20)).await;
            prov0.checkout_connection_guard().await.unwrap().release();
            assert!(
                b0_accepts.load(Ordering::SeqCst) >= 2,
                "session-fatal 480 in pipeline worker must retire the worker connection"
            );
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                failure_persistence: None,
                ..ProptestConfig::with_cases(48)
            })]

            #[test]
            fn prop_pipeline_worker_refusal_failover_and_sibling_isolation(
                clients in prop::collection::vec(
                    (
                        lookup_verb_strategy(),
                        pipeline_item_outcome_strategy(),
                        pipeline_peer_outcome_strategy(),
                    ),
                    2..=5,
                ),
                has_peer in any::<bool>(),
                seed in 0usize..10_000usize,
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();

                rt.block_on(async move {
                    let b0_outcomes: Arc<Vec<PipelineItemOutcome>> =
                        Arc::new(clients.iter().map(|(_, o, _)| *o).collect());
                    let b1_outcomes: Arc<Vec<PipelinePeerOutcome>> =
                        Arc::new(clients.iter().map(|(_, _, p)| *p).collect());

                    let b0_map = Arc::clone(&b0_outcomes);
                    let (p0, b0_accepts, _b0_cmds, b0_fatals) =
                        spawn_pipeline_script_server(move |kind, msg_id| {
                            let idx = msg_id
                                .split('-')
                                .nth(1)
                                .and_then(|s| s.parse::<usize>().ok())
                                .unwrap_or(0);
                            match b0_map.get(idx).copied().unwrap_or(PipelineItemOutcome::Missing430)
                            {
                                PipelineItemOutcome::Hit => (hit_reply_for_kind(kind), false),
                                PipelineItemOutcome::Missing430 => {
                                    (b"430 No such article\r\n", false)
                                }
                                PipelineItemOutcome::CleanRefusal451 => {
                                    (b"451 Local error in processing\r\n", false)
                                }
                                PipelineItemOutcome::CleanRefusal500 => {
                                    (b"500 Temporary error\r\n", false)
                                }
                                PipelineItemOutcome::SessionFatal480 => {
                                    (b"480 Authentication required\r\n", true)
                                }
                                PipelineItemOutcome::SessionFatal502 => {
                                    (b"502 Access denied\r\n", true)
                                }
                            }
                        })
                        .await;

                    let b1_map = Arc::clone(&b1_outcomes);
                    let (p1, _b1_accepts, _b1_cmds, _) =
                        spawn_pipeline_script_server(move |kind, msg_id| {
                            let idx = msg_id
                                .split('-')
                                .nth(1)
                                .and_then(|s| s.parse::<usize>().ok())
                                .unwrap_or(0);
                            match b1_map.get(idx).copied().unwrap_or(PipelinePeerOutcome::Missing430)
                            {
                                PipelinePeerOutcome::Hit => (hit_reply_for_kind(kind), false),
                                PipelinePeerOutcome::Missing430 => {
                                    (b"430 No such article\r\n", false)
                                }
                                PipelinePeerOutcome::CleanRefusal451 => {
                                    (b"451 Peer refused\r\n", false)
                                }
                            }
                        })
                        .await;

                    let (p2, _b2_accepts, b2_cmds, _) =
                        spawn_pipeline_script_server(|kind, _| (hit_reply_for_kind(kind), false))
                            .await;

                    let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                    let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                        .max_connections(1)
                        .build()
                        .unwrap();
                    prov0.checkout_connection_guard().await.unwrap().release();
                    assert_eq!(b0_accepts.load(Ordering::SeqCst), 1);

                    let mut router =
                        BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
                    router.add_backend_with_slot_and_queue(
                        ServerName::try_new("t0-pw-0".to_string()).unwrap(),
                        prov0.clone(),
                        0,
                        AvailabilitySlot::new(0).unwrap(),
                        Some(Arc::new(crate::router::backend_queue::BackendQueue::new(
                            1, 4, 16,
                        ))),
                    );
                    let backup_slot = if has_peer {
                        router.add_backend_with_slot_and_queue(
                            ServerName::try_new("t0-pw-1".to_string()).unwrap(),
                            DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                                .max_connections(1)
                                .build()
                                .unwrap(),
                            0,
                            AvailabilitySlot::new(1).unwrap(),
                            Some(Arc::new(crate::router::backend_queue::BackendQueue::new(
                                1, 4, 16,
                            ))),
                        );
                        2
                    } else {
                        1
                    };
                    router.add_backend_with_slot(
                        ServerName::try_new("t1-backup".to_string()).unwrap(),
                        DeadpoolConnectionProvider::builder("127.0.0.1", p2)
                            .max_connections(1)
                            .build()
                            .unwrap(),
                        1,
                        AvailabilitySlot::new(backup_slot).unwrap(),
                    );
                    let router = Arc::new(router);
                    let active_clients = Arc::new(AtomicUsize::new(16));

                    let mut tasks = Vec::new();
                    for (idx, &(verb, _, _)) in clients.iter().enumerate() {
                        let router = Arc::clone(&router);
                        let cache = Arc::clone(&cache);
                        let active_clients = Arc::clone(&active_clients);
                        tasks.push(async move {
                            let addr: SocketAddr =
                                format!("127.0.0.1:{}", 19600 + idx).parse().unwrap();
                            let session = ClientSession::builder(
                                ClientAddress::from(addr),
                                BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                                Arc::new(AuthHandler::new(None, None).unwrap()),
                                MetricsCollector::new(backup_slot + 1),
                            )
                            .with_cache(cache)
                            .with_active_clients(active_clients)
                            .build();

                            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                            let client_stream =
                                TcpStream::connect(listener.local_addr().unwrap())
                                    .await
                                    .unwrap();
                            let (proxy_side, _) = listener.accept().await.unwrap();
                            let (_pr, pw) = proxy_side.into_split();
                            let (cr, _cw) = client_stream.into_split();
                            let mut client_writer = crate::session::ClientWriter::new(pw);

                            let raw = format!("{} <pl-{idx}-{seed}@example.com>\r\n", verb.as_str());
                            let mut request = RequestContext::parse(raw.as_bytes()).unwrap();
                            let mut backend_connection = None;
                            let mut c2b = ClientToBackendBytes::zero();
                            let mut b2c = BackendToClientBytes::zero();
                            let mut transfer_mode = PassthroughTransferMode::Buffered;

                            session
                                .route_and_execute_request(
                                    router,
                                    &mut request,
                                    RequestExecutionIo {
                                        client_writer: &mut client_writer,
                                        backend_connection: &mut backend_connection,
                                        client_to_backend_bytes: &mut c2b,
                                        backend_to_client_bytes: &mut b2c,
                                        transfer_mode: &mut transfer_mode,
                                    },
                                )
                                .await
                                .unwrap();
                            if let Some(lease) = backend_connection.take() {
                                lease.complete_success();
                            }
                            drop(client_writer);

                            let mut reader = BufReader::new(cr);
                            let mut line = String::new();
                            reader.read_line(&mut line).await.unwrap();
                            StatusCode::parse(line.as_bytes()).unwrap().as_u16()
                        });
                    }

                    let got_codes = futures::future::join_all(tasks).await;
                    let any_session_fatal_sent = b0_fatals.load(Ordering::SeqCst) > 0;
                    let mut any_legit_tier1 = false;

                    for (idx, &(verb, b0_out, b1_out)) in clients.iter().enumerate() {
                        let got = got_codes[idx];
                        let success = verb.success_status();
                        assert!(
                            got == success
                                || got == crate::protocol::codes::INTERNAL_FAULT,
                            "client {idx} leaked raw refusal or unexpected status {got} (clients={clients:?}, has_peer={has_peer})"
                        );

                        let b0_hit = b0_out == PipelineItemOutcome::Hit;
                        let b1_hit = has_peer && b1_out == PipelinePeerOutcome::Hit;
                        let b0_missing = b0_out == PipelineItemOutcome::Missing430;
                        let b1_missing = !has_peer || b1_out == PipelinePeerOutcome::Missing430;

                        if b1_hit || (b0_hit && !any_session_fatal_sent) {
                            assert_eq!(
                                got, success,
                                "client {idx} with healthy hitting tier-0 backend must succeed"
                            );
                        } else if b0_hit {
                            // A sibling on b0 triggered a session-fatal error, which may abort an
                            // in-flight sibling on b0 as BackendRetryable -> 403 if b1 misses.
                            assert!(
                                got == success
                                    || got == crate::protocol::codes::INTERNAL_FAULT
                            );
                        } else if b0_missing && b1_missing {
                            any_legit_tier1 = true;
                            if any_session_fatal_sent {
                                assert!(
                                    got == success
                                        || got == crate::protocol::codes::INTERNAL_FAULT
                                );
                            } else {
                                assert_eq!(got, success);
                            }
                        } else {
                            assert_eq!(
                                got,
                                crate::protocol::codes::INTERNAL_FAULT,
                                "tier blocked by refusal must reply 403 (never 430 or raw refusal)"
                            );
                        }
                    }

                    if !any_legit_tier1 {
                        assert_eq!(
                            b2_cmds.load(Ordering::SeqCst),
                            0,
                            "tier-1 backup must never be contacted without all tier-0 430s"
                        );
                    }

                    cache.sync().await;
                    let slot0_bit = AvailabilitySlot::new(0).unwrap().bit();
                    let slot1_bit = AvailabilitySlot::new(1).unwrap().bit();
                    for (idx, &(_, b0_out, b1_out)) in clients.iter().enumerate() {
                        let msg_id =
                            MessageId::new(format!("<pl-{idx}-{seed}@example.com>")).unwrap();
                        let bits = cache
                            .get(&msg_id)
                            .await
                            .map_or(0usize, |e| e.availability().missing_bits());
                        if b0_out.is_refusal() {
                            assert_eq!(
                                bits & slot0_bit,
                                0,
                                "refusal {:?} on b0 must never record 430 bit",
                                b0_out
                            );
                        }
                        if has_peer && b1_out == PipelinePeerOutcome::CleanRefusal451 {
                            assert_eq!(
                                bits & slot1_bit,
                                0,
                                "refusal on b1 must never record 430 bit"
                            );
                        }
                    }

                    router.shutdown_pipeline_queues();
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    prov0.checkout_connection_guard().await.unwrap().release();
                    if any_session_fatal_sent {
                        assert!(
                            b0_accepts.load(Ordering::SeqCst) >= 2,
                            "session-fatal refusal in pipeline worker must retire b0 connection"
                        );
                    } else if clients.iter().all(|(_, o, _)| !o.is_session_fatal()) {
                        assert_eq!(
                            b0_accepts.load(Ordering::SeqCst),
                            1,
                            "non-fatal pipeline worker burst must keep warmed b0 connection alive"
                        );
                    }
                });
            }
        }

        #[tokio::test]
        async fn withheld_430_records_backend_bytes_without_charging_user_on_direct_and_pipeline_retry()
         {
            let reply_430 = b"430 No such article on primary\r\n";
            let reply_222 = b"222 0 <withheld-430@example.com> body\r\npayload\r\n.\r\n";
            let raw_cmd = b"BODY <withheld-430@example.com>\r\n";

            for use_pipeline in [false, true] {
                let (p0, _, _) = spawn_fixed_reply_server(reply_430).await;
                let (p1, _, _) = spawn_fixed_reply_server(reply_222).await;

                let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                    .max_connections(1)
                    .build()
                    .unwrap();
                let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                    .max_connections(1)
                    .build()
                    .unwrap();

                let mut router =
                    BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
                let q0 = use_pipeline
                    .then(|| Arc::new(crate::router::backend_queue::BackendQueue::new(1, 4, 16)));
                let q1 = use_pipeline
                    .then(|| Arc::new(crate::router::backend_queue::BackendQueue::new(1, 4, 16)));
                router.add_backend_with_slot_and_queue(
                    ServerName::try_new("b0-miss".to_string()).unwrap(),
                    prov0,
                    0,
                    AvailabilitySlot::new(0).unwrap(),
                    q0,
                );
                router.add_backend_with_slot_and_queue(
                    ServerName::try_new("b1-hit".to_string()).unwrap(),
                    prov1,
                    0,
                    AvailabilitySlot::new(1).unwrap(),
                    q1,
                );
                let router = Arc::new(router);

                let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                let metrics = MetricsCollector::new(2);
                let active_clients = Arc::new(AtomicUsize::new(if use_pipeline { 8 } else { 1 }));
                let session = ClientSession::builder(
                    ClientAddress::from("127.0.0.1:19810".parse::<SocketAddr>().unwrap()),
                    BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                    Arc::new(AuthHandler::new(None, None).unwrap()),
                    metrics.clone(),
                )
                .with_cache(Arc::clone(&cache))
                .with_active_clients(active_clients)
                .build();

                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                    .await
                    .unwrap();
                let (proxy_side, _) = listener.accept().await.unwrap();
                let (_pr, pw) = proxy_side.into_split();
                let (cr, _cw) = client_stream.into_split();
                let mut client_writer = crate::session::ClientWriter::new(pw);

                let mut request = RequestContext::parse(raw_cmd).unwrap();
                let mut backend_connection = None;
                let mut c2b = ClientToBackendBytes::zero();
                let mut b2c = BackendToClientBytes::zero();
                let mut transfer_mode = PassthroughTransferMode::Buffered;

                session
                    .route_and_execute_request(
                        Arc::clone(&router),
                        &mut request,
                        RequestExecutionIo {
                            client_writer: &mut client_writer,
                            backend_connection: &mut backend_connection,
                            client_to_backend_bytes: &mut c2b,
                            backend_to_client_bytes: &mut b2c,
                            transfer_mode: &mut transfer_mode,
                        },
                    )
                    .await
                    .unwrap();
                if let Some(lease) = backend_connection.take() {
                    lease.complete_success();
                }
                drop(client_writer);

                let mut reader = BufReader::new(cr);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert_eq!(StatusCode::parse(line.as_bytes()).unwrap().as_u16(), 222);

                let snapshot = metrics.snapshot(None);
                // Backend 0 returned withheld 430: 1 command, exact request + 430 reply bytes, 1 4xx.
                assert_eq!(snapshot.backend_stats[0].total_commands.get(), 1);
                assert_eq!(
                    snapshot.backend_stats[0].bytes_sent.as_u64(),
                    raw_cmd.len() as u64,
                    "use_pipeline={use_pipeline}"
                );
                assert_eq!(
                    snapshot.backend_stats[0].bytes_received.as_u64(),
                    reply_430.len() as u64,
                    "use_pipeline={use_pipeline}"
                );
                assert_eq!(snapshot.backend_stats[0].errors_4xx.get(), 1);

                // Backend 1 served 222: 1 command, exact request + 222 reply bytes.
                assert_eq!(snapshot.backend_stats[1].total_commands.get(), 1);
                assert_eq!(
                    snapshot.backend_stats[1].bytes_sent.as_u64(),
                    raw_cmd.len() as u64
                );
                assert_eq!(
                    snapshot.backend_stats[1].bytes_received.as_u64(),
                    reply_222.len() as u64
                );

                // User receives only the delivered 222 exchange bytes, zero bytes for the withheld 430.
                let anon = snapshot
                    .user_stats
                    .iter()
                    .find(|u| u.username == crate::constants::user::ANONYMOUS)
                    .expect("anonymous user stats present");
                assert_eq!(
                    anon.bytes_sent.as_u64(),
                    raw_cmd.len() as u64,
                    "withheld 430 must not charge user sent bytes (use_pipeline={use_pipeline})"
                );
                assert_eq!(
                    anon.bytes_received.as_u64(),
                    reply_222.len() as u64,
                    "withheld 430 must not charge user received bytes (use_pipeline={use_pipeline})"
                );
                assert_eq!(
                    anon.total_commands.get(),
                    1,
                    "withheld 430 + peer 222 retry must count exactly 1 user command (use_pipeline={use_pipeline})"
                );

                router.shutdown_pipeline_queues();
            }
        }

        #[tokio::test]
        async fn authenticated_per_command_counts_each_client_command_once_across_all_paths() {
            let reply_430 = b"430 No such article\r\n";
            let reply_451 = b"451 Local error\r\n";
            let reply_pc_stat_223 = b"223 0 <pc-hit@example.com> status\r\n";
            let reply_retry_stat_223 = b"223 0 <retry-stat@example.com> status\r\n";
            let reply_retry_body_222 =
                b"222 0 <retry-stat@example.com> body\r\npayload-data\r\n.\r\n";
            let reply_cache_body_222 =
                b"222 0 <cache-fill@example.com> body\r\npayload-data\r\n.\r\n";

            // b0: returns 430 for <retry-stat> (forcing retry onto b1 with stat_missing),
            //     451 for <local-503>, 223 for <pc-hit> (precheck STAT), 222 for <cache-fill>.
            let (p0, _, _, _) =
                spawn_pipeline_script_server(move |kind, msg_id| match (kind, msg_id) {
                    (crate::protocol::RequestKind::Stat, "<pc-hit@example.com>") => {
                        (reply_pc_stat_223, false)
                    }
                    (_, "<retry-stat@example.com>") => (reply_430, false),
                    (_, "<local-503@example.com>") => (reply_451, false),
                    (_, "<cache-fill@example.com>") => (reply_cache_body_222, false),
                    _ => (reply_430, false),
                })
                .await;

            // b1 (stat_missing=true): answers STAT 223 then BODY 222 for <retry-stat>,
            //     451 for <local-503>, 430 for others.
            let (p1, _, _, _) =
                spawn_pipeline_script_server(move |kind, msg_id| match (kind, msg_id) {
                    (crate::protocol::RequestKind::Stat, "<retry-stat@example.com>") => {
                        (reply_retry_stat_223, false)
                    }
                    (crate::protocol::RequestKind::Body, "<retry-stat@example.com>") => {
                        (reply_retry_body_222, false)
                    }
                    (_, "<local-503@example.com>") => (reply_451, false),
                    _ => (reply_430, false),
                })
                .await;

            let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                .max_connections(2)
                .build()
                .unwrap();
            let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                .max_connections(2)
                .stat_missing(true)
                .build()
                .unwrap();

            let mut router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            router.add_backend_with_slot(
                ServerName::try_new("u-b0".to_string()).unwrap(),
                prov0,
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            router.add_backend_with_slot(
                ServerName::try_new("u-b1".to_string()).unwrap(),
                prov1,
                0,
                AvailabilitySlot::new(1).unwrap(),
            );
            let router = Arc::new(router);

            let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
            let metrics = MetricsCollector::new(2);
            let session = ClientSession::builder(
                ClientAddress::from("127.0.0.1:19820".parse::<SocketAddr>().unwrap()),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                metrics.clone(),
            )
            .with_cache(Arc::clone(&cache))
            .with_adaptive_precheck(true)
            .build();
            assert!(session.set_username("alice".to_string()).is_new());

            let alice_totals = |metrics: &MetricsCollector| -> (u64, u64, u64) {
                let snap = metrics.snapshot(None);
                snap.user_stats
                    .iter()
                    .find(|u| u.username == "alice")
                    .map_or((0, 0, 0), |u| {
                        (
                            u.total_commands.get(),
                            u.bytes_sent.as_u64(),
                            u.bytes_received.as_u64(),
                        )
                    })
            };

            let run_one = |cmd: &'static [u8]| {
                let router = Arc::clone(&router);
                let session = &session;
                async move {
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                        .await
                        .unwrap();
                    let (proxy_side, _) = listener.accept().await.unwrap();
                    let (_pr, pw) = proxy_side.into_split();
                    let (cr, _cw) = client_stream.into_split();
                    let mut client_writer = crate::session::ClientWriter::new(pw);

                    let mut request = RequestContext::parse(cmd).unwrap();
                    let kind = request.kind();
                    let mut backend_connection = None;
                    let mut c2b = ClientToBackendBytes::zero();
                    let mut b2c = BackendToClientBytes::zero();
                    let mut transfer_mode = PassthroughTransferMode::Buffered;
                    session
                        .route_and_execute_request(
                            router,
                            &mut request,
                            RequestExecutionIo {
                                client_writer: &mut client_writer,
                                backend_connection: &mut backend_connection,
                                client_to_backend_bytes: &mut c2b,
                                backend_to_client_bytes: &mut b2c,
                                transfer_mode: &mut transfer_mode,
                            },
                        )
                        .await
                        .unwrap();
                    if let Some(lease) = backend_connection.take() {
                        lease.complete_success();
                    }
                    drop(client_writer);

                    let mut cr = cr;
                    let reply = crate::session::multiline_framing::TestResponseReader::new()
                        .read_response(&mut cr, kind)
                        .await
                        .unwrap();
                    let code = StatusCode::parse(reply.as_bytes()).unwrap().as_u16();
                    (code, reply.len() as u64)
                }
            };

            let mut expected_cmds = 0u64;
            let mut expected_sent = 0u64;
            let mut expected_recv = 0u64;

            // 1. Failed provider (b0 430) + internal foreground STAT probe (b1 223) + fetch (b1 222)
            let cmd_retry_stat = b"BODY <retry-stat@example.com>\r\n";
            let (code, delivered) = run_one(cmd_retry_stat).await;
            assert_eq!(code, 222);
            expected_cmds += 1;
            expected_sent += cmd_retry_stat.len() as u64;
            expected_recv += delivered;
            assert_eq!(
                alice_totals(&metrics),
                (expected_cmds, expected_sent, expected_recv),
                "430 retry + internal STAT + BODY fetch must count exactly 1 user command and delivered bytes"
            );

            // 2. Populate cache, then serve a cache hit (0 backend commands, +1 user command)
            let cmd_cache = b"BODY <cache-fill@example.com>\r\n";
            let (code, delivered) = run_one(cmd_cache).await;
            assert_eq!(code, 222);
            expected_cmds += 1;
            expected_sent += cmd_cache.len() as u64;
            expected_recv += delivered;
            assert_eq!(
                alice_totals(&metrics),
                (expected_cmds, expected_sent, expected_recv)
            );
            let cache_fill_id = MessageId::new("<cache-fill@example.com>".to_string()).unwrap();
            let fill_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            loop {
                cache.sync().await;
                if cache.get(&cache_fill_id).await.is_some_and(|entry| {
                    entry
                        .cached_response_for(
                            crate::protocol::RequestKind::Body,
                            "<cache-fill@example.com>",
                        )
                        .is_some()
                }) {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < fill_deadline,
                    "timed out waiting for detached cache upsert of <cache-fill@example.com>"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let backend_cmds_before_cache_hit: u64 = metrics
                .snapshot(None)
                .backend_stats
                .iter()
                .map(|b| b.total_commands.get())
                .sum();

            let (code, delivered) = run_one(cmd_cache).await;
            assert_eq!(code, 222);
            expected_cmds += 1;
            expected_sent += cmd_cache.len() as u64;
            expected_recv += delivered;
            assert_eq!(
                alice_totals(&metrics),
                (expected_cmds, expected_sent, expected_recv),
                "cache hit must count 1 user command and delivered downstream bytes"
            );
            let backend_cmds_after_cache_hit: u64 = metrics
                .snapshot(None)
                .backend_stats
                .iter()
                .map(|b| b.total_commands.get())
                .sum();
            assert_eq!(backend_cmds_after_cache_hit, backend_cmds_before_cache_hit);

            // 3. Adaptive precheck hit (STAT 223)
            let cmd_precheck = b"STAT <pc-hit@example.com>\r\n";
            let (code, delivered) = run_one(cmd_precheck).await;
            assert_eq!(code, 223);
            expected_cmds += 1;
            expected_sent += cmd_precheck.len() as u64;
            expected_recv += delivered;
            assert_eq!(
                alice_totals(&metrics),
                (expected_cmds, expected_sent, expected_recv),
                "adaptive precheck hit must count 1 user command and delivered downstream bytes"
            );

            // 4. Local 430 (all backends cached missing)
            let cmd_local_430 = b"BODY <all-missing@example.com>\r\n";
            let missing_id = MessageId::new("<all-missing@example.com>".to_string()).unwrap();
            cache
                .record_availability_missing(missing_id.clone(), AvailabilitySlot::new(0).unwrap())
                .await;
            cache
                .record_availability_missing(missing_id, AvailabilitySlot::new(1).unwrap())
                .await;
            cache.sync().await;
            let (code, delivered) = run_one(cmd_local_430).await;
            assert_eq!(code, 430);
            expected_cmds += 1;
            expected_sent += cmd_local_430.len() as u64;
            expected_recv += delivered;
            assert_eq!(
                alice_totals(&metrics),
                (expected_cmds, expected_sent, expected_recv),
                "local 430 must count 1 user command and delivered downstream bytes"
            );

            // 5. Local 403 (all tier-0 providers refuse with 451)
            let cmd_local_503 = b"BODY <local-503@example.com>\r\n";
            let (code, delivered) = run_one(cmd_local_503).await;
            assert_eq!(code, crate::protocol::codes::INTERNAL_FAULT);
            expected_cmds += 1;
            expected_sent += cmd_local_503.len() as u64;
            expected_recv += delivered;
            assert_eq!(
                alice_totals(&metrics),
                (expected_cmds, expected_sent, expected_recv),
                "local 403 after refusals must count 1 user command and delivered downstream bytes"
            );
        }

        #[derive(Clone, Copy, Debug)]
        enum RefreshCacheMode {
            Availability,
            Memory,
            Hybrid,
        }

        #[derive(Clone, Copy, Debug)]
        enum RefreshIdState {
            Fresh,
            Replayed,
        }

        async fn build_refresh_test_cache(
            mode: RefreshCacheMode,
            id_state: RefreshIdState,
            msg: &str,
        ) -> (Arc<UnifiedCache>, Option<tempfile::TempDir>) {
            use crate::cache::{AvailabilityLayout, HybridCacheConfig, ttl};
            use crate::config::CompressionCodec;

            let msg_id = MessageId::from_borrowed(msg).unwrap();
            let head_payload = format!("221 0 {msg}\r\nSubject: cached\r\n\r\n.\r\n");

            match mode {
                RefreshCacheMode::Availability => {
                    let cache = Arc::new(UnifiedCache::availability(Duration::from_secs(60)));
                    if matches!(id_state, RefreshIdState::Replayed) {
                        // Seed another ID so the index is already populated.
                        let other = MessageId::from_borrowed("<other-seed@example.com>").unwrap();
                        cache
                            .record_availability_missing(other, AvailabilitySlot::new(0).unwrap())
                            .await;
                    }
                    (cache, None)
                }
                RefreshCacheMode::Memory => {
                    let cache = Arc::new(UnifiedCache::memory(512 * 1024, Duration::from_secs(60)));
                    if matches!(id_state, RefreshIdState::Replayed) {
                        cache
                            .upsert_test_response(
                                msg_id,
                                head_payload.into_bytes(),
                                BackendId::from_index(1),
                                ttl::CacheTier::new(0),
                            )
                            .await;
                        cache.sync().await;
                    }
                    (cache, None)
                }
                RefreshCacheMode::Hybrid => {
                    let dir = tempfile::tempdir().unwrap();
                    let layout = AvailabilityLayout::synthetic(3);
                    let config = HybridCacheConfig {
                        memory_capacity: 512 * 1024,
                        disk_capacity: 4 * 1024 * 1024,
                        disk_path: dir.path().to_path_buf(),
                        ttl: Duration::from_secs(60),
                        compression: CompressionCodec::None,
                        shards: 1,
                    };
                    if matches!(id_state, RefreshIdState::Replayed) {
                        let writer =
                            UnifiedCache::hybrid_disk_for_test(config.clone(), layout.clone())
                                .await
                                .unwrap();
                        writer
                            .upsert_test_response(
                                msg_id,
                                head_payload.into_bytes(),
                                BackendId::from_index(1),
                                ttl::CacheTier::new(0),
                            )
                            .await;
                        writer.close().await.unwrap();
                    }
                    let cache = Arc::new(
                        UnifiedCache::hybrid_disk_for_test(config, layout)
                            .await
                            .unwrap(),
                    );
                    (cache, Some(dir))
                }
            }
        }

        async fn spawn_delayed_stat_and_body_server(
            stat_delay: Duration,
            stat_reply: &'static [u8],
            body_reply: &'static [u8],
            stat_count: Arc<AtomicUsize>,
            body_count: Arc<AtomicUsize>,
        ) -> u16 {
            use crate::protocol::RequestKind;
            use tokio::io::AsyncReadExt;

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let stat_count = Arc::clone(&stat_count);
                    let body_count = Arc::clone(&body_count);
                    tokio::spawn(async move {
                        let _ = stream.write_all(b"200 ready\r\n").await;
                        let mut buf = [0u8; 512];
                        let mut pending = Vec::new();
                        while let Ok(n) = stream.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            pending.extend_from_slice(&buf[..n]);
                            while let Some(pos) = memchr::memmem::find(&pending, b"\r\n") {
                                let line: Vec<u8> = pending.drain(..pos + 2).collect();
                                let kind = RequestContext::parse(&line).map(|r| r.kind());
                                match kind {
                                    Some(RequestKind::Stat) => {
                                        stat_count.fetch_add(1, Ordering::SeqCst);
                                        if !stat_delay.is_zero() {
                                            tokio::time::sleep(stat_delay).await;
                                        }
                                        if stream.write_all(stat_reply).await.is_err() {
                                            return;
                                        }
                                    }
                                    Some(RequestKind::Body | RequestKind::Article) => {
                                        body_count.fetch_add(1, Ordering::SeqCst);
                                        if stream.write_all(body_reply).await.is_err() {
                                            return;
                                        }
                                    }
                                    Some(RequestKind::Date) => {
                                        if stream
                                            .write_all(b"111 20260526120000\r\n")
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    Some(RequestKind::Quit) => {
                                        let _ = stream.write_all(b"205 Goodbye\r\n").await;
                                        return;
                                    }
                                    _ => {
                                        if stream.write_all(b"200 OK\r\n").await.is_err() {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
            });
            port
        }

        #[tokio::test]
        async fn retry_backpressure_refreshes_delayed_detached_430_across_all_cache_modes() {
            use crate::cache::CacheStatsProvider;

            for mode in [
                RefreshCacheMode::Availability,
                RefreshCacheMode::Memory,
                RefreshCacheMode::Hybrid,
            ] {
                for id_state in [RefreshIdState::Fresh, RefreshIdState::Replayed] {
                    let msg = "<retry-refresh-detached@example.com>";
                    let (cache, _dir) = build_refresh_test_cache(mode, id_state, msg).await;

                    let b0_stat = Arc::new(AtomicUsize::new(0));
                    let b0_body = Arc::new(AtomicUsize::new(0));
                    let b1_stat = Arc::new(AtomicUsize::new(0));
                    let b1_body = Arc::new(AtomicUsize::new(0));
                    let b2_stat = Arc::new(AtomicUsize::new(0));
                    let b2_body = Arc::new(AtomicUsize::new(0));

                    let p0 = spawn_delayed_stat_and_body_server(
                        Duration::ZERO,
                        b"430 No such article\r\n",
                        b"430 No such article\r\n",
                        Arc::clone(&b0_stat),
                        Arc::clone(&b0_body),
                    )
                    .await;
                    let p1 = spawn_delayed_stat_and_body_server(
                        Duration::ZERO,
                        b"430 No such article\r\n",
                        b"430 No such article\r\n",
                        Arc::clone(&b1_stat),
                        Arc::clone(&b1_body),
                    )
                    .await;
                    let p2 = spawn_delayed_stat_and_body_server(
                        Duration::from_millis(45),
                        b"430 No such article\r\n",
                        b"430 No such article\r\n",
                        Arc::clone(&b2_stat),
                        Arc::clone(&b2_body),
                    )
                    .await;

                    let mut router = BackendSelector::with_strategy(
                        BackendSelectionStrategy::WeightedRoundRobin,
                    );
                    let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                        .max_connections(2)
                        .stat_missing(true)
                        .build()
                        .unwrap();
                    let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                        .max_connections(1)
                        .build()
                        .unwrap();
                    let prov2 = DeadpoolConnectionProvider::builder("127.0.0.1", p2)
                        .max_connections(2)
                        .stat_missing(true)
                        .build()
                        .unwrap();
                    // Warm two idle connections on Tier-1 backup so SpareIdleOnly detached STAT runs.
                    let warm_a = prov2.checkout_connection_guard().await.unwrap();
                    let warm_b = prov2.checkout_connection_guard().await.unwrap();
                    warm_a.release();
                    warm_b.release();

                    let queue1 = Arc::new(crate::router::backend_queue::BackendQueue::new(1, 1, 8));
                    router.add_backend_with_slot(
                        ServerName::try_new("t0-fast-430".to_string()).unwrap(),
                        prov0,
                        0,
                        AvailabilitySlot::new(0).unwrap(),
                    );
                    router.add_backend_with_slot_and_queue(
                        ServerName::try_new("t0-bp-430".to_string()).unwrap(),
                        prov1,
                        0,
                        AvailabilitySlot::new(1).unwrap(),
                        Some(Arc::clone(&queue1)),
                    );
                    router.add_backend_with_slot(
                        ServerName::try_new("t1-detached-430".to_string()).unwrap(),
                        prov2,
                        1,
                        AvailabilitySlot::new(2).unwrap(),
                    );
                    let router = Arc::new(router);

                    // Hold pending guards on Tier-0 backend 1 so the retry loop hits multiple
                    // pipeline BackpressureDelay iterations until the detached Tier-1 STAT
                    // actually publishes its 430 into the availability refresh index.
                    let held_guards: Vec<_> = (0..4)
                        .map(|_| {
                            BackendSelector::guard_for_manual_backend(
                                Arc::clone(&router),
                                BackendId::from_index(1),
                            )
                        })
                        .collect();
                    let releaser_cache = Arc::clone(&cache);
                    let releaser = tokio::spawn(async move {
                        let slot2 = AvailabilitySlot::new(2).unwrap();
                        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                        loop {
                            let published = releaser_cache
                                .availability_for_request_message_id(msg)
                                .is_some_and(|avail| !avail.should_try_slot(slot2));
                            if published || tokio::time::Instant::now() >= deadline {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        // Allow at least one backpressure iteration after publication before release.
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        drop(held_guards);
                    });

                    let session = ClientSession::builder(
                        ClientAddress::from("127.0.0.1:19850".parse::<SocketAddr>().unwrap()),
                        BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                        Arc::new(AuthHandler::new(None, None).unwrap()),
                        MetricsCollector::new(3),
                    )
                    .with_cache(Arc::clone(&cache))
                    .with_active_clients(Arc::new(AtomicUsize::new(8)))
                    .build();

                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let client = TcpStream::connect(listener.local_addr().unwrap())
                        .await
                        .unwrap();
                    let (proxy_side, _) = listener.accept().await.unwrap();
                    let (_pr, pw) = proxy_side.into_split();
                    let (mut client_read, _cw) = client.into_split();
                    let mut client_writer = crate::session::ClientWriter::new(pw);
                    let cmd = format!("BODY {msg}\r\n");
                    let mut request = RequestContext::parse(cmd.as_bytes()).unwrap();
                    let mut backend_connection = None;
                    let mut c2b = ClientToBackendBytes::zero();
                    let mut b2c = BackendToClientBytes::zero();
                    let mut transfer_mode = PassthroughTransferMode::Buffered;

                    let disk_before = cache.display_stats().disk;
                    session
                        .route_and_execute_request(
                            Arc::clone(&router),
                            &mut request,
                            RequestExecutionIo {
                                client_writer: &mut client_writer,
                                backend_connection: &mut backend_connection,
                                client_to_backend_bytes: &mut c2b,
                                backend_to_client_bytes: &mut b2c,
                                transfer_mode: &mut transfer_mode,
                            },
                        )
                        .await
                        .unwrap();
                    releaser.await.unwrap();
                    if let Some(lease) = backend_connection.take() {
                        lease.complete_success();
                    }
                    drop(client_writer);

                    let reply = crate::session::multiline_framing::TestResponseReader::new()
                        .read_response(&mut client_read, request.kind())
                        .await
                        .unwrap();
                    assert_eq!(
                        StatusCode::parse(reply.as_bytes()).unwrap().as_u16(),
                        430,
                        "mode={mode:?} id_state={id_state:?}: all backends confirmed 430"
                    );
                    assert_eq!(
                        b1_stat.load(Ordering::SeqCst) + b1_body.load(Ordering::SeqCst),
                        1,
                        "mode={mode:?} id_state={id_state:?}: tier-0 sibling must still be checked before concluding 430"
                    );
                    assert_eq!(
                        b2_stat.load(Ordering::SeqCst),
                        1,
                        "mode={mode:?} id_state={id_state:?}: detached backup STAT must run once without repeat STAT"
                    );
                    assert_eq!(
                        b2_body.load(Ordering::SeqCst),
                        0,
                        "mode={mode:?} id_state={id_state:?}: backup BODY must be skipped once detached 430 is refreshed"
                    );

                    let (hits, misses, disk_hits) = cache.lookup_counts();
                    match (mode, id_state) {
                        (RefreshCacheMode::Availability, _) => {
                            assert_eq!(
                                (hits, misses, disk_hits),
                                (0, 1, 0),
                                "availability mode must count only the single initial lookup"
                            );
                        }
                        (RefreshCacheMode::Memory, RefreshIdState::Fresh) => {
                            assert_eq!(
                                (hits, misses, disk_hits),
                                (0, 1, 0),
                                "fresh memory retries must count only the single initial lookup"
                            );
                        }
                        (RefreshCacheMode::Memory, RefreshIdState::Replayed) => {
                            assert_eq!(
                                (hits, misses, disk_hits),
                                (1, 0, 0),
                                "replayed memory retries must not reload cached HEAD payload"
                            );
                        }
                        (RefreshCacheMode::Hybrid, RefreshIdState::Fresh) => {
                            assert_eq!(
                                (hits, misses, disk_hits),
                                (0, 1, 0),
                                "fresh hybrid retries must not read disk or distort counters"
                            );
                            let disk_after = cache.display_stats().disk.unwrap();
                            let disk_before = disk_before.unwrap();
                            assert_eq!(
                                disk_after.read_ios, disk_before.read_ios,
                                "fresh hybrid retries must perform zero additional foyer disk reads"
                            );
                            assert_eq!(
                                disk_after.bytes_read, disk_before.bytes_read,
                                "fresh hybrid retries must read zero additional bytes from disk"
                            );
                        }
                        (RefreshCacheMode::Hybrid, RefreshIdState::Replayed) => {
                            assert_eq!(
                                (hits, misses, disk_hits),
                                (1, 0, 1),
                                "replayed hybrid retries must read disk only on the single initial lookup"
                            );
                            let disk_after = cache.display_stats().disk.unwrap();
                            let disk_before = disk_before.unwrap();
                            assert_eq!(
                                disk_after.read_ios - disk_before.read_ios,
                                1,
                                "replayed hybrid retries must perform exactly one foyer disk read (the initial lookup)"
                            );
                        }
                    }

                    cache.close().await.unwrap();
                }
            }
        }

        #[tokio::test]
        async fn retry_backpressure_picks_up_concurrent_430_and_shared_slot_without_probes() {
            for mode in [
                RefreshCacheMode::Availability,
                RefreshCacheMode::Memory,
                RefreshCacheMode::Hybrid,
            ] {
                let msg = "<concurrent-slot-refresh@example.com>";
                let (cache, _dir) =
                    build_refresh_test_cache(mode, RefreshIdState::Fresh, msg).await;

                let b0_body = Arc::new(AtomicUsize::new(0));
                let b1_body = Arc::new(AtomicUsize::new(0));
                let b2_body = Arc::new(AtomicUsize::new(0));
                let unused_stat = Arc::new(AtomicUsize::new(0));

                let p0 = spawn_delayed_stat_and_body_server(
                    Duration::ZERO,
                    b"430 No such article\r\n",
                    b"430 No such article\r\n",
                    Arc::clone(&unused_stat),
                    Arc::clone(&b0_body),
                )
                .await;
                let p1 = spawn_delayed_stat_and_body_server(
                    Duration::ZERO,
                    b"430 No such article\r\n",
                    b"430 No such article\r\n",
                    Arc::clone(&unused_stat),
                    Arc::clone(&b1_body),
                )
                .await;
                let p2 = spawn_delayed_stat_and_body_server(
                    Duration::ZERO,
                    b"223 0 <concurrent-slot-refresh@example.com> status\r\n",
                    b"222 0 <concurrent-slot-refresh@example.com>\r\nfrom-backup\r\n.\r\n",
                    Arc::clone(&unused_stat),
                    Arc::clone(&b2_body),
                )
                .await;

                // Two Tier-0 backends share AvailabilitySlot 0; Tier-1 uses AvailabilitySlot 1.
                // stat_missing is OFF (no probes launched).
                let mut router =
                    BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
                let q0 = Arc::new(crate::router::backend_queue::BackendQueue::new(1, 1, 8));
                let q1 = Arc::new(crate::router::backend_queue::BackendQueue::new(1, 1, 8));
                router.add_backend_with_slot_and_queue(
                    ServerName::try_new("t0-shared-a".to_string()).unwrap(),
                    DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                        .max_connections(1)
                        .build()
                        .unwrap(),
                    0,
                    AvailabilitySlot::new(0).unwrap(),
                    Some(Arc::clone(&q0)),
                );
                router.add_backend_with_slot_and_queue(
                    ServerName::try_new("t0-shared-b".to_string()).unwrap(),
                    DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                        .max_connections(1)
                        .build()
                        .unwrap(),
                    0,
                    AvailabilitySlot::new(0).unwrap(),
                    Some(Arc::clone(&q1)),
                );
                router.add_backend_with_slot(
                    ServerName::try_new("t1-hit".to_string()).unwrap(),
                    DeadpoolConnectionProvider::builder("127.0.0.1", p2)
                        .max_connections(2)
                        .build()
                        .unwrap(),
                    1,
                    AvailabilitySlot::new(1).unwrap(),
                );
                let router = Arc::new(router);

                // Force BackpressureDelay on both Tier-0 backends.
                let _held: Vec<_> = [0usize, 1]
                    .into_iter()
                    .flat_map(|idx| {
                        let router = Arc::clone(&router);
                        (0..4).map(move |_| {
                            BackendSelector::guard_for_manual_backend(
                                Arc::clone(&router),
                                BackendId::from_index(idx),
                            )
                        })
                    })
                    .collect();

                let session = ClientSession::builder(
                    ClientAddress::from("127.0.0.1:19851".parse::<SocketAddr>().unwrap()),
                    BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                    Arc::new(AuthHandler::new(None, None).unwrap()),
                    MetricsCollector::new(3),
                )
                .with_cache(Arc::clone(&cache))
                .with_active_clients(Arc::new(AtomicUsize::new(8)))
                .build();

                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let client = TcpStream::connect(listener.local_addr().unwrap())
                    .await
                    .unwrap();
                let (proxy_side, _) = listener.accept().await.unwrap();
                let (_pr, pw) = proxy_side.into_split();
                let (mut client_read, _cw) = client.into_split();
                let mut client_writer = crate::session::ClientWriter::new(pw);
                let cmd = format!("BODY {msg}\r\n");
                let mut request = RequestContext::parse(cmd.as_bytes()).unwrap();
                let mut backend_connection = None;
                let mut c2b = ClientToBackendBytes::zero();
                let mut b2c = BackendToClientBytes::zero();
                let mut transfer_mode = PassthroughTransferMode::Buffered;

                // Record the concurrent 430 only after the initial cache lookup has missed
                // and routing has entered the backpressure wait.
                let cache_writer = Arc::clone(&cache);
                let writer_task = tokio::spawn(async move {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                    while cache_writer.lookup_counts().1 == 0
                        && tokio::time::Instant::now() < deadline
                    {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let msg_id = MessageId::from_borrowed(msg).unwrap();
                    cache_writer
                        .record_availability_missing(msg_id, AvailabilitySlot::new(0).unwrap())
                        .await;
                });

                session
                    .route_and_execute_request(
                        Arc::clone(&router),
                        &mut request,
                        RequestExecutionIo {
                            client_writer: &mut client_writer,
                            backend_connection: &mut backend_connection,
                            client_to_backend_bytes: &mut c2b,
                            backend_to_client_bytes: &mut b2c,
                            transfer_mode: &mut transfer_mode,
                        },
                    )
                    .await
                    .unwrap();
                writer_task.await.unwrap();
                if let Some(lease) = backend_connection.take() {
                    lease.complete_success();
                }
                drop(client_writer);

                let reply = crate::session::multiline_framing::TestResponseReader::new()
                    .read_response(&mut client_read, request.kind())
                    .await
                    .unwrap();
                assert_eq!(
                    StatusCode::parse(reply.as_bytes()).unwrap().as_u16(),
                    222,
                    "mode={mode:?}: concurrent 430 on shared slot 0 must unblock Tier-1 hit"
                );
                assert_eq!(
                    b0_body.load(Ordering::SeqCst) + b1_body.load(Ordering::SeqCst),
                    0,
                    "mode={mode:?}: both Tier-0 backends sharing slot 0 must be skipped"
                );
                assert_eq!(b2_body.load(Ordering::SeqCst), 1);

                let (hits, misses, disk_hits) = cache.lookup_counts();
                assert_eq!(
                    (hits, misses, disk_hits),
                    (0, 1, 0),
                    "mode={mode:?}: retries must count only the single initial lookup"
                );

                cache.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn retry_refresh_ignores_non_430_and_preserves_lookup_deadline() {
            use crate::cache::ttl;

            for mode in [
                RefreshCacheMode::Availability,
                RefreshCacheMode::Memory,
                RefreshCacheMode::Hybrid,
            ] {
                let msg = "<deadline-non-430@example.com>";
                let (cache, _dir) =
                    build_refresh_test_cache(mode, RefreshIdState::Fresh, msg).await;
                let msg_id = MessageId::from_borrowed(msg).unwrap();

                // Non-430 cache writes (STAT / positive status) must never mark a provider missing.
                cache
                    .record_backend_stat(
                        msg_id.clone(),
                        BackendId::from_index(0),
                        ttl::CacheTier::new(0),
                    )
                    .await;
                cache
                    .record_backend_has_status(
                        msg_id,
                        StatusCode::new(222),
                        BackendId::from_index(0),
                        ttl::CacheTier::new(0),
                    )
                    .await;
                assert!(
                    cache.availability_for_request_message_id(msg).is_none(),
                    "mode={mode:?}: non-430 writes must never rule out a backend"
                );

                // Under repeated BackpressureDelay, lookup deadline must stay unchanged and
                // cache counters must not grow across retry iterations.
                let unused_stat = Arc::new(AtomicUsize::new(0));
                let unused_body = Arc::new(AtomicUsize::new(0));
                let p0 = spawn_delayed_stat_and_body_server(
                    Duration::ZERO,
                    b"223 0 <deadline-non-430@example.com> status\r\n",
                    b"222 0 <deadline-non-430@example.com>\r\npayload\r\n.\r\n",
                    Arc::clone(&unused_stat),
                    Arc::clone(&unused_body),
                )
                .await;

                let mut router = BackendSelector::new();
                let queue = Arc::new(crate::router::backend_queue::BackendQueue::new(1, 1, 8));
                router.add_backend_with_slot_and_queue(
                    ServerName::try_new("bp-deadline".to_string()).unwrap(),
                    DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                        .max_connections(1)
                        .build()
                        .unwrap(),
                    0,
                    AvailabilitySlot::new(0).unwrap(),
                    Some(queue),
                );
                let router = Arc::new(router);
                let _held: Vec<_> = (0..4)
                    .map(|_| {
                        BackendSelector::guard_for_manual_backend(
                            Arc::clone(&router),
                            BackendId::from_index(0),
                        )
                    })
                    .collect();

                let session = ClientSession::builder(
                    ClientAddress::from("127.0.0.1:19852".parse::<SocketAddr>().unwrap()),
                    BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                    Arc::new(AuthHandler::new(None, None).unwrap()),
                    MetricsCollector::new(1),
                )
                .with_cache(Arc::clone(&cache))
                .with_active_clients(Arc::new(AtomicUsize::new(8)))
                .build();

                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let client = TcpStream::connect(listener.local_addr().unwrap())
                    .await
                    .unwrap();
                let (proxy_side, _) = listener.accept().await.unwrap();
                let (_pr, pw) = proxy_side.into_split();
                let (mut client_read, _cw) = client.into_split();
                let mut client_writer = crate::session::ClientWriter::new(pw);
                let cmd = format!("BODY {msg}\r\n");
                let mut request = RequestContext::parse(cmd.as_bytes()).unwrap();
                let mut backend_connection = None;
                let mut c2b = ClientToBackendBytes::zero();
                let mut b2c = BackendToClientBytes::zero();
                let mut transfer_mode = PassthroughTransferMode::Buffered;

                let counts_before = cache.lookup_counts();
                let budget_duration = Duration::from_millis(120);
                let started = tokio::time::Instant::now();
                session
                    .execute_article_retry_loop_with_budget(
                        &router,
                        &mut request,
                        None,
                        &mut RequestExecutionIo {
                            client_writer: &mut client_writer,
                            backend_connection: &mut backend_connection,
                            client_to_backend_bytes: &mut c2b,
                            backend_to_client_bytes: &mut b2c,
                            transfer_mode: &mut transfer_mode,
                        },
                        ArticleLookupBudget::from_duration(budget_duration),
                    )
                    .await
                    .unwrap();
                let elapsed = started.elapsed();
                drop(client_writer);

                let reply = crate::session::multiline_framing::TestResponseReader::new()
                    .read_response(&mut client_read, request.kind())
                    .await
                    .unwrap();
                assert_eq!(
                    StatusCode::parse(reply.as_bytes()).unwrap().as_u16(),
                    crate::protocol::codes::INTERNAL_FAULT,
                    "mode={mode:?}: budget expiry under backpressure must return 403"
                );
                assert!(
                    elapsed >= budget_duration && elapsed < Duration::from_secs(1),
                    "mode={mode:?}: lookup deadline should remain bounded (elapsed={elapsed:?})"
                );
                assert_eq!(
                    cache.lookup_counts(),
                    counts_before,
                    "mode={mode:?}: repeated backpressure retries must not mutate cache counters"
                );

                cache.close().await.unwrap();
            }
        }

        #[tokio::test]
        async fn direct_routing_wait_for_tier_slot_refreshes_concurrent_430_promptly() {
            let msg = "<direct-wait-slot-refresh@example.com>";
            let cache = Arc::new(UnifiedCache::memory(512 * 1024, Duration::from_secs(60)));
            let unused_stat = Arc::new(AtomicUsize::new(0));
            let b0_body = Arc::new(AtomicUsize::new(0));
            let b1_body = Arc::new(AtomicUsize::new(0));
            let b2_body = Arc::new(AtomicUsize::new(0));

            let p0 = spawn_delayed_stat_and_body_server(
                Duration::ZERO,
                b"430 No such article\r\n",
                b"430 No such article\r\n",
                Arc::clone(&unused_stat),
                Arc::clone(&b0_body),
            )
            .await;
            let p1 = spawn_delayed_stat_and_body_server(
                Duration::ZERO,
                b"430 No such article\r\n",
                b"430 No such article\r\n",
                Arc::clone(&unused_stat),
                Arc::clone(&b1_body),
            )
            .await;
            let p2 = spawn_delayed_stat_and_body_server(
                Duration::ZERO,
                b"223 0 <direct-wait-slot-refresh@example.com> status\r\n",
                b"222 0 <direct-wait-slot-refresh@example.com>\r\ndirect-tier1\r\n.\r\n",
                Arc::clone(&unused_stat),
                Arc::clone(&b2_body),
            )
            .await;

            // LeastLoaded without BackendQueue exercises the direct WaitForTierSlot loop.
            let mut router = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
            for (idx, (port, tier)) in [(p0, 0), (p1, 0), (p2, 1)].into_iter().enumerate() {
                router.add_backend_with_slot(
                    ServerName::try_new(format!("direct-b{idx}")).unwrap(),
                    DeadpoolConnectionProvider::builder("127.0.0.1", port)
                        .max_connections(1)
                        .build()
                        .unwrap(),
                    tier,
                    AvailabilitySlot::new(idx).unwrap(),
                );
            }
            let router = Arc::new(router);

            // Saturate both Tier-0 backends so direct routing enters WaitForTierSlot.
            let _held_b0 = BackendSelector::guard_for_manual_backend(
                Arc::clone(&router),
                BackendId::from_index(0),
            );
            let _held_b1 = BackendSelector::guard_for_manual_backend(
                Arc::clone(&router),
                BackendId::from_index(1),
            );

            let session = ClientSession::builder(
                ClientAddress::from("127.0.0.1:19853".parse::<SocketAddr>().unwrap()),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                MetricsCollector::new(3),
            )
            .with_cache(Arc::clone(&cache))
            .build();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_pr, pw) = proxy_side.into_split();
            let (mut client_read, _cw) = client.into_split();
            let mut client_writer = crate::session::ClientWriter::new(pw);
            let cmd = format!("BODY {msg}\r\n");
            let mut request = RequestContext::parse(cmd.as_bytes()).unwrap();
            let mut backend_connection = None;
            let mut c2b = ClientToBackendBytes::zero();
            let mut b2c = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            // Record concurrent 430s on both Tier-0 slots only after the initial cache
            // lookup has missed and direct routing has entered WaitForTierSlot.
            let writer_cache = Arc::clone(&cache);
            let writer = tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                while writer_cache.lookup_counts().1 == 0 && tokio::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                let msg_id = MessageId::from_borrowed(msg).unwrap();
                writer_cache
                    .record_availability_missing(msg_id.clone(), AvailabilitySlot::new(0).unwrap())
                    .await;
                writer_cache
                    .record_availability_missing(msg_id, AvailabilitySlot::new(1).unwrap())
                    .await;
            });

            let started = tokio::time::Instant::now();
            session
                .route_and_execute_request(
                    Arc::clone(&router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut c2b,
                        backend_to_client_bytes: &mut b2c,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();
            let elapsed = started.elapsed();
            writer.await.unwrap();
            if let Some(lease) = backend_connection.take() {
                lease.complete_success();
            }
            drop(client_writer);

            let reply = crate::session::multiline_framing::TestResponseReader::new()
                .read_response(&mut client_read, request.kind())
                .await
                .unwrap();
            assert_eq!(StatusCode::parse(reply.as_bytes()).unwrap().as_u16(), 222);
            assert!(
                elapsed < Duration::from_secs(1),
                "direct WaitForTierSlot must advance promptly on concurrent 430 (elapsed={elapsed:?})"
            );
            assert_eq!(
                b0_body.load(Ordering::SeqCst) + b1_body.load(Ordering::SeqCst),
                0
            );
            assert_eq!(b2_body.load(Ordering::SeqCst), 1);
            assert_eq!(cache.lookup_counts(), (0, 1, 0));
        }

        #[tokio::test]
        async fn detached_stat_430_survives_zero_ttl_cache_without_redundant_body() {
            let msg = "<detached-zero-ttl@example.com>";
            // Zero TTL disables retention in RecentMissingAvailability; the request's own
            // detached STAT probe 430 must still be preserved via StatPrefetch::detached_missing.
            let cache = Arc::new(UnifiedCache::memory(512 * 1024, Duration::ZERO));

            let b0_stat = Arc::new(AtomicUsize::new(0));
            let b0_body = Arc::new(AtomicUsize::new(0));
            let b1_stat = Arc::new(AtomicUsize::new(0));
            let b1_body = Arc::new(AtomicUsize::new(0));
            let b2_stat = Arc::new(AtomicUsize::new(0));
            let b2_body = Arc::new(AtomicUsize::new(0));

            let p0 = spawn_delayed_stat_and_body_server(
                Duration::ZERO,
                b"430 No such article\r\n",
                b"430 No such article\r\n",
                Arc::clone(&b0_stat),
                Arc::clone(&b0_body),
            )
            .await;
            let p1 = spawn_delayed_stat_and_body_server(
                Duration::ZERO,
                b"430 No such article\r\n",
                b"430 No such article\r\n",
                Arc::clone(&b1_stat),
                Arc::clone(&b1_body),
            )
            .await;
            let p2 = spawn_delayed_stat_and_body_server(
                Duration::from_millis(40),
                b"430 No such article\r\n",
                b"430 No such article\r\n",
                Arc::clone(&b2_stat),
                Arc::clone(&b2_body),
            )
            .await;

            let mut router =
                BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
            let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                .max_connections(2)
                .stat_missing(true)
                .build()
                .unwrap();
            let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                .max_connections(1)
                .build()
                .unwrap();
            let prov2 = DeadpoolConnectionProvider::builder("127.0.0.1", p2)
                .max_connections(2)
                .stat_missing(true)
                .build()
                .unwrap();
            let warm_a = prov2.checkout_connection_guard().await.unwrap();
            let warm_b = prov2.checkout_connection_guard().await.unwrap();
            warm_a.release();
            warm_b.release();

            let queue1 = Arc::new(crate::router::backend_queue::BackendQueue::new(1, 1, 8));
            router.add_backend_with_slot(
                ServerName::try_new("zt-t0-fast".to_string()).unwrap(),
                prov0,
                0,
                AvailabilitySlot::new(0).unwrap(),
            );
            router.add_backend_with_slot_and_queue(
                ServerName::try_new("zt-t0-bp".to_string()).unwrap(),
                prov1,
                0,
                AvailabilitySlot::new(1).unwrap(),
                Some(queue1),
            );
            router.add_backend_with_slot(
                ServerName::try_new("zt-t1-detached".to_string()).unwrap(),
                prov2,
                1,
                AvailabilitySlot::new(2).unwrap(),
            );
            let router = Arc::new(router);

            let metrics = MetricsCollector::new(3);
            let held_guards: Vec<_> = (0..4)
                .map(|_| {
                    BackendSelector::guard_for_manual_backend(
                        Arc::clone(&router),
                        BackendId::from_index(1),
                    )
                })
                .collect();
            let releaser_metrics = metrics.clone();
            let releaser = tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                // `errors_4xx` is recorded strictly after `detached_missing.fetch_or(Release)`.
                while releaser_metrics.snapshot(None).backend_stats[2]
                    .errors_4xx
                    .get()
                    == 0
                    && tokio::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                drop(held_guards);
            });

            let session = ClientSession::builder(
                ClientAddress::from("127.0.0.1:19854".parse::<SocketAddr>().unwrap()),
                BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                Arc::new(AuthHandler::new(None, None).unwrap()),
                metrics,
            )
            .with_cache(Arc::clone(&cache))
            .with_active_clients(Arc::new(AtomicUsize::new(8)))
            .build();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let (proxy_side, _) = listener.accept().await.unwrap();
            let (_pr, pw) = proxy_side.into_split();
            let (mut client_read, _cw) = client.into_split();
            let mut client_writer = crate::session::ClientWriter::new(pw);
            let cmd = format!("BODY {msg}\r\n");
            let mut request = RequestContext::parse(cmd.as_bytes()).unwrap();
            let mut backend_connection = None;
            let mut c2b = ClientToBackendBytes::zero();
            let mut b2c = BackendToClientBytes::zero();
            let mut transfer_mode = PassthroughTransferMode::Buffered;

            session
                .route_and_execute_request(
                    Arc::clone(&router),
                    &mut request,
                    RequestExecutionIo {
                        client_writer: &mut client_writer,
                        backend_connection: &mut backend_connection,
                        client_to_backend_bytes: &mut c2b,
                        backend_to_client_bytes: &mut b2c,
                        transfer_mode: &mut transfer_mode,
                    },
                )
                .await
                .unwrap();
            releaser.await.unwrap();
            if let Some(lease) = backend_connection.take() {
                lease.complete_success();
            }
            drop(client_writer);

            let reply = crate::session::multiline_framing::TestResponseReader::new()
                .read_response(&mut client_read, request.kind())
                .await
                .unwrap();
            assert_eq!(StatusCode::parse(reply.as_bytes()).unwrap().as_u16(), 430);
            assert_eq!(b2_stat.load(Ordering::SeqCst), 1);
            assert_eq!(
                b2_body.load(Ordering::SeqCst),
                0,
                "detached probe 430 must skip backup BODY even when cache retains nothing"
            );
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(24))]

            #[test]
            fn prop_per_command_delivery_counts_user_commands_once_and_conserves_backend_bytes(
                ops in proptest::collection::vec(0u8..6u8, 1..=12),
            ) {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");

                rt.block_on(async move {
                    let reply_222_b0: &'static [u8] = b"222 0 <ok@example.com>\r\nfrom-b0\r\n.\r\n";
                    let reply_222_b1: &'static [u8] = b"222 0 <ok@example.com>\r\nfrom-b1-failover\r\n.\r\n";
                    let reply_430: &'static [u8] = b"430 No such article\r\n";
                    let reply_451: &'static [u8] = b"451 Temporary lookup refusal\r\n";

                    let b0_wire_recv = Arc::new(AtomicUsize::new(0));
                    let b1_wire_recv = Arc::new(AtomicUsize::new(0));
                    let b0_counter = Arc::clone(&b0_wire_recv);
                    let b1_counter = Arc::clone(&b1_wire_recv);

                    let (p0, _, _, _) = spawn_pipeline_script_server(move |_kind, msg_id| {
                        let reply = match msg_id.split('-').next() {
                            Some("<b0hit" | "<cached") => reply_222_b0,
                            Some("<refuse" | "<all503") => reply_451,
                            _ => reply_430,
                        };
                        b0_counter.fetch_add(reply.len(), Ordering::Relaxed);
                        (reply, false)
                    })
                    .await;

                    let (p1, _, _, _) = spawn_pipeline_script_server(move |_kind, msg_id| {
                        let reply = match msg_id.split('-').next() {
                            Some("<retry" | "<refuse") => reply_222_b1,
                            Some("<all503") => reply_451,
                            _ => reply_430,
                        };
                        b1_counter.fetch_add(reply.len(), Ordering::Relaxed);
                        (reply, false)
                    })
                    .await;

                    let prov0 = DeadpoolConnectionProvider::builder("127.0.0.1", p0)
                        .max_connections(2)
                        .build()
                        .unwrap();
                    let prov1 = DeadpoolConnectionProvider::builder("127.0.0.1", p1)
                        .max_connections(2)
                        .build()
                        .unwrap();

                    let mut router =
                        BackendSelector::with_strategy(BackendSelectionStrategy::WeightedRoundRobin);
                    router.add_backend_with_slot(
                        ServerName::try_new("prop-b0".to_string()).unwrap(),
                        prov0,
                        0,
                        AvailabilitySlot::new(0).unwrap(),
                    );
                    router.add_backend_with_slot(
                        ServerName::try_new("prop-b1".to_string()).unwrap(),
                        prov1,
                        1,
                        AvailabilitySlot::new(1).unwrap(),
                    );
                    let router = Arc::new(router);

                    let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                    let metrics = MetricsCollector::new(2);
                    let session = ClientSession::builder(
                        ClientAddress::from("127.0.0.1:19821".parse::<SocketAddr>().unwrap()),
                        BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                        Arc::new(AuthHandler::new(None, None).unwrap()),
                        metrics.clone(),
                    )
                    .with_cache(Arc::clone(&cache))
                    .build();
                    assert!(session.set_username("bob".to_string()).is_new());

                    let mut expected_user_cmds = 0u64;
                    let mut expected_user_sent = 0u64;
                    let mut expected_user_recv = 0u64;

                    for (idx, op) in ops.into_iter().enumerate() {
                        let cmd = match op {
                            0 => format!("BODY <b0hit-{idx}@example.com>\r\n"),
                            1 => format!("BODY <retry-{idx}@example.com>\r\n"),
                            2 => format!("BODY <refuse-{idx}@example.com>\r\n"),
                            3 => format!("BODY <allmiss-{idx}@example.com>\r\n"),
                            4 => "BODY <cached-shared@example.com>\r\n".to_string(),
                            _ => format!("BODY <all503-{idx}@example.com>\r\n"),
                        };
                        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                            .await
                            .unwrap();
                        let (proxy_side, _) = listener.accept().await.unwrap();
                        let (_pr, pw) = proxy_side.into_split();
                        let (mut client_read, _cw) = client_stream.into_split();
                        let mut client_writer = crate::session::ClientWriter::new(pw);
                        let mut request = RequestContext::parse(cmd.as_bytes()).unwrap();
                        let mut backend_connection = None;
                        let mut c2b = ClientToBackendBytes::zero();
                        let mut b2c = BackendToClientBytes::zero();
                        let mut transfer_mode = PassthroughTransferMode::Buffered;

                        session
                            .route_and_execute_request(
                                Arc::clone(&router),
                                &mut request,
                                RequestExecutionIo {
                                    client_writer: &mut client_writer,
                                    backend_connection: &mut backend_connection,
                                    client_to_backend_bytes: &mut c2b,
                                    backend_to_client_bytes: &mut b2c,
                                    transfer_mode: &mut transfer_mode,
                                },
                            )
                            .await
                            .unwrap();
                        if let Some(lease) = backend_connection.take() {
                            lease.complete_success();
                        }
                        drop(client_writer);

                        let mut reader =
                            crate::session::multiline_framing::TestResponseReader::new();
                        let reply = reader
                            .read_response(&mut client_read, request.kind())
                            .await
                            .unwrap();
                        cache.sync().await;

                        expected_user_cmds += 1;
                        expected_user_sent += cmd.len() as u64;
                        expected_user_recv += reply.len() as u64;
                    }

                    let snap = metrics.snapshot(None);
                    let bob = snap
                        .user_stats
                        .iter()
                        .find(|u| u.username == "bob")
                        .expect("user stats present");
                    assert_eq!(bob.total_commands.get(), expected_user_cmds);
                    assert_eq!(bob.bytes_sent.as_u64(), expected_user_sent);
                    assert_eq!(bob.bytes_received.as_u64(), expected_user_recv);

                    let total_backend_recv = snap.backend_stats[0].bytes_received.as_u64()
                        + snap.backend_stats[1].bytes_received.as_u64();
                    let expected_backend_recv =
                        (b0_wire_recv.load(Ordering::Relaxed) + b1_wire_recv.load(Ordering::Relaxed))
                            as u64;
                    assert_eq!(
                        total_backend_recv, expected_backend_recv,
                        "backend bytes_received must equal exact wire bytes including withheld 430/refusals"
                    );
                });
            }

            #[test]
            fn prop_multi_tier_lookup_returns_430_only_when_all_backends_confirm_missing_else_503(
                b0_outcome in 0u8..5u8,
                b1_outcome in 0u8..5u8,
                b2_outcome in 0u8..5u8,
            ) {
                // Outcomes: 0 = 222 Hit, 1 = 430 Missing, 2 = 451 Refusal, 3 = 502 Fatal, 4 = Pre-reply EOF.
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime");

                rt.block_on(async move {
                    let reply_222: &'static [u8] = b"222 0 <tier@example.com>\r\npayload\r\n.\r\n";
                    let reply_430: &'static [u8] = b"430 No such article\r\n";
                    let reply_451: &'static [u8] = b"451 Temporary refusal\r\n";
                    let reply_502: &'static [u8] = b"502 Service unavailable\r\n";

                    let spawn_outcome_server = |outcome: u8| async move {
                        let hits = Arc::new(AtomicUsize::new(0));
                        let hits_srv = Arc::clone(&hits);
                        let (port, _, _, _) = spawn_pipeline_script_server(move |_kind, _msg| {
                            hits_srv.fetch_add(1, Ordering::SeqCst);
                            match outcome {
                                0 => (reply_222, false),
                                1 => (reply_430, false),
                                2 => (reply_451, false),
                                3 => (reply_502, true),
                                _ => (b"", true),
                            }
                        })
                        .await;
                        (port, hits)
                    };

                    let (p0, _h0) = spawn_outcome_server(b0_outcome).await;
                    let (p1, _h1) = spawn_outcome_server(b1_outcome).await;
                    let (p2, h2) = spawn_outcome_server(b2_outcome).await;

                    let mut router = BackendSelector::with_strategy(
                        BackendSelectionStrategy::WeightedRoundRobin,
                    );
                    for (idx, (port, tier)) in [(p0, 0), (p1, 0), (p2, 1)].into_iter().enumerate() {
                        let prov = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                            .max_connections(4)
                            .build()
                            .unwrap();
                        router.add_backend_with_slot(
                            ServerName::try_new(format!("mt-b{idx}")).unwrap(),
                            prov,
                            tier,
                            AvailabilitySlot::new(idx).unwrap(),
                        );
                    }
                    let router = Arc::new(router);
                    let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                    let metrics = MetricsCollector::new(3);
                    let session = ClientSession::builder(
                        ClientAddress::from("127.0.0.1:19825".parse::<SocketAddr>().unwrap()),
                        BufferPool::new(BufferSize::try_new(8192).unwrap(), 8),
                        Arc::new(AuthHandler::new(None, None).unwrap()),
                        metrics,
                    )
                    .with_cache(Arc::clone(&cache))
                    .build();

                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let client_stream = TcpStream::connect(listener.local_addr().unwrap())
                        .await
                        .unwrap();
                    let (proxy_side, _) = listener.accept().await.unwrap();
                    let (_pr, pw) = proxy_side.into_split();
                    let (mut client_read, _cw) = client_stream.into_split();
                    let mut client_writer = crate::session::ClientWriter::new(pw);
                    let cmd = b"BODY <tier@example.com>\r\n";
                    let mut request = RequestContext::parse(cmd).unwrap();
                    let mut backend_connection = None;
                    let mut c2b = ClientToBackendBytes::zero();
                    let mut b2c = BackendToClientBytes::zero();
                    let mut transfer_mode = PassthroughTransferMode::Buffered;

                    session
                        .route_and_execute_request(
                            Arc::clone(&router),
                            &mut request,
                            RequestExecutionIo {
                                client_writer: &mut client_writer,
                                backend_connection: &mut backend_connection,
                                client_to_backend_bytes: &mut c2b,
                                backend_to_client_bytes: &mut b2c,
                                transfer_mode: &mut transfer_mode,
                            },
                        )
                        .await
                        .unwrap();
                    if let Some(lease) = backend_connection.take() {
                        lease.complete_success();
                    }
                    drop(client_writer);

                    let reply = crate::session::multiline_framing::TestResponseReader::new()
                        .read_response(&mut client_read, request.kind())
                        .await
                        .unwrap();
                    let code = StatusCode::parse(reply.as_bytes()).unwrap().as_u16();
                    cache.sync().await;

                    let tier0_has_hit = b0_outcome == 0 || b1_outcome == 0;
                    let tier0_all_430 = b0_outcome == 1 && b1_outcome == 1;

                    if tier0_has_hit {
                        assert_eq!(code, 222);
                        assert_eq!(
                            h2.load(Ordering::SeqCst),
                            0,
                            "tier-1 must not be contacted when tier-0 succeeds"
                        );
                    } else if tier0_all_430 {
                        assert!(
                            h2.load(Ordering::SeqCst) >= 1,
                            "tier-1 must be contacted after every tier-0 backend returns 430"
                        );
                        match b2_outcome {
                            0 => assert_eq!(code, 222),
                            1 => assert_eq!(code, 430),
                            _ => assert_eq!(
                                code,
                                crate::protocol::codes::INTERNAL_FAULT,
                                "inconclusive tier-1 failure must return 403, never false 430"
                            ),
                        }
                    } else {
                        assert_eq!(
                            h2.load(Ordering::SeqCst),
                            0,
                            "tier-1 must not be escalated to while any tier-0 backend is inconclusive"
                        );
                        assert_eq!(
                            code,
                            crate::protocol::codes::INTERNAL_FAULT,
                            "inconclusive tier-0 failure must return 403, never false 430"
                        );
                    }

                    // Inconclusive backends (451/502/EOF) must NEVER be recorded missing in cache.
                    let msg_id = MessageId::new("<tier@example.com>".to_string()).unwrap();
                    if let Some(entry) = cache.get(&msg_id).await {
                        let avail = entry.availability();
                        for (slot_idx, outcome) in [b0_outcome, b1_outcome, b2_outcome]
                            .into_iter()
                            .enumerate()
                        {
                            if outcome >= 2 {
                                assert!(
                                    avail.should_try_slot(AvailabilitySlot::new(slot_idx).unwrap()),
                                    "non-430 outcome {outcome} on slot {slot_idx} must never record missing"
                                );
                            }
                        }
                    }
                });
            }
        }
    }
}
