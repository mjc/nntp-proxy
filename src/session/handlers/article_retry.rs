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
            if let Some(cached) = self.cache.get_request_message_id(msg_id.as_str()).await {
                let merged = availability.missing_bits() | cached.to_availability().missing_bits();
                *availability = ArticleAvailability::from_missing_bits(merged);
            }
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
        let mut has_confirmed_430 = availability.has_availability_info();
        let mut non_primary_tier_prefetch_started = false;
        let mut retry_stat_sweep_done = false;
        trace!(
            "Client {} availability routing: missing_bits={:08b}, backend_count={}",
            self.client_addr,
            availability.missing_bits(),
            router.backend_count().get()
        );

        while !availability.all_exhausted(router.availability_mask()) {
            if !has_confirmed_430 && !non_primary_tier_prefetch_started {
                self.spawn_non_primary_tier_stat_prefetch(
                    router,
                    request,
                    &availability,
                    unavailable_backends,
                );
                non_primary_tier_prefetch_started = true;
            }

            if has_confirmed_430 && !retry_stat_sweep_done {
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
                    has_confirmed_430,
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
                Ok(PipelineAttemptDecision::RetryNext {
                    confirmed_430: false,
                })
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
        use super::super::RequestExecutionIo;
        use crate::auth::AuthHandler;
        use crate::cache::{AvailabilitySlot, UnifiedCache};
        use crate::config::BackendSelectionStrategy;
        use crate::metrics::MetricsCollector;
        use crate::pool::{BufferPool, DeadpoolConnectionProvider};
        use crate::protocol::{RequestContext, StatusCode};
        use crate::router::BackendSelector;
        use crate::session::ClientSession;
        use crate::session::handlers::PassthroughTransferMode;
        use crate::types::{
            BackendToClientBytes, BufferSize, ClientAddress, ClientToBackendBytes, MessageId,
            ServerName,
        };
        use proptest::prelude::*;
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
            PoolExhausted,
            IoError,
        }

        #[derive(Debug, Clone)]
        struct BackendNodeSpec {
            tier: u8,
            cached_430: bool,
            precheck_430: bool,
            stateful_excluded: bool,
            outcome: AttemptOutcome,
        }

        fn attempt_outcome_strategy() -> impl Strategy<Value = AttemptOutcome> {
            prop_oneof![
                Just(AttemptOutcome::Hit),
                Just(AttemptOutcome::Missing430),
                Just(AttemptOutcome::Refusal451),
                Just(AttemptOutcome::PoolExhausted),
                Just(AttemptOutcome::IoError),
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
                                any::<bool>(),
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
                        .map(
                            |(tier, cached_430, precheck_430, stateful_excluded, outcome)| {
                                BackendNodeSpec {
                                    tier,
                                    cached_430,
                                    precheck_430,
                                    stateful_excluded,
                                    outcome,
                                }
                            },
                        )
                        .collect()
                })
        }

        async fn spawn_outcome_server(
            outcome: AttemptOutcome,
            body_attempts: Arc<AtomicUsize>,
        ) -> u16 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();

            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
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
                                    crate::protocol::RequestKind::Body
                                    | crate::protocol::RequestKind::Article,
                                ) => {
                                    body_attempts.fetch_add(1, Ordering::SeqCst);
                                    match outcome {
                                        AttemptOutcome::Hit => {
                                            let _ = write_half
                                                .write_all(
                                                    b"222 0 <prop@example.com> body follows\r\npayload\r\n.\r\n",
                                                )
                                                .await;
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
                                        AttemptOutcome::IoError => {
                                            drop(write_half);
                                            drop(reader);
                                            break;
                                        }
                                        AttemptOutcome::PoolExhausted => {
                                            let _ = write_half
                                                .write_all(
                                                    b"222 0 <prop@example.com> body follows\r\npayload\r\n.\r\n",
                                                )
                                                .await;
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
                ..ProptestConfig::with_cases(24)
            })]

            #[test]
            fn prop_article_retry_escalation_suppression_430_vs_503(
                specs in topology_strategy(),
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

                    // Use LeastLoaded with deterministic backpressure disabled so pool saturation
                    // from held connections surfaces as PoolExhausted cleanly.
                    let mut router = BackendSelector::with_strategy(BackendSelectionStrategy::LeastLoaded);
                    let mut attempt_counters = Vec::with_capacity(specs.len());
                    let mut providers = Vec::with_capacity(specs.len());

                    for spec in &specs {
                        let counter = Arc::new(AtomicUsize::new(0));
                        let port = spawn_outcome_server(spec.outcome, Arc::clone(&counter)).await;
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
                    }
                    let router = Arc::new(router);

                    // Hold the single slot on PoolExhausted or stateful-excluded backends before pausing time.
                    let mut held_guards = Vec::new();
                    for (idx, spec) in specs.iter().enumerate() {
                        if !spec.cached_430
                            && !spec.precheck_430
                            && (spec.stateful_excluded || spec.outcome == AttemptOutcome::PoolExhausted)
                        {
                            let guard = providers[idx]
                                .checkout_connection_guard()
                                .await
                                .unwrap()
                                .activate();
                            held_guards.push(guard);
                        }
                    }

                    let msg_text = format!("<prop-tier-{seed_counter}@example.com>");
                    let msg_id = MessageId::new(msg_text.clone()).unwrap();
                    for (idx, spec) in specs.iter().enumerate() {
                        if spec.cached_430 || spec.precheck_430 {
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

                    tokio::time::pause();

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
                        .expect("route_and_execute_request should answer client cleanly");

                    if let Some(lease) = backend_connection.take() {
                        lease.complete_success();
                    }
                    drop(client_writer);
                    drop(held_guards);
                    tokio::time::resume();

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
                        let was_pre_missing = spec.cached_430 || spec.precheck_430;
                        if !was_pre_missing
                            && (spec.stateful_excluded || spec.outcome != AttemptOutcome::Missing430)
                        {
                            assert!(
                                !bit_set,
                                "non-430 outcome {:?} (stateful_excluded={}) recorded 430 bit on backend {}",
                                spec.outcome,
                                spec.stateful_excluded,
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
                    //    incomplete lookups answer 503.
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
                                && !s.stateful_excluded
                                && s.outcome == AttemptOutcome::Hit
                        });
                        let any_451 = specs.iter().enumerate().any(|(idx, s)| {
                            attempt_counters[idx].load(Ordering::SeqCst) > 0
                                && !s.stateful_excluded
                                && s.outcome == AttemptOutcome::Refusal451
                        });
                        if any_hit {
                            assert_eq!(reply_status.as_u16(), 222);
                        } else if any_451 {
                            assert_eq!(reply_status.as_u16(), 451);
                        } else {
                            assert_eq!(
                                reply_status.as_u16(),
                                crate::protocol::codes::FEATURE_NOT_SUPPORTED,
                                "incomplete lookup must answer 503, got {}",
                                reply_status
                            );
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
            assert_eq!(
                status.as_u16(),
                crate::protocol::codes::FEATURE_NOT_SUPPORTED
            );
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
                                    if w.write_all(stat_reply).await.is_err() {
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

                    // If testing BackpressureDelay on the pipeline path, briefly push pending
                    // above hard queue depth on all tier-0 backends and release on a 1ms timer.
                    if trigger_pipeline_backpressure {
                        for idx in 0..tier0_outcomes.len() {
                            let id = crate::types::BackendId::from_index(idx);
                            router.mark_backend_pending(id);
                            router.mark_backend_pending(id);
                        }
                        let r_rel = Arc::clone(&router);
                        let count = tier0_outcomes.len();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                            for idx in 0..count {
                                let id = crate::types::BackendId::from_index(idx);
                                r_rel.complete_command(id);
                                r_rel.complete_command(id);
                            }
                        });
                    }

                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let client_port = listener.local_addr().unwrap().port();
                    let client_stream = TcpStream::connect(("127.0.0.1", client_port)).await.unwrap();
                    let (proxy_side, _) = listener.accept().await.unwrap();
                    let (_proxy_read, proxy_write) = proxy_side.into_split();
                    let (client_read, _client_write) = client_stream.into_split();
                    let mut client_writer = crate::session::ClientWriter::new(proxy_write);

                    tokio::time::pause();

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
                        // Even with 430s, tier 1 gets at most 1 prefetch + 1 retry sweep STAT (+1 if escalated).
                        assert!(t1_stats <= 3);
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
    }
}
