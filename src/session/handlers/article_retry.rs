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
    ArticleAttemptState, AuthoritativeArticleMissing, BackendAttemptResult,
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
    RetryNext,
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

        let preloaded_cache = match request.message_id() {
            Some(message_id) => self.cache.get_request_message_id(message_id).await,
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
        let availability = availability.or(preloaded_availability).or_else(|| {
            request
                .message_id_value()
                .is_some()
                .then(ArticleAvailability::new)
        });
        if let Some(availability) = availability.as_ref() {
            self.spawn_non_primary_tier_stat_prefetch(
                router,
                request,
                availability,
                SuppressedBackends::empty(),
            );
        }
        if self
            .try_adaptive_precheck(router, request, io, availability.as_ref())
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

    async fn try_adaptive_precheck(
        &self,
        router: &Arc<BackendSelector>,
        request: &RequestContext,
        io: &mut RequestExecutionIo<'_>,
        availability: Option<&ArticleAvailability>,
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
                    return Ok(false);
                }
            }
            precheck::PrecheckResponse::Direct(response) => {
                Self::write_precheck_direct_response(&mut *client_write, response).await?
            }
        };
        *io.backend_to_client_bytes = io.backend_to_client_bytes.add(bytes_written);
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
        trace!(
            "Client {} starting availability routing for request kind={:?}, verb={:?}",
            self.client_addr,
            request.kind(),
            request.verb()
        );

        let mut availability = availability.unwrap_or_default();
        let mut unavailable_backends = SuppressedBackends::empty();
        let mut is_retry_attempt = false;
        let mut non_primary_tier_prefetch_started = false;
        let mut retry_stat_sweep_done = false;
        trace!(
            "Client {} availability routing: missing_bits={:08b}, backend_count={}",
            self.client_addr,
            availability.missing_bits(),
            router.backend_count().get()
        );

        while !availability.all_exhausted(router.availability_mask()) {
            if !is_retry_attempt && !non_primary_tier_prefetch_started {
                self.spawn_non_primary_tier_stat_prefetch(
                    router,
                    request,
                    &availability,
                    unavailable_backends,
                );
                non_primary_tier_prefetch_started = true;
            }

            if is_retry_attempt && !retry_stat_sweep_done {
                self.parallel_retry_stat_sweep(
                    router,
                    request,
                    &mut ArticleAttemptState {
                        availability: &mut availability,
                        client_to_backend_bytes: io.client_to_backend_bytes,
                        backend_connection: io.backend_connection,
                        unavailable_backends: &mut unavailable_backends,
                    },
                )
                .await?;
                retry_stat_sweep_done = true;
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
                    )
                    .await?
                {
                    PipelineAttemptDecision::Completed => return Ok(()),
                    PipelineAttemptDecision::RetryNext => {
                        is_retry_attempt = true;
                        continue;
                    }
                    PipelineAttemptDecision::NoRetryableBackend => {
                        release_backend_lease(io.backend_connection);
                        let bytes_written = {
                            let client_write = io.client_writer.get_mut();
                            Self::write_backend_error_response(client_write).await?
                        };
                        *io.backend_to_client_bytes = io.backend_to_client_bytes.add(bytes_written);
                        return Ok(());
                    }
                    PipelineAttemptDecision::FallbackDirect => {}
                }
            }

            let attempt = self
                .try_backend_for_article_with_transfer_mode(
                    router,
                    request,
                    io.client_writer,
                    &mut ArticleAttemptState {
                        availability: &mut availability,
                        client_to_backend_bytes: io.client_to_backend_bytes,
                        backend_connection: io.backend_connection,
                        unavailable_backends: &mut unavailable_backends,
                    },
                    is_retry_attempt,
                    *io.transfer_mode,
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
                    is_retry_attempt = true;
                    let backend_id = missing.backend_id();
                    trace!(
                        "Client {} backend {:?} returned 430 during retry",
                        self.client_addr, backend_id
                    );
                }
                Ok(BackendAttemptResult::BackendUnavailable) => {
                    is_retry_attempt = true;
                }
                Ok(BackendAttemptResult::NoRetryableBackend) => {
                    release_backend_lease(io.backend_connection);
                    let bytes_written = {
                        let client_write = io.client_writer.get_mut();
                        Self::write_backend_error_response(client_write).await?
                    };
                    *io.backend_to_client_bytes = io.backend_to_client_bytes.add(bytes_written);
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
    ) -> Result<PipelineAttemptDecision, SessionError> {
        // Release any direct-path retained lease so pipeline workers can use the full pool.
        release_backend_lease(io.backend_connection);

        let route_request = RouteRequest::new(self.client_id)
            .with_availability(availability)
            .suppressing_backends(*unavailable_backends);

        let article_backend = match router.route_article_or_delay(&route_request) {
            Ok(ArticleRouteDecision::Selected(backend)) => backend,
            Ok(ArticleRouteDecision::BackpressureDelay(delay)) => {
                tokio::time::sleep(delay).await;
                return Ok(PipelineAttemptDecision::RetryNext);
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
        let (tx, rx) = oneshot::channel();
        let queued =
            QueuedPipelineRequest::new(owned_request, detached_writer, self.client_addr, tx);

        let needs_worker_spawn = match queue.try_enqueue(queued) {
            EnqueueOutcome::Enqueued { needs_worker_spawn } => needs_worker_spawn,
            EnqueueOutcome::Rejected(returned) => {
                *request = returned.request;
                io.client_writer.restore_detached(returned.client_writer);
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
            });
        }

        let outcome = rx.await;
        guard.complete();

        match outcome {
            Ok(PipelineRequestOutcome::Completed {
                request: returned_req,
                client_writer,
                status_code,
                wire_len,
                sent_wire_len,
            }) => {
                *request = returned_req;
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
                request: returned_req,
                client_writer,
                status_code,
                sent_wire_len,
            }) => {
                *request = returned_req;
                io.client_writer.restore_detached(client_writer);
                self.record_user_command();
                self.record_user_bytes_transferred(sent_wire_len, 0);
                *io.client_to_backend_bytes = io
                    .client_to_backend_bytes
                    .add(usize::try_from(sent_wire_len).unwrap_or(usize::MAX));
                if let Ok(missing) =
                    AuthoritativeArticleMissing::from_status_code(article_backend, status_code)
                {
                    self.record_authoritative_missing_for_request(&missing, request, availability)
                        .await;
                }
                Ok(PipelineAttemptDecision::RetryNext)
            }
            Ok(PipelineRequestOutcome::BackendRetryable {
                request: returned_req,
                client_writer,
                sent_wire_len,
                reason,
            }) => {
                *request = returned_req;
                io.client_writer.restore_detached(client_writer);
                if sent_wire_len > 0 {
                    *io.client_to_backend_bytes = io
                        .client_to_backend_bytes
                        .add(usize::try_from(sent_wire_len).unwrap_or(usize::MAX));
                }
                debug!(
                    client = %self.client_addr,
                    backend = backend_id.as_index(),
                    reason,
                    "Backend pipeline attempt failed before client delivery; retrying next backend"
                );
                unavailable_backends.suppress(backend_id);
                Ok(PipelineAttemptDecision::RetryNext)
            }
            Ok(PipelineRequestOutcome::TransferError {
                request: returned_req,
                client_writer,
                error,
                sent_wire_len,
            }) => {
                *request = returned_req;
                io.client_writer.restore_detached(client_writer);
                if sent_wire_len > 0 {
                    *io.client_to_backend_bytes = io
                        .client_to_backend_bytes
                        .add(usize::try_from(sent_wire_len).unwrap_or(usize::MAX));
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
                        Ok(PipelineAttemptDecision::RetryNext)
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
}
