//! Adaptive precheck for tier-aware concurrent backend queries.
//!
//! Queries one backend tier at a time, racing backends within that tier and using
//! the first successful response. Higher tiers are only queried after lower tiers
//! fail to produce a successful response.

use std::sync::Arc;

use crate::cache::{ArticleAvailability, CachedArticle, UnifiedCache};
use crate::metrics::MetricsCollector;
use crate::pool::BufferPool;
use crate::protocol::{RequestContext, StatusCode};
use crate::router::{ArticleBackend, BackendSelector};
use crate::session::backend;
use crate::session::handlers::should_sample_backend_timing;
use crate::types::{BackendId, MessageId};
use futures::{StreamExt, stream::FuturesUnordered};

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum PrecheckHit {
    Payload(crate::cache::FramedChunkedResponse),
    /// A complete single-line response retained only for direct forwarding.
    /// Cache storage uses the typed STAT operation instead of ingesting these bytes.
    SingleLine(Box<[u8]>),
    Availability(StatusCode),
}

impl PrecheckHit {
    #[must_use]
    const fn will_update_cache(&self, cache: &UnifiedCache) -> bool {
        match self {
            Self::Payload(_) | Self::SingleLine(_) => cache.stores_payload_responses(),
            Self::Availability(_) => cache.records_backend_has_status(),
        }
    }
}

// Keep the direct response inline to avoid allocating on adaptive precheck hits.
#[allow(clippy::large_enum_variant)]
pub(crate) enum PrecheckResponse {
    Cached(CachedArticle),
    Direct(DirectResponse),
}

#[allow(clippy::large_enum_variant)]
pub(crate) enum DirectResponse {
    Framed(crate::cache::FramedChunkedResponse),
    SingleLine(Box<[u8]>),
}

/// Result of querying a backend for an article.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum QueryResult {
    Found(BackendId, PrecheckHit),
    Missing(ArticleBackend),
    Error,
}

#[derive(Debug)]
enum QueryAttemptResult {
    Found(Box<PrecheckHit>),
    Missing,
    Error,
}

#[derive(Debug, PartialEq, Eq)]
enum TierQuerySummary {
    Exhausted(ArticleAvailability),
    Inconclusive(ArticleAvailability),
}

impl TierQuerySummary {
    const fn is_exhausted(&self) -> bool {
        matches!(self, Self::Exhausted(_))
    }
}

fn summarize_tier_results(results: &[QueryResult]) -> TierQuerySummary {
    let mut availability = ArticleAvailability::new();
    let mut exhausted = true;

    for result in results {
        match result {
            QueryResult::Missing(backend) => {
                availability.record_missing_slot(backend.availability_slot());
            }
            QueryResult::Found(_, _) => {
                exhausted = false;
            }
            QueryResult::Error => {
                exhausted = false;
            }
        }
    }

    if exhausted {
        TierQuerySummary::Exhausted(availability)
    } else {
        TierQuerySummary::Inconclusive(availability)
    }
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
enum RacingQueryOutcome {
    Hit(
        BackendId,
        PrecheckHit,
        tokio::task::JoinHandle<ArticleAvailability>,
    ),
    Missing,
    Inconclusive,
}

/// Shared dependencies for precheck operations.
#[derive(Clone, Copy)]
pub struct PrecheckDeps<'a> {
    pub router: &'a Arc<BackendSelector>,
    pub cache: &'a Arc<UnifiedCache>,
    pub buffer_pool: &'a BufferPool,
    pub metrics: &'a MetricsCollector,
}

#[derive(Clone)]
struct OwnedDeps {
    router: Arc<BackendSelector>,
    cache: Arc<UnifiedCache>,
    buffer_pool: BufferPool,
    metrics: MetricsCollector,
}

impl PrecheckDeps<'_> {
    fn clone_deps(&self) -> OwnedDeps {
        OwnedDeps {
            router: Arc::clone(self.router),
            cache: Arc::clone(self.cache),
            buffer_pool: self.buffer_pool.clone(),
            metrics: self.metrics.clone(),
        }
    }
}

async fn cache_precheck_hit(
    cache: &UnifiedCache,
    msg_id: MessageId<'static>,
    backend: BackendId,
    hit: PrecheckHit,
    tier: crate::cache::ttl::CacheTier,
) {
    if !hit.will_update_cache(cache) {
        return;
    }

    match hit {
        PrecheckHit::Payload(data) => {
            cache
                .upsert_framed_ingest(msg_id, data, backend, tier)
                .await;
        }
        PrecheckHit::SingleLine(_) => {
            cache.record_backend_stat(msg_id, backend, tier).await;
        }
        PrecheckHit::Availability(status_code) => {
            cache
                .record_backend_has_status(msg_id, status_code, backend, tier)
                .await;
        }
    }
}

async fn record_precheck_result(
    cache: &UnifiedCache,
    msg_id: MessageId<'static>,
    result: QueryResult,
) -> Option<(BackendId, PrecheckHit)> {
    match result {
        QueryResult::Found(backend, hit) => Some((backend, hit)),
        QueryResult::Missing(backend) => {
            cache
                .record_availability_missing(msg_id, backend.availability_slot())
                .await;
            None
        }
        QueryResult::Error => None,
    }
}

#[derive(Debug)]
struct PrecheckExchangeTimeout {
    backend_id: BackendId,
    timeout: std::time::Duration,
}

impl std::fmt::Display for PrecheckExchangeTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "adaptive precheck exchange on backend {} timed out after {:?}",
            self.backend_id.as_index(),
            self.timeout
        )
    }
}

impl std::error::Error for PrecheckExchangeTimeout {}

#[derive(Debug)]
struct PrecheckMalformedStatusError;

impl std::fmt::Display for PrecheckMalformedStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("adaptive precheck received malformed status line")
    }
}

impl std::error::Error for PrecheckMalformedStatusError {}

fn is_precheck_timeout(err: &crate::session::SessionError) -> bool {
    matches!(
        err,
        crate::session::SessionError::Backend(inner)
            if crate::session::multiline_framing::find_status_line_timeout(inner).is_some()
                || inner
                    .chain()
                    .any(|cause| cause.downcast_ref::<PrecheckExchangeTimeout>().is_some())
    )
}

async fn query_backend(
    deps: &OwnedDeps,
    backend: ArticleBackend,
    request: &RequestContext,
) -> QueryResult {
    let backend_id = backend.backend_id();
    let Some(provider) = deps.router.backend_provider(backend_id) else {
        return QueryResult::Error;
    };

    // Track pending count with RAII drop guard so cancellation cannot leak load
    let pending_guard = crate::router::BackendSelector::guard_for_manual_backend(
        Arc::clone(&deps.router),
        backend_id,
    );

    // Retry once on transient backend error (fresh connection on second attempt),
    // but do not retry timeouts, refusals, or non-retryable setup/I/O failures.
    let query_result = match execute_backend_query(deps, provider, &backend, request).await {
        Ok(result) => result,
        Err(first_error)
            if is_precheck_timeout(&first_error)
                || first_error.same_backend_retry()
                    == crate::connection_error::SameBackendRetry::Skip =>
        {
            tracing::warn!(
                backend = backend_id.as_index(),
                error = ?first_error,
                "Adaptive precheck backend error is not retryable"
            );
            QueryAttemptResult::Error
        }
        Err(first_error) => {
            tracing::warn!(
                backend = backend_id.as_index(),
                error = ?first_error,
                "Backend error, retrying once"
            );
            let jitter_ms = {
                use rand::RngExt as _;
                let mut rng = rand::rng();
                rng.random_range(1..10)
            };
            tokio::time::sleep(std::time::Duration::from_millis(jitter_ms)).await;
            match execute_backend_query(deps, provider, &backend, request).await {
                Ok(result) => result,
                Err(retry_error) => {
                    tracing::warn!(
                        backend = backend_id.as_index(),
                        retry_error = ?retry_error,
                        "Retry also failed"
                    );
                    QueryAttemptResult::Error
                }
            }
        }
    };

    pending_guard.complete();

    match query_result {
        QueryAttemptResult::Found(hit) => QueryResult::Found(backend_id, *hit),
        QueryAttemptResult::Missing => QueryResult::Missing(backend),
        QueryAttemptResult::Error => QueryResult::Error,
    }
}

/// Execute a single backend query attempt.
///
/// Returns `Ok(QueryAttemptResult)` on successful communication (even if article not found).
/// Returns `Err(SessionError)` on exchange errors or post-checkout timeouts.
async fn execute_backend_query(
    deps: &OwnedDeps,
    provider: &crate::pool::DeadpoolConnectionProvider,
    backend: &ArticleBackend,
    request: &RequestContext,
) -> Result<QueryAttemptResult, crate::session::SessionError> {
    let backend_id = backend.backend_id();
    let Ok(conn) = provider
        .checkout_connection_guard_for_request_with_wait_timeout(
            request,
            crate::constants::timeout::PROBE_POOL_WAIT,
        )
        .await
    else {
        return Ok(QueryAttemptResult::Error);
    };
    let conn = conn.activate();

    let timeout = crate::constants::timeout::PRECHECK_QUERY;
    let status_deadline = crate::session::multiline_framing::StatusLineDeadline::from_now_within(
        Some(tokio::time::Instant::now() + timeout),
    );
    match tokio::time::timeout(
        timeout,
        execute_checked_out_backend_query(deps, conn, backend, request, status_deadline),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(crate::session::SessionError::Backend(anyhow::Error::new(
            PrecheckExchangeTimeout {
                backend_id,
                timeout,
            },
        ))),
    }
}

async fn execute_checked_out_backend_query(
    deps: &OwnedDeps,
    conn: crate::pool::ConnectionGuard,
    backend: &ArticleBackend,
    request: &RequestContext,
    status_deadline: crate::session::multiline_framing::StatusLineDeadline,
) -> Result<QueryAttemptResult, crate::session::SessionError> {
    let backend_id = backend.backend_id();
    let buffer = deps.buffer_pool.acquire();

    let response = if should_sample_backend_timing() {
        backend::execute_request_exchange_timed_with_deadline(
            conn,
            request,
            buffer,
            &deps.buffer_pool,
            backend_id,
            status_deadline,
        )
        .await
        .map(|(response, ttfb, send, recv)| (response, Some((ttfb, send, recv))))
    } else {
        backend::execute_request_exchange_with_deadline(
            conn,
            request,
            buffer,
            &deps.buffer_pool,
            backend_id,
            status_deadline,
        )
        .await
        .map(|response| (response, None))
    };

    // Use shared backend request execution with sampled timing
    let (mut exchange, timings) = match response {
        Ok(pair) => pair,
        Err(err) => {
            let bytes_read = crate::session::multiline_framing::status_line_bytes_read(&err);
            if bytes_read > 0 {
                deps.metrics.record_backend_transfer_bytes(
                    backend_id,
                    request.request_wire_len().as_u64(),
                    bytes_read,
                );
            }
            return Err(crate::session::SessionError::Backend(err));
        }
    };
    let Some(status_code) = exchange.status_code() else {
        deps.metrics.record_backend_transfer_bytes(
            backend_id,
            request.request_wire_len().as_u64(),
            exchange.received_len() as u64,
        );
        exchange.log_warnings("adaptive-precheck");
        exchange.fail_backend();
        return Err(crate::session::SessionError::Backend(anyhow::Error::new(
            PrecheckMalformedStatusError,
        )));
    };
    let single_line_payload = exchange
        .single_line_bytes()
        .map(|bytes| bytes.to_vec().into_boxed_slice());

    let response = match exchange.receiving() {
        Ok(response) => {
            build_precheck_hit(deps, request, status_code, single_line_payload, response).await
        }
        Err(err) => {
            deps.metrics.record_backend_transfer_bytes(
                backend_id,
                request.request_wire_len().as_u64(),
                exchange.received_len() as u64,
            );
            exchange.fail_backend();
            return Err(crate::session::SessionError::Backend(err));
        }
    };
    let (response, reply_bytes) = match response {
        Ok(pair) => pair,
        Err(err) => {
            deps.metrics.record_backend_transfer_bytes(
                backend_id,
                request.request_wire_len().as_u64(),
                exchange.received_len() as u64,
            );
            exchange.into_connection_after_failure().fail_backend();
            return Err(err);
        }
    };

    let cmd_bytes = request.request_wire_len().as_u64();
    if status_code.is_continuation() || status_code.is_session_fatal() {
        let _ = classify_precheck_result(
            deps,
            backend,
            PrecheckResultMeta {
                status_code,
                cmd_bytes,
                reply_bytes,
                timings,
            },
            response,
        );
        exchange.into_connection_after_failure().fail_backend();
        return Err(crate::session::SessionError::Backend(
            anyhow::Error::new(crate::session::session_error::SessionFatalStatusError {
                status: status_code,
            })
            .context("adaptive precheck rejected"),
        ));
    }

    let result = classify_precheck_result(
        deps,
        backend,
        PrecheckResultMeta {
            status_code,
            cmd_bytes,
            reply_bytes,
            timings,
        },
        response,
    );

    exchange.into_connection().complete_success();
    Ok(result)
}

#[derive(Debug, Clone, Copy)]
struct PrecheckResultMeta {
    status_code: StatusCode,
    cmd_bytes: u64,
    reply_bytes: u64,
    timings: Option<(u64, u64, u64)>,
}

async fn build_precheck_hit(
    deps: &OwnedDeps,
    request: &RequestContext,
    status_code: StatusCode,
    single_line_payload: Option<Box<[u8]>>,
    response: crate::session::backend::Receiving<'_>,
) -> Result<(PrecheckHit, u64), crate::session::SessionError> {
    if request.has_response_body(status_code) {
        return read_complete_precheck_hit(deps, status_code, response).await;
    }

    let wire_len = response
        .complete_single_line()
        .map_err(crate::session::SessionError::Backend)?;
    let hit = if let Some(payload) = single_line_payload {
        PrecheckHit::SingleLine(payload)
    } else {
        PrecheckHit::Availability(status_code)
    };
    Ok((hit, wire_len))
}

async fn read_complete_precheck_hit(
    deps: &OwnedDeps,
    status_code: StatusCode,
    response: crate::session::backend::Receiving<'_>,
) -> Result<(PrecheckHit, u64), crate::session::SessionError> {
    let mut captured = deps
        .cache
        .stores_payload_responses()
        .then(crate::pool::ChunkedResponse::default);

    if let Some(captured) = &mut captured {
        let (wire_len, captured) = response
            .capture_isolated_chunked_optional(captured)
            .await
            .map_err(crate::session::SessionError::from)?;
        let Some(captured) = captured else {
            return Ok((PrecheckHit::Availability(status_code), wire_len));
        };
        return Ok((PrecheckHit::Payload(captured.into_cache_ingest()), wire_len));
    }
    let wire_len = response
        .observe_isolated()
        .await
        .map_err(crate::session::SessionError::from)?;

    Ok((PrecheckHit::Availability(status_code), wire_len))
}

fn classify_precheck_result(
    deps: &OwnedDeps,
    backend: &ArticleBackend,
    meta: PrecheckResultMeta,
    response: PrecheckHit,
) -> QueryAttemptResult {
    let backend_id = backend.backend_id();
    let _ = deps.metrics.record_command_execution(
        backend_id,
        crate::types::MetricsBytes::new(meta.cmd_bytes),
        crate::types::MetricsBytes::new(meta.reply_bytes),
    );
    if let Some((ttfb, send, recv)) = meta.timings {
        deps.metrics.record_timing(backend_id, ttfb, send, recv);
    }

    match meta.status_code.as_u16() {
        220..=223 => {
            tracing::debug!(
                backend = backend_id.as_index(),
                "precheck recording command to metrics"
            );
            QueryAttemptResult::Found(Box::new(response))
        }
        430 => {
            deps.metrics.record_error_4xx(backend_id);
            QueryAttemptResult::Missing
        }
        400..=499 => {
            deps.metrics.record_error_4xx(backend_id);
            QueryAttemptResult::Error
        }
        500..=599 => {
            deps.metrics.record_error_5xx(backend_id);
            QueryAttemptResult::Error
        }
        _ => {
            deps.metrics.record_error(backend_id);
            QueryAttemptResult::Error
        }
    }
}

/// Query backends tier by tier, collecting results as they arrive.
async fn query_all_backends(
    deps: &OwnedDeps,
    request: &RequestContext,
    availability: &ArticleAvailability,
) -> Vec<QueryResult> {
    let mut results = Vec::with_capacity(deps.router.backend_count().get());

    for tier in deps.router.tiers() {
        let tier_results = query_tier_backends(deps, request, tier, availability).await;
        let found = tier_results
            .iter()
            .any(|result| matches!(result, QueryResult::Found(_, _)));
        let tier_exhausted = summarize_tier_results(&tier_results).is_exhausted();
        results.extend(tier_results);

        if found || !tier_exhausted {
            break;
        }
    }

    results
}

/// Query each tier racing, return first success immediately.
/// Background task updates cache with same-tier availability once the tier completes.
async fn query_all_backends_racing(
    deps: &OwnedDeps,
    request: &RequestContext,
    msg_id: &MessageId<'_>,
    availability: &mut ArticleAvailability,
) -> RacingQueryOutcome {
    let mut results = Vec::with_capacity(deps.router.backend_count().get());

    for tier in deps.router.tiers() {
        let mut pending = spawn_racing_backend_queries_for_tier(deps, request, tier, availability);
        let tier_results_start = results.len();

        while let Some(result) = pending.next().await {
            let result = match result {
                Ok(result) => result,
                Err(_) => QueryResult::Error,
            };
            match result {
                QueryResult::Found(id, response) => {
                    let cache = deps.cache.clone();
                    let msg_id_owned = msg_id.to_owned();
                    let sibling_drain = tokio::spawn(async move {
                        let mut missing = ArticleAvailability::new();
                        while let Some(result) = pending.next().await {
                            let Ok(result) = result else {
                                continue;
                            };
                            if let QueryResult::Missing(backend) = &result {
                                missing.record_missing_slot(backend.availability_slot());
                            }
                            let Some((backend, hit)) =
                                record_precheck_result(&cache, msg_id_owned.clone(), result).await
                            else {
                                continue;
                            };
                            let tier = crate::cache::ttl::CacheTier::new(0);
                            cache_precheck_hit(&cache, msg_id_owned.clone(), backend, hit, tier)
                                .await;
                        }
                        missing
                    });
                    return RacingQueryOutcome::Hit(id, response, sibling_drain);
                }
                QueryResult::Missing(backend) => {
                    let slot = backend.availability_slot();
                    availability.record_missing_slot(slot);
                    deps.cache
                        .record_availability_missing(msg_id.to_owned(), slot)
                        .await;
                    results.push(QueryResult::Missing(backend));
                }
                QueryResult::Error => {
                    results.push(QueryResult::Error);
                }
            }
        }

        let tier_summary = summarize_tier_results(&results[tier_results_start..]);
        results.clear();
        if !tier_summary.is_exhausted() {
            return RacingQueryOutcome::Inconclusive;
        }
    }

    RacingQueryOutcome::Missing
}

async fn query_tier_backends(
    deps: &OwnedDeps,
    request: &RequestContext,
    tier: u8,
    availability: &ArticleAvailability,
) -> Vec<QueryResult> {
    let mut pending = FuturesUnordered::new();
    for backend in eligible_backends_in_tier(deps, tier, availability) {
        let deps = deps.clone();
        let request = request.clone_for_background_probe();
        pending.push(async move { query_backend(&deps, backend, &request).await });
    }

    let mut results = Vec::with_capacity(deps.router.backend_count().get());

    while let Some(result) = pending.next().await {
        results.push(result);
    }

    results
}

fn eligible_backends_in_tier<'a>(
    deps: &'a OwnedDeps,
    tier: u8,
    availability: &'a ArticleAvailability,
) -> impl Iterator<Item = ArticleBackend> + 'a {
    deps.router.backend_ids_in_tier(tier).filter_map(move |id| {
        deps.router
            .availability_slot(id)
            .and_then(|slot| ArticleBackend::from_availability_slot(id, slot, availability))
    })
}

fn spawn_racing_backend_queries_for_tier(
    deps: &OwnedDeps,
    request: &RequestContext,
    tier: u8,
    availability: &ArticleAvailability,
) -> FuturesUnordered<tokio::task::JoinHandle<QueryResult>> {
    eligible_backends_in_tier(deps, tier, availability)
        .map(|backend| {
            let deps = deps.clone();
            let request = request.clone_for_background_probe();
            tokio::spawn(async move { query_backend(&deps, backend, &request).await })
        })
        .collect()
}

/// Extract first found response and build availability from results.
///
/// # NNTP Semantics
/// 430 responses are authoritative (never false negatives), 2xx are not.
/// See `crate::cache::article` module docs for full explanation.
#[cfg(test)]
fn summarize(results: Vec<QueryResult>) -> (Option<(BackendId, PrecheckHit)>, ArticleAvailability) {
    let mut availability = ArticleAvailability::new();
    let mut found = None;

    for r in results {
        match r {
            QueryResult::Found(id, response) => {
                if found.is_none() {
                    found = Some((id, response));
                }
            }
            QueryResult::Missing(backend) => {
                availability.record_missing_slot(backend.availability_slot());
            }
            QueryResult::Error => {}
        }
    }

    (found, availability)
}

/// Store precheck results in cache.
///
/// If found, upserts with data. Then syncs full availability state.
/// Returns the cache entry if article was found.
/// Precheck backends for an article.
///
/// Queries one tier at a time. Within a tier, queries concurrently and returns
/// the first successful response immediately. Remaining same-tier backends
/// complete in background to update availability.
///
/// Skips backend queries entirely if we already have a complete article cached.
pub(crate) async fn precheck(
    deps: &PrecheckDeps<'_>,
    request: &RequestContext,
    msg_id: &MessageId<'_>,
    availability: &mut ArticleAvailability,
) -> Option<PrecheckResponse> {
    // Check cache first - if we have a complete article, return it immediately
    if let Some(cached) = deps.cache.get(msg_id).await {
        if cached.is_complete_article() {
            return Some(PrecheckResponse::Cached(cached));
        }
        *availability = ArticleAvailability::from_missing_bits(
            availability.missing_bits() | cached.to_availability().missing_bits(),
        );
    }

    let owned = deps.clone_deps();
    let outcome = query_all_backends_racing(&owned, request, msg_id, availability).await;

    // Cache the found result and return it
    match outcome {
        RacingQueryOutcome::Hit(backend, data, sibling_drain) => {
            // NOTE: We intentionally use tier 0 for articles found via racing queries.
            // Racing all backends can cause higher-tier backends to respond slightly faster,
            // incorrectly caching an article as "higher tier" (longer TTL) even if a lower-tier
            // backend also has it but responded slower. Using tier 0 conservatively ensures
            // we don't overestimate TTL. Regular routing will discover higher-tier availability.
            let response = match data {
                PrecheckHit::Payload(response) => {
                    if owned.cache.stores_payload_responses() {
                        let tier = crate::cache::ttl::CacheTier::new(0);
                        owned
                            .cache
                            .upsert_framed_ingest_returning(
                                msg_id.to_owned(),
                                response,
                                backend,
                                tier,
                            )
                            .await
                            .map(PrecheckResponse::Cached)
                    } else {
                        Some(PrecheckResponse::Direct(DirectResponse::Framed(response)))
                    }
                }
                PrecheckHit::SingleLine(response) => {
                    if owned.cache.stores_payload_responses() {
                        let tier = crate::cache::ttl::CacheTier::new(0);
                        owned
                            .cache
                            .record_backend_stat_returning(msg_id.to_owned(), backend, tier)
                            .await
                            .map(PrecheckResponse::Cached)
                    } else {
                        Some(PrecheckResponse::Direct(DirectResponse::SingleLine(
                            response,
                        )))
                    }
                }
                PrecheckHit::Availability(status_code) => {
                    if owned.cache.records_backend_has_status() {
                        let tier = crate::cache::ttl::CacheTier::new(0);
                        cache_precheck_hit(
                            &owned.cache,
                            msg_id.to_owned(),
                            backend,
                            PrecheckHit::Availability(status_code),
                            tier,
                        )
                        .await;
                    }
                    None
                }
            };
            if response.is_none()
                && let Ok(late_missing) = sibling_drain.await
            {
                *availability = ArticleAvailability::from_missing_bits(
                    availability.missing_bits() | late_missing.missing_bits(),
                );
            }
            response
        }
        RacingQueryOutcome::Missing | RacingQueryOutcome::Inconclusive => None,
    }
}

/// Spawn background precheck. Results go to cache only.
///
/// Skips backend queries entirely if we already have a complete article cached.
pub fn spawn_background_precheck(
    deps: PrecheckDeps<'_>,
    request: RequestContext,
    msg_id: MessageId<'static>,
) {
    let owned = deps.clone_deps();
    tokio::spawn(async move {
        let cached = owned.cache.get(&msg_id).await;
        if cached
            .as_ref()
            .is_some_and(|entry| entry.is_complete_article())
        {
            return;
        }

        let availability = cached
            .map(|entry| entry.to_availability())
            .unwrap_or_default();
        let results = query_all_backends(&owned, &request, &availability).await;
        let mut found = None;

        for result in results {
            if let Some((backend_id, data)) =
                record_precheck_result(&owned.cache, msg_id.to_owned(), result).await
            {
                if found.is_none() {
                    found = Some((backend_id, data));
                } else {
                    let tier = crate::cache::ttl::CacheTier::new(0);
                    cache_precheck_hit(&owned.cache, msg_id.to_owned(), backend_id, data, tier)
                        .await;
                }
            }
        }

        if let Some((backend_id, data)) = found {
            // NOTE: We intentionally use tier 0 for articles found via background precheck.
            // When racing backends, we don't have visibility into which tier actually has
            // the article. Using tier 0 conservatively avoids overestimating TTL.
            let tier = crate::cache::ttl::CacheTier::new(0);
            if data.will_update_cache(&owned.cache) {
                cache_precheck_hit(&owned.cache, msg_id.to_owned(), backend_id, data, tier).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use crate::cache::UnifiedCache;
    use crate::metrics::MetricsCollector;
    use crate::pool::BufferPool;
    use crate::router::BackendSelector;
    use crate::types::BufferSize;

    fn eligible(backend_id: BackendId) -> ArticleBackend {
        let availability = ArticleAvailability::new();
        ArticleBackend::from_availability(backend_id, &availability)
            .expect("backend should be eligible")
    }

    fn test_owned_deps(num_backends: usize) -> OwnedDeps {
        OwnedDeps {
            router: Arc::new(BackendSelector::new()),
            cache: Arc::new(UnifiedCache::memory(100, Duration::from_secs(60))),
            buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 1),
            metrics: MetricsCollector::new(num_backends),
        }
    }

    #[test]
    fn summarize_finds_first() {
        let results = vec![
            QueryResult::Missing(eligible(BackendId::from_index(0))),
            QueryResult::Found(
                BackendId::from_index(1),
                PrecheckHit::SingleLine(b"223 1 <first@test> exists\r\n".to_vec().into()),
            ),
            QueryResult::Found(
                BackendId::from_index(2),
                PrecheckHit::SingleLine(b"223 1 <second@test> exists\r\n".to_vec().into()),
            ),
        ];
        let (found, avail) = summarize(results);
        assert!(matches!(
            found,
            Some((
                id,
                PrecheckHit::SingleLine(bytes)
            )) if id == BackendId::from_index(1) && bytes.as_ref() == b"223 1 <first@test> exists\r\n"
        ));
        assert!(avail.is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
        assert!(!avail.is_missing_slot(crate::cache::AvailabilitySlot::new(1).unwrap()));
        assert!(!avail.is_missing_slot(crate::cache::AvailabilitySlot::new(2).unwrap()));
    }

    #[test]
    fn summarize_all_missing() {
        let results = vec![
            QueryResult::Missing(eligible(BackendId::from_index(0))),
            QueryResult::Missing(eligible(BackendId::from_index(1))),
        ];
        let (found, avail) = summarize(results);
        assert!(found.is_none());
        assert!(avail.is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
        assert!(avail.is_missing_slot(crate::cache::AvailabilitySlot::new(1).unwrap()));
    }

    #[test]
    fn summarize_empty() {
        let (found, avail) = summarize(vec![]);
        assert!(found.is_none());
        assert_eq!(avail.missing_bits(), 0);
    }

    #[tokio::test]
    async fn record_precheck_result_records_missing_fact_immediately() {
        let cache = UnifiedCache::memory(100, Duration::from_secs(60));
        let msg_id = MessageId::from_borrowed("<precheck-missing@example.com>").unwrap();

        let found = record_precheck_result(
            &cache,
            msg_id.to_owned(),
            QueryResult::Missing(eligible(BackendId::from_index(0))),
        )
        .await;

        assert!(found.is_none());
        let cached = cache
            .get(&msg_id)
            .await
            .expect("missing result should update authoritative availability");
        assert!(!cached.should_try_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
    }

    #[tokio::test]
    async fn record_precheck_result_does_not_record_transport_error_as_missing() {
        let cache = UnifiedCache::memory(100, Duration::from_secs(60));
        let msg_id = MessageId::from_borrowed("<precheck-error@example.com>").unwrap();

        let found = record_precheck_result(&cache, msg_id.to_owned(), QueryResult::Error).await;

        assert!(found.is_none());
        assert!(cache.get(&msg_id).await.is_none());
    }

    #[test]
    fn summarize_tier_results_treats_empty_tier_as_exhausted() {
        let summary = summarize_tier_results(&[]);

        assert!(matches!(
            summary,
            TierQuerySummary::Exhausted(availability) if availability.missing_bits() == 0
        ));
    }

    #[test]
    fn summarize_tier_results_requires_every_backend_to_miss() {
        let summary = summarize_tier_results(&[
            QueryResult::Missing(eligible(BackendId::from_index(0))),
            QueryResult::Missing(eligible(BackendId::from_index(1))),
        ]);

        let TierQuerySummary::Exhausted(availability) = summary else {
            panic!("all-missing tier should be exhausted");
        };
        assert!(availability.is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
        assert!(availability.is_missing_slot(crate::cache::AvailabilitySlot::new(1).unwrap()));
    }

    #[test]
    fn summarize_tier_results_treats_partial_missing_with_error_as_inconclusive() {
        let summary = summarize_tier_results(&[
            QueryResult::Missing(eligible(BackendId::from_index(0))),
            QueryResult::Error,
        ]);

        let TierQuerySummary::Inconclusive(availability) = summary else {
            panic!("tier with backend error should be inconclusive");
        };
        assert!(availability.is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()));
        assert!(!availability.is_missing_slot(crate::cache::AvailabilitySlot::new(1).unwrap()));
    }

    #[test]
    fn classify_precheck_result_records_non_430_4xx_as_error() {
        let backend_id = BackendId::from_index(0);
        let deps = test_owned_deps(1);

        let result = classify_precheck_result(
            &deps,
            &eligible(backend_id),
            PrecheckResultMeta {
                status_code: StatusCode::new(412),
                cmd_bytes: 25,
                reply_bytes: 31,
                timings: Some((11, 22, 33)),
            },
            PrecheckHit::Availability(StatusCode::new(412)),
        );

        assert!(matches!(result, QueryAttemptResult::Error));
        let snapshot = deps.metrics.snapshot(None);
        let backend = &snapshot.backend_stats[0];
        assert_eq!(backend.total_commands.get(), 1);
        assert_eq!(backend.bytes_sent.as_u64(), 25);
        assert_eq!(backend.bytes_received.as_u64(), 31);
        assert_eq!(backend.ttfb_count.get(), 1);
        assert_eq!(backend.errors_4xx.get(), 1);
        assert_eq!(backend.errors_5xx.get(), 0);
        assert_eq!(backend.errors.get(), 1);
    }

    #[test]
    fn classify_precheck_result_records_5xx_as_error() {
        let backend_id = BackendId::from_index(0);
        let deps = test_owned_deps(1);

        let result = classify_precheck_result(
            &deps,
            &eligible(backend_id),
            PrecheckResultMeta {
                status_code: StatusCode::new(502),
                cmd_bytes: 24,
                reply_bytes: 20,
                timings: None,
            },
            PrecheckHit::Availability(StatusCode::new(502)),
        );

        assert!(matches!(result, QueryAttemptResult::Error));
        let snapshot = deps.metrics.snapshot(None);
        let backend = &snapshot.backend_stats[0];
        assert_eq!(backend.total_commands.get(), 1);
        assert_eq!(backend.bytes_sent.as_u64(), 24);
        assert_eq!(backend.bytes_received.as_u64(), 20);
        assert_eq!(backend.errors_4xx.get(), 0);
        assert_eq!(backend.errors_5xx.get(), 1);
        assert_eq!(backend.errors.get(), 1);
    }

    async fn spawn_truncated_precheck_server() -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                if let Ok((mut stream, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let _ = stream.write_all(b"200 mock\r\n").await;
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf).await;
                        let _ = stream
                            .write_all(b"220 0 <test@example.com>\r\npartial body")
                            .await;
                        let _ = stream.shutdown().await;
                    });
                }
            }
        });

        addr
    }

    async fn spawn_extra_response_precheck_server() -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                if let Ok((mut stream, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let _ = stream.write_all(b"200 mock\r\n").await;
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf).await;
                        let _ = stream
                            .write_all(
                                b"220 0 <test@example.com>\r\nbody\r\n.\r\n430 No such article\r\n",
                            )
                            .await;
                        let _ = stream.shutdown().await;
                    });
                }
            }
        });

        addr
    }

    async fn spawn_retained_article_precheck_server() -> std::net::SocketAddr {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let mut reader = BufReader::new(stream);
                let _ = reader.get_mut().write_all(b"200 mock\r\n").await;
                let mut command = Vec::new();
                loop {
                    command.clear();
                    if reader.read_until(b'\n', &mut command).await.is_err() {
                        break;
                    }
                    let response = match crate::protocol::RequestContext::parse(&command)
                        .map(|request| request.kind())
                    {
                        Some(crate::protocol::RequestKind::Article) => {
                            b"220 0 <test@example.com>\r\nbody\r\n.\r\n".as_slice()
                        }
                        Some(crate::protocol::RequestKind::Date) => {
                            b"111 20260526120000\r\n".as_slice()
                        }
                        _ => b"200 mock setup complete\r\n".as_slice(),
                    };
                    if reader.get_mut().write_all(response).await.is_err() {
                        break;
                    }
                }
            }
        });

        addr
    }

    async fn spawn_large_article_precheck_server() -> std::net::SocketAddr {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            loop {
                if let Ok((mut stream, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let _ = stream.write_all(b"200 mock\r\n").await;
                        let mut reader = BufReader::new(stream);
                        let mut command = Vec::new();
                        loop {
                            command.clear();
                            if reader.read_until(b'\n', &mut command).await.is_err() {
                                return;
                            }
                            if matches!(
                                crate::protocol::RequestContext::parse(&command)
                                    .map(|request| request.kind()),
                                Some(crate::protocol::RequestKind::Article)
                            ) {
                                break;
                            }
                            let response = match crate::protocol::RequestContext::parse(&command)
                                .map(|request| request.kind())
                            {
                                Some(crate::protocol::RequestKind::Date) => {
                                    b"111 20260526120000\r\n".as_slice()
                                }
                                _ => b"200 mock setup complete\r\n".as_slice(),
                            };
                            if reader.get_mut().write_all(response).await.is_err() {
                                return;
                            }
                        }
                        let oversized_payload = vec![b'x'; 4 * 1024 * 1024 + 1];
                        let stream = reader.get_mut();
                        let _ = stream.write_all(b"220 0 <test@example.com>\r\n").await;
                        let _ = stream.write_all(&oversized_payload).await;
                        let _ = stream.write_all(b"\r\n.\r\n").await;
                    });
                }
            }
        });

        addr
    }

    fn selector_with_backend(
        addr: std::net::SocketAddr,
        max_connections: usize,
    ) -> (BackendSelector, BackendId) {
        use crate::pool::DeadpoolConnectionProvider;
        use crate::types::ServerName;

        let mut selector = BackendSelector::new();
        let backend_id = BackendId::from_index(0);
        let provider = DeadpoolConnectionProvider::new(
            "127.0.0.1".to_string(),
            addr.port(),
            "test".to_string(),
            max_connections,
            None,
            None,
        );
        selector.add_backend(
            ServerName::try_new("test-server".to_string()).unwrap(),
            provider,
            0,
        );
        (selector, backend_id)
    }

    #[tokio::test]
    async fn query_backend_returns_error_on_truncated_response_body() {
        let addr = spawn_truncated_precheck_server().await;

        let (selector, backend_id) = selector_with_backend(addr, 2);

        let deps = OwnedDeps {
            router: Arc::new(selector),
            cache: Arc::new(UnifiedCache::memory(100, Duration::from_secs(60))),
            buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 2),
            metrics: MetricsCollector::new(1),
        };

        let request =
            RequestContext::parse(b"ARTICLE <test@example.com>\r\n").expect("valid request line");
        let result = query_backend(&deps, eligible(backend_id), &request).await;
        assert!(matches!(result, QueryResult::Error));
    }

    #[tokio::test]
    async fn query_backend_returns_error_on_extra_precheck_response() {
        let addr = spawn_extra_response_precheck_server().await;

        let (selector, backend_id) = selector_with_backend(addr, 2);

        let deps = OwnedDeps {
            router: Arc::new(selector),
            cache: Arc::new(UnifiedCache::memory(100, Duration::from_secs(60))),
            buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 2),
            metrics: MetricsCollector::new(1),
        };

        let request =
            RequestContext::parse(b"ARTICLE <test@example.com>\r\n").expect("valid request line");
        let result = query_backend(&deps, eligible(backend_id), &request).await;
        assert!(matches!(result, QueryResult::Error));
    }

    #[tokio::test]
    async fn query_backend_treats_oversized_precheck_hit_as_availability() {
        let addr = spawn_large_article_precheck_server().await;
        let (selector, backend_id) = selector_with_backend(addr, 1);

        let deps = OwnedDeps {
            router: Arc::new(selector),
            cache: Arc::new(UnifiedCache::memory(100, Duration::from_secs(60))),
            buffer_pool: BufferPool::new(BufferSize::try_new(65536).unwrap(), 2),
            metrics: MetricsCollector::new(1),
        };

        let request =
            RequestContext::parse(b"ARTICLE <test@example.com>\r\n").expect("valid request line");
        let result = query_backend(&deps, eligible(backend_id), &request).await;

        assert!(matches!(
            result,
            QueryResult::Found(backend, PrecheckHit::Availability(status))
                if backend == backend_id && status == StatusCode::new(220)
        ));
    }

    #[tokio::test]
    async fn query_backend_retains_framer_bound_cache_capture() {
        let addr = spawn_retained_article_precheck_server().await;
        let (selector, backend_id) = selector_with_backend(addr, 1);

        let deps = OwnedDeps {
            router: Arc::new(selector),
            cache: Arc::new(UnifiedCache::memory(100, Duration::from_secs(60))),
            buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 1),
            metrics: MetricsCollector::new(1),
        };
        let request =
            RequestContext::parse(b"ARTICLE <test@example.com>\r\n").expect("valid request line");

        let result = query_backend(&deps, eligible(backend_id), &request).await;

        assert!(
            matches!(
                &result,
                QueryResult::Found(
                    id,
                    PrecheckHit::Payload(_)
                ) if id == &backend_id
            ),
            "unexpected precheck result: {result:?}"
        );
    }

    #[tokio::test]
    async fn cache_precheck_availability_hit_does_not_persist_positive_entry() {
        use crate::types::BackendId;

        let backend_id = BackendId::from_index(0);
        let cache = UnifiedCache::availability(std::time::Duration::MAX);
        let msg_id = MessageId::new("<test@example.com>".to_string()).unwrap();

        cache_precheck_hit(
            &cache,
            msg_id.to_owned(),
            backend_id,
            PrecheckHit::Availability(StatusCode::new(223)),
            crate::cache::ttl::CacheTier::new(0),
        )
        .await;

        assert!(
            cache.get(&msg_id).await.is_none(),
            "availability-only index should persist negatives, not optimistic positive hits"
        );
    }

    #[tokio::test]
    async fn execute_backend_query_rejects_340_and_retires_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let accepts = Arc::clone(&accept_count);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepts.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    if reader.get_mut().write_all(b"200 mock\r\n").await.is_err() {
                        return;
                    }
                    let mut command = Vec::new();
                    loop {
                        command.clear();
                        match reader.read_until(b'\n', &mut command).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let response = match RequestContext::parse(&command)
                                    .map(|request| request.kind())
                                {
                                    Some(crate::protocol::RequestKind::Article) => {
                                        b"340 Send more input\r\n".as_slice()
                                    }
                                    Some(crate::protocol::RequestKind::Date) => {
                                        b"111 20260526120000\r\n".as_slice()
                                    }
                                    _ => b"200 mock setup complete\r\n".as_slice(),
                                };
                                if reader.get_mut().write_all(response).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        let (selector, backend_id) = selector_with_backend(addr, 1);
        let provider = selector.backend_provider(backend_id).unwrap().clone();
        let deps = OwnedDeps {
            router: Arc::new(selector),
            cache: Arc::new(UnifiedCache::memory(100, Duration::from_secs(60))),
            buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 2),
            metrics: MetricsCollector::new(1),
        };
        let request =
            RequestContext::parse(b"ARTICLE <test340@example.com>\r\n").expect("valid request");

        let result = execute_backend_query(&deps, &provider, &eligible(backend_id), &request).await;
        assert!(result.is_err(), "340 continuation reply must fail precheck");

        let fresh = provider.checkout_connection_guard().await.unwrap();
        fresh.release();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "340 precheck reply must retire the backend connection"
        );
    }

    #[tokio::test]
    async fn execute_backend_query_times_out_silent_backend_retires_lease_and_skips_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let accepts = Arc::clone(&accept_count);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let conn_num = accepts.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    if reader.get_mut().write_all(b"200 mock\r\n").await.is_err() {
                        return;
                    }
                    let mut command = Vec::new();
                    loop {
                        command.clear();
                        match reader.read_until(b'\n', &mut command).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => match RequestContext::parse(&command).map(|r| r.kind()) {
                                Some(crate::protocol::RequestKind::Stat) if conn_num == 0 => {
                                    std::future::pending::<()>().await;
                                }
                                Some(crate::protocol::RequestKind::Stat) => {
                                    let _ = reader
                                        .get_mut()
                                        .write_all(b"223 0 <silent@example.com>\r\n")
                                        .await;
                                }
                                Some(crate::protocol::RequestKind::Date) => {
                                    let _ =
                                        reader.get_mut().write_all(b"111 20260526120000\r\n").await;
                                }
                                _ => {
                                    let _ = reader
                                        .get_mut()
                                        .write_all(b"200 mock setup complete\r\n")
                                        .await;
                                }
                            },
                        }
                    }
                });
            }
        });

        let (selector, backend_id) = selector_with_backend(addr, 2);
        let provider = selector.backend_provider(backend_id).unwrap().clone();
        let deps = OwnedDeps {
            router: Arc::new(selector),
            cache: Arc::new(UnifiedCache::memory(100, Duration::from_secs(60))),
            buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 2),
            metrics: MetricsCollector::new(1),
        };
        let request =
            RequestContext::parse(b"STAT <silent@example.com>\r\n").expect("valid request");

        let started = tokio::time::Instant::now();
        let result = query_backend(&deps, eligible(backend_id), &request).await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, QueryResult::Error),
            "timed-out precheck must be inconclusive, got {result:?}"
        );
        assert!(
            elapsed >= crate::constants::timeout::PRECHECK_QUERY
                && elapsed < crate::constants::timeout::PRECHECK_QUERY + Duration::from_secs(1),
            "silent precheck should settle at PRECHECK_QUERY without retrying, elapsed={elapsed:?}"
        );
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            1,
            "timed-out precheck should not open a second retry connection"
        );

        let fresh = provider.checkout_connection_guard().await.unwrap();
        fresh.release();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "timed-out precheck must retire its backend lease"
        );
    }

    #[tokio::test]
    async fn execute_backend_query_times_out_partial_status_and_stalled_body() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        for partial_payload in [
            b"221 0".as_slice(),
            b"221 0 <stalled@example.com>\r\nSubject: incomplete\r\n".as_slice(),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let accept_count = Arc::new(AtomicUsize::new(0));
            let accepts = Arc::clone(&accept_count);

            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let conn_num = accepts.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(stream);
                        if reader.get_mut().write_all(b"200 mock\r\n").await.is_err() {
                            return;
                        }
                        let mut command = Vec::new();
                        loop {
                            command.clear();
                            match reader.read_until(b'\n', &mut command).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => match RequestContext::parse(&command).map(|r| r.kind()) {
                                    Some(crate::protocol::RequestKind::Head) if conn_num == 0 => {
                                        let _ = reader.get_mut().write_all(partial_payload).await;
                                        std::future::pending::<()>().await;
                                    }
                                    Some(crate::protocol::RequestKind::Date) => {
                                        let _ = reader
                                            .get_mut()
                                            .write_all(b"111 20260526120000\r\n")
                                            .await;
                                    }
                                    _ => {
                                        let _ = reader
                                            .get_mut()
                                            .write_all(b"200 mock setup complete\r\n")
                                            .await;
                                    }
                                },
                            }
                        }
                    });
                }
            });

            let (selector, backend_id) = selector_with_backend(addr, 2);
            let provider = selector.backend_provider(backend_id).unwrap().clone();
            let deps = OwnedDeps {
                router: Arc::new(selector),
                cache: Arc::new(UnifiedCache::memory(100, Duration::from_secs(60))),
                buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 2),
                metrics: MetricsCollector::new(1),
            };
            let request =
                RequestContext::parse(b"HEAD <stalled@example.com>\r\n").expect("valid request");

            let started = tokio::time::Instant::now();
            let err = execute_backend_query(&deps, &provider, &eligible(backend_id), &request)
                .await
                .expect_err("partial precheck reply must time out");
            let elapsed = started.elapsed();

            assert!(is_precheck_timeout(&err), "expected timeout error: {err:?}");
            assert!(
                elapsed >= crate::constants::timeout::PRECHECK_QUERY
                    && elapsed < crate::constants::timeout::PRECHECK_QUERY + Duration::from_secs(1),
                "partial precheck reply should time out at PRECHECK_QUERY, elapsed={elapsed:?}"
            );

            let fresh = provider.checkout_connection_guard().await.unwrap();
            fresh.release();
            assert_eq!(
                accept_count.load(Ordering::SeqCst),
                2,
                "partial precheck timeout must retire the dirty backend connection"
            );
        }
    }

    #[tokio::test]
    async fn execute_backend_query_allows_slow_setup_beyond_precheck_query_timeout() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let mut reader = BufReader::new(stream);
                // Exceed PRECHECK_QUERY (2s) during initial connection setup while staying under CONNECTION (10s).
                tokio::time::sleep(
                    crate::constants::timeout::PRECHECK_QUERY + Duration::from_secs(1),
                )
                .await;
                if reader.get_mut().write_all(b"200 mock\r\n").await.is_err() {
                    return;
                }
                let mut command = Vec::new();
                loop {
                    command.clear();
                    match reader.read_until(b'\n', &mut command).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let response = match RequestContext::parse(&command).map(|r| r.kind()) {
                                Some(crate::protocol::RequestKind::Stat) => {
                                    b"223 0 <slow-setup@example.com>\r\n".as_slice()
                                }
                                Some(crate::protocol::RequestKind::Date) => {
                                    b"111 20260526120000\r\n".as_slice()
                                }
                                _ => b"200 mock setup complete\r\n".as_slice(),
                            };
                            if reader.get_mut().write_all(response).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });

        let (selector, backend_id) = selector_with_backend(addr, 1);
        let deps = OwnedDeps {
            router: Arc::new(selector),
            cache: Arc::new(UnifiedCache::memory(100, Duration::from_secs(60))),
            buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 2),
            metrics: MetricsCollector::new(1),
        };
        let request =
            RequestContext::parse(b"STAT <slow-setup@example.com>\r\n").expect("valid request");

        let result = query_backend(&deps, eligible(backend_id), &request).await;
        assert!(
            matches!(result, QueryResult::Found(id, _) if id == backend_id),
            "slow connection setup under CONNECTION timeout should succeed once exchange is prompt, got {result:?}"
        );
    }

    #[tokio::test]
    async fn silent_backend_bounds_racing_and_non_racing_tiers_without_recording_miss_or_skipping_tier()
     {
        use crate::pool::DeadpoolConnectionProvider;
        use crate::types::ServerName;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        #[derive(Clone, Copy)]
        enum MockPrecheckBehavior {
            Silent,
            Missing,
            Found,
        }

        async fn spawn_mode_server(
            behavior: MockPrecheckBehavior,
            stat_hits: Arc<AtomicUsize>,
        ) -> std::net::SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let stat_hits = Arc::clone(&stat_hits);
                    tokio::spawn(async move {
                        let mut reader = BufReader::new(stream);
                        if reader.get_mut().write_all(b"200 mock\r\n").await.is_err() {
                            return;
                        }
                        let mut command = Vec::new();
                        loop {
                            command.clear();
                            match reader.read_until(b'\n', &mut command).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => match RequestContext::parse(&command).map(|r| r.kind()) {
                                    Some(crate::protocol::RequestKind::Stat) => {
                                        stat_hits.fetch_add(1, Ordering::SeqCst);
                                        match behavior {
                                            MockPrecheckBehavior::Silent => {
                                                std::future::pending::<()>().await;
                                            }
                                            MockPrecheckBehavior::Missing => {
                                                let _ = reader
                                                    .get_mut()
                                                    .write_all(b"430 Missing\r\n")
                                                    .await;
                                            }
                                            MockPrecheckBehavior::Found => {
                                                let _ = reader
                                                    .get_mut()
                                                    .write_all(b"223 0 <tier@example.com>\r\n")
                                                    .await;
                                            }
                                        }
                                    }
                                    Some(crate::protocol::RequestKind::Date) => {
                                        let _ = reader
                                            .get_mut()
                                            .write_all(b"111 20260526120000\r\n")
                                            .await;
                                    }
                                    _ => {
                                        let _ = reader
                                            .get_mut()
                                            .write_all(b"200 mock setup complete\r\n")
                                            .await;
                                    }
                                },
                            }
                        }
                    });
                }
            });
            addr
        }

        let silent_hits = Arc::new(AtomicUsize::new(0));
        let missing_hits = Arc::new(AtomicUsize::new(0));
        let tier1_hits = Arc::new(AtomicUsize::new(0));

        let silent_addr =
            spawn_mode_server(MockPrecheckBehavior::Silent, Arc::clone(&silent_hits)).await;
        let missing_addr =
            spawn_mode_server(MockPrecheckBehavior::Missing, Arc::clone(&missing_hits)).await;
        let tier1_addr =
            spawn_mode_server(MockPrecheckBehavior::Found, Arc::clone(&tier1_hits)).await;

        let mut selector = BackendSelector::new();
        for (name, addr, tier) in [
            ("tier0-silent", silent_addr, 0),
            ("tier0-missing", missing_addr, 0),
            ("tier1-backup", tier1_addr, 1),
        ] {
            selector.add_backend(
                ServerName::try_new(name.to_string()).unwrap(),
                DeadpoolConnectionProvider::new(
                    "127.0.0.1".to_string(),
                    addr.port(),
                    name.to_string(),
                    2,
                    None,
                    None,
                ),
                tier,
            );
        }

        let cache = Arc::new(UnifiedCache::availability(Duration::from_secs(60)));
        let deps = OwnedDeps {
            router: Arc::new(selector),
            cache: Arc::clone(&cache),
            buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 6),
            metrics: MetricsCollector::new(3),
        };
        let request = RequestContext::parse(b"STAT <tier@example.com>\r\n").expect("valid request");
        let msg_id = MessageId::new("<tier@example.com>".to_string()).unwrap();
        let silent_slot = deps
            .router
            .availability_slot(BackendId::from_index(0))
            .unwrap();
        let missing_slot = deps
            .router
            .availability_slot(BackendId::from_index(1))
            .unwrap();

        // Non-racing tier query
        let t0 = tokio::time::Instant::now();
        let non_racing = query_all_backends(&deps, &request, &ArticleAvailability::new()).await;
        let non_racing_elapsed = t0.elapsed();
        assert!(
            non_racing_elapsed >= crate::constants::timeout::PRECHECK_QUERY
                && non_racing_elapsed
                    < crate::constants::timeout::PRECHECK_QUERY + Duration::from_secs(1),
            "non-racing tier should settle at PRECHECK_QUERY, elapsed={non_racing_elapsed:?}"
        );
        let (found, availability) = summarize(non_racing);
        assert!(found.is_none());
        assert!(!availability.is_missing_slot(silent_slot));
        assert!(availability.is_missing_slot(missing_slot));
        assert_eq!(
            tier1_hits.load(Ordering::SeqCst),
            0,
            "strict tier ordering must not probe tier 1 after inconclusive tier 0"
        );

        // Racing tier query
        let t1 = tokio::time::Instant::now();
        let racing =
            query_all_backends_racing(&deps, &request, &msg_id, &mut ArticleAvailability::new())
                .await;
        let racing_elapsed = t1.elapsed();
        assert!(
            matches!(racing, RacingQueryOutcome::Inconclusive),
            "racing tier with silent peer must be inconclusive, got {racing:?}"
        );
        assert!(
            racing_elapsed >= crate::constants::timeout::PRECHECK_QUERY
                && racing_elapsed
                    < crate::constants::timeout::PRECHECK_QUERY + Duration::from_secs(1),
            "racing tier should settle at PRECHECK_QUERY, elapsed={racing_elapsed:?}"
        );
        let cached = cache.get(&msg_id).await.expect("430 fact should be cached");
        assert!(
            !cached.availability().is_missing_slot(silent_slot),
            "timed-out backend must never be recorded as 430 missing"
        );
        assert!(
            cached.availability().is_missing_slot(missing_slot),
            "confirmed 430 peer must be recorded as missing"
        );
        assert_eq!(
            tier1_hits.load(Ordering::SeqCst),
            0,
            "racing precheck must preserve strict tier handling when tier 0 is inconclusive"
        );
    }

    #[tokio::test]
    async fn execute_backend_query_bounds_full_pool_wait_at_probe_pool_wait() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    if w.write_all(b"200 mock\r\n").await.is_err() {
                        return;
                    }
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let reply = match RequestContext::parse(line.as_bytes()).map(|r| r.kind()) {
                            Some(crate::protocol::RequestKind::Compress) => {
                                b"500 unsupported\r\n".as_slice()
                            }
                            _ => b"200 ok\r\n".as_slice(),
                        };
                        if w.write_all(reply).await.is_err() {
                            break;
                        }
                        line.clear();
                    }
                });
            }
        });

        let (selector, backend_id) = selector_with_backend(addr, 1);
        let provider = selector.backend_provider(backend_id).unwrap().clone();
        let held = provider.checkout_connection_guard().await.unwrap();

        let deps = OwnedDeps {
            router: Arc::new(selector),
            cache: Arc::new(UnifiedCache::availability(Duration::from_secs(60))),
            buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 2),
            metrics: MetricsCollector::new(1),
        };
        let request =
            RequestContext::parse(b"STAT <full-pool@example.com>\r\n").expect("valid request");

        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let result = query_backend(&deps, eligible(backend_id), &request).await;
        let elapsed = started.elapsed();

        assert!(
            matches!(result, QueryResult::Error),
            "saturated precheck pool must settle as inconclusive, got {result:?}"
        );
        assert!(
            elapsed >= crate::constants::timeout::PROBE_POOL_WAIT
                && elapsed
                    < crate::constants::timeout::PROBE_POOL_WAIT + Duration::from_millis(200),
            "full-pool precheck must expire at PROBE_POOL_WAIT ({:?}), elapsed={elapsed:?}",
            crate::constants::timeout::PROBE_POOL_WAIT
        );
        assert!(!provider.has_checkout_waiters());
        assert!(!provider.has_waiting_stateful_borrowers());
        assert_eq!(deps.router.backend_load(backend_id).unwrap().get(), 0);

        held.release();
        tokio::time::resume();
        server.abort();
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(16))]
        #[test]
        fn query_backend_returns_pending_count_to_zero_across_completion_and_cancellation(
            ops in proptest::collection::vec((proptest::bool::ANY, proptest::bool::ANY), 1..10),
        ) {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            use tokio::net::TcpListener;

            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();

                let server_task = tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        tokio::spawn(async move {
                            let mut reader = BufReader::new(stream);
                            if reader.get_mut().write_all(b"200 mock\r\n").await.is_err() {
                                return;
                            }
                            let mut command = Vec::new();
                            loop {
                                command.clear();
                                match reader.read_until(b'\n', &mut command).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {
                                        let kind = RequestContext::parse(&command)
                                            .map(|request| request.kind());
                                        let target = std::str::from_utf8(&command)
                                            .ok()
                                            .and_then(|line| line.split_whitespace().nth(1))
                                            .unwrap_or("");
                                        let response = match kind {
                                            Some(crate::protocol::RequestKind::Stat) => {
                                                if target.contains("slow") {
                                                    tokio::time::sleep(Duration::from_millis(500)).await;
                                                    b"430 Missing after delay\r\n".as_slice()
                                                } else if target.contains("found") {
                                                    b"223 0 <found@example.com>\r\n".as_slice()
                                                } else {
                                                    b"430 Missing\r\n".as_slice()
                                                }
                                            }
                                            Some(crate::protocol::RequestKind::Date) => {
                                                b"111 20260526120000\r\n".as_slice()
                                            }
                                            _ => b"200 mock setup complete\r\n".as_slice(),
                                        };
                                        if reader.get_mut().write_all(response).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        });
                    }
                });

                let (selector, backend_id) = selector_with_backend(addr, 8);
                let deps = OwnedDeps {
                    router: Arc::new(selector),
                    cache: Arc::new(UnifiedCache::memory(100, Duration::from_secs(60))),
                    buffer_pool: BufferPool::new(BufferSize::try_new(4096).unwrap(), 16),
                    metrics: MetricsCollector::new(1),
                };

                let mut handles = Vec::with_capacity(ops.len());
                for (idx, (found, cancel_midflight)) in ops.into_iter().enumerate() {
                    let deps_cloned = OwnedDeps {
                        router: Arc::clone(&deps.router),
                        cache: Arc::clone(&deps.cache),
                        buffer_pool: deps.buffer_pool.clone(),
                        metrics: deps.metrics.clone(),
                    };
                    let tag = if cancel_midflight {
                        "slow"
                    } else if found {
                        "found"
                    } else {
                        "miss"
                    };
                    let cmd = format!("STAT <{tag}-{idx}@example.com>\r\n");
                    let req = RequestContext::parse(cmd.as_bytes()).unwrap();
                    let handle = tokio::spawn(async move {
                        query_backend(&deps_cloned, eligible(backend_id), &req).await
                    });
                    handles.push((cancel_midflight, handle));
                }

                // Wait briefly so slow queries enter execute_backend_query with PendingCount active.
                tokio::time::sleep(Duration::from_millis(25)).await;
                for (cancel_midflight, handle) in handles {
                    if cancel_midflight {
                        handle.abort();
                    }
                    let _ = handle.await;
                }

                assert_eq!(
                    deps.router.backend_load(backend_id).unwrap().get(),
                    0,
                    "PendingCount must return to 0 after completing or cancelling queries"
                );
                server_task.abort();
            });
        }
    }

    #[tokio::test]
    async fn adaptive_precheck_accounts_exact_wire_bytes_for_stat_head_and_checkout_failure() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let stat_hit_reply = b"223 0 <pc-hit@example.com> status\r\n";
        let stat_miss_reply = b"430 No such article\r\n";
        let head_hit_reply =
            b"221 0 <pc-head@example.com> head\r\nSubject: Precheck\r\nMessage-ID: <pc-head@example.com>\r\n.\r\n";
        let fatal_480_reply = b"480 Authentication required\r\n";

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut reader = BufReader::new(r);
                    if w.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let parsed = RequestContext::parse(line.as_bytes());
                        let msg_id = parsed
                            .as_ref()
                            .and_then(RequestContext::message_id)
                            .unwrap_or("");
                        let reply: &[u8] = match parsed.as_ref().map(RequestContext::kind) {
                            Some(crate::protocol::RequestKind::Quit) => {
                                let _ = w.write_all(b"205 Goodbye\r\n").await;
                                break;
                            }
                            Some(crate::protocol::RequestKind::Stat) => match msg_id {
                                "<pc-hit@example.com>" => stat_hit_reply,
                                "<pc-miss@example.com>" => stat_miss_reply,
                                "<pc-fatal@example.com>" => fatal_480_reply,
                                _ => stat_miss_reply,
                            },
                            Some(crate::protocol::RequestKind::Head) => head_hit_reply,
                            _ => b"200 OK\r\n",
                        };
                        if w.write_all(reply).await.is_err() {
                            break;
                        }
                        line.clear();
                    }
                });
            }
        });

        let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(1)
            .build()
            .unwrap();
        let mut router = BackendSelector::new();
        let backend_id = router.add_backend(
            crate::types::ServerName::try_new("pc-b0").unwrap(),
            provider.clone(),
            0,
        );
        let deps = OwnedDeps {
            router: Arc::new(router),
            cache: Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60))),
            buffer_pool: BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
            metrics: MetricsCollector::new(1),
        };

        // 1. STAT hit (223)
        let stat_hit_cmd = b"STAT <pc-hit@example.com>\r\n";
        let req_hit = RequestContext::parse(stat_hit_cmd).unwrap();
        assert!(matches!(
            query_backend(&deps, eligible(backend_id), &req_hit).await,
            QueryResult::Found(_, _)
        ));
        let snap1 = deps.metrics.snapshot(None);
        assert_eq!(snap1.backend_stats[0].total_commands.get(), 1);
        assert_eq!(
            snap1.backend_stats[0].bytes_sent.as_u64(),
            stat_hit_cmd.len() as u64
        );
        assert_eq!(
            snap1.backend_stats[0].bytes_received.as_u64(),
            stat_hit_reply.len() as u64
        );

        // 2. STAT miss (430)
        let stat_miss_cmd = b"STAT <pc-miss@example.com>\r\n";
        let req_miss = RequestContext::parse(stat_miss_cmd).unwrap();
        assert!(matches!(
            query_backend(&deps, eligible(backend_id), &req_miss).await,
            QueryResult::Missing(_)
        ));
        let snap2 = deps.metrics.snapshot(None);
        assert_eq!(snap2.backend_stats[0].total_commands.get(), 2);
        assert_eq!(
            snap2.backend_stats[0].bytes_sent.as_u64(),
            (stat_hit_cmd.len() + stat_miss_cmd.len()) as u64
        );
        assert_eq!(
            snap2.backend_stats[0].bytes_received.as_u64(),
            (stat_hit_reply.len() + stat_miss_reply.len()) as u64
        );

        // 3. HEAD multiline hit (221) with payload capture
        let head_cmd = b"HEAD <pc-head@example.com>\r\n";
        let req_head = RequestContext::parse(head_cmd).unwrap();
        assert!(matches!(
            query_backend(&deps, eligible(backend_id), &req_head).await,
            QueryResult::Found(_, PrecheckHit::Payload(_))
        ));
        let snap3 = deps.metrics.snapshot(None);
        assert_eq!(snap3.backend_stats[0].total_commands.get(), 3);
        assert_eq!(
            snap3.backend_stats[0].bytes_sent.as_u64(),
            (stat_hit_cmd.len() + stat_miss_cmd.len() + head_cmd.len()) as u64
        );
        assert_eq!(
            snap3.backend_stats[0].bytes_received.as_u64(),
            (stat_hit_reply.len() + stat_miss_reply.len() + head_hit_reply.len()) as u64
        );

        // 4. Session-fatal 480 retires the connection and retries once via retry_once!,
        //    so two wire exchanges are sent and counted without returning Missing.
        let fatal_cmd = b"STAT <pc-fatal@example.com>\r\n";
        let req_fatal = RequestContext::parse(fatal_cmd).unwrap();
        assert!(matches!(
            query_backend(&deps, eligible(backend_id), &req_fatal).await,
            QueryResult::Error
        ));
        let snap4 = deps.metrics.snapshot(None);
        assert_eq!(snap4.backend_stats[0].total_commands.get(), 5);
        assert_eq!(
            snap4.backend_stats[0].bytes_sent.as_u64(),
            (stat_hit_cmd.len() + stat_miss_cmd.len() + head_cmd.len() + 2 * fatal_cmd.len())
                as u64
        );
        assert_eq!(
            snap4.backend_stats[0].bytes_received.as_u64(),
            (stat_hit_reply.len()
                + stat_miss_reply.len()
                + head_hit_reply.len()
                + 2 * fatal_480_reply.len()) as u64
        );

        // 5. Checkout failure adds zero commands and zero wire bytes.
        let held = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        tokio::time::pause();
        assert!(matches!(
            query_backend(&deps, eligible(backend_id), &req_hit).await,
            QueryResult::Error
        ));
        tokio::time::resume();
        drop(held);

        let snap5 = deps.metrics.snapshot(None);
        assert_eq!(
            snap5.backend_stats[0].total_commands.get(),
            snap4.backend_stats[0].total_commands.get()
        );
        assert_eq!(
            snap5.backend_stats[0].bytes_sent.as_u64(),
            snap4.backend_stats[0].bytes_sent.as_u64()
        );
        assert_eq!(
            snap5.backend_stats[0].bytes_received.as_u64(),
            snap4.backend_stats[0].bytes_received.as_u64()
        );

        server_task.abort();
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

        #[test]
        fn prop_adaptive_precheck_accounts_exact_wire_bytes_and_errors_across_outcomes(
            ops in proptest::collection::vec((0u8..5u8, 0usize..64usize), 1..=12),
        ) {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            use tokio::net::TcpListener;

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let stat_hit = b"223 0 <hit@example.com> status\r\n";
                let stat_miss = b"430 No such article\r\n";
                let fatal_480 = b"480 Authentication required\r\n";
                let err_502 = b"502 Service unavailable\r\n";

                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let server_task = tokio::spawn(async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        tokio::spawn(async move {
                            let (r, mut w) = stream.into_split();
                            let mut reader = BufReader::new(r);
                            if w.write_all(b"200 Ready\r\n").await.is_err() {
                                return;
                            }
                            let mut line = String::new();
                            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                                let parsed = RequestContext::parse(line.as_bytes());
                                let msg_id = parsed
                                    .as_ref()
                                    .and_then(RequestContext::message_id)
                                    .unwrap_or("");
                                let reply: Vec<u8> = match parsed.as_ref().map(RequestContext::kind) {
                                    Some(crate::protocol::RequestKind::Quit) => {
                                        let _ = w.write_all(b"205 Goodbye\r\n").await;
                                        break;
                                    }
                                    Some(crate::protocol::RequestKind::Head) => {
                                        let pad_len = msg_id
                                            .strip_prefix("<head-")
                                            .and_then(|s| s.split('-').next())
                                            .and_then(|n| n.parse::<usize>().ok())
                                            .unwrap_or(0);
                                        let pad: String = std::iter::repeat_n('h', pad_len).collect();
                                        format!("221 0 {msg_id} head\r\nSubject: {pad}\r\n.\r\n")
                                            .into_bytes()
                                    }
                                    Some(crate::protocol::RequestKind::Stat) => {
                                        match msg_id.split('-').next() {
                                            Some("<hit") => stat_hit.to_vec(),
                                            Some("<miss") => stat_miss.to_vec(),
                                            Some("<fatal480") => fatal_480.to_vec(),
                                            _ => err_502.to_vec(),
                                        }
                                    }
                                    _ => b"200 OK\r\n".to_vec(),
                                };
                                if w.write_all(&reply).await.is_err() {
                                    break;
                                }
                                line.clear();
                            }
                        });
                    }
                });

                let provider = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .max_connections(2)
                    .build()
                    .unwrap();
                let mut router = BackendSelector::new();
                let backend_id = router.add_backend(
                    crate::types::ServerName::try_new("pc-prop").unwrap(),
                    provider,
                    0,
                );
                let deps = OwnedDeps {
                    router: Arc::new(router),
                    cache: Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60))),
                    buffer_pool: BufferPool::new(BufferSize::try_new(8192).unwrap(), 4),
                    metrics: MetricsCollector::new(1),
                };

                let mut exp_cmds = 0u64;
                let mut exp_sent = 0u64;
                let mut exp_recv = 0u64;
                let mut exp_4xx = 0u64;
                let mut exp_5xx = 0u64;

                for (idx, (variant, pad_len)) in ops.into_iter().enumerate() {
                    match variant {
                        0 => {
                            let cmd = format!("STAT <hit-{idx}@example.com>\r\n");
                            let req = RequestContext::parse(cmd.as_bytes()).unwrap();
                            assert!(matches!(
                                query_backend(&deps, eligible(backend_id), &req).await,
                                QueryResult::Found(_, _)
                            ));
                            exp_cmds += 1;
                            exp_sent += cmd.len() as u64;
                            exp_recv += stat_hit.len() as u64;
                        }
                        1 => {
                            let cmd = format!("STAT <miss-{idx}@example.com>\r\n");
                            let req = RequestContext::parse(cmd.as_bytes()).unwrap();
                            assert!(matches!(
                                query_backend(&deps, eligible(backend_id), &req).await,
                                QueryResult::Missing(_)
                            ));
                            exp_cmds += 1;
                            exp_sent += cmd.len() as u64;
                            exp_recv += stat_miss.len() as u64;
                            exp_4xx += 1;
                        }
                        2 => {
                            let msg_id = format!("<head-{pad_len}-{idx}@example.com>");
                            let cmd = format!("HEAD {msg_id}\r\n");
                            let pad: String = std::iter::repeat_n('h', pad_len).collect();
                            let expected_reply =
                                format!("221 0 {msg_id} head\r\nSubject: {pad}\r\n.\r\n");
                            let req = RequestContext::parse(cmd.as_bytes()).unwrap();
                            assert!(matches!(
                                query_backend(&deps, eligible(backend_id), &req).await,
                                QueryResult::Found(_, _)
                            ));
                            exp_cmds += 1;
                            exp_sent += cmd.len() as u64;
                            exp_recv += expected_reply.len() as u64;
                        }
                        3 => {
                            // Session-fatal 480 retries once inside query_backend.
                            let cmd = format!("STAT <fatal480-{idx}@example.com>\r\n");
                            let req = RequestContext::parse(cmd.as_bytes()).unwrap();
                            assert!(matches!(
                                query_backend(&deps, eligible(backend_id), &req).await,
                                QueryResult::Error
                            ));
                            exp_cmds += 2;
                            exp_sent += 2 * cmd.len() as u64;
                            exp_recv += 2 * fatal_480.len() as u64;
                            exp_4xx += 2;
                        }
                        _ => {
                            // Session-fatal 502 retries once inside query_backend.
                            let cmd = format!("STAT <err502-{idx}@example.com>\r\n");
                            let req = RequestContext::parse(cmd.as_bytes()).unwrap();
                            assert!(matches!(
                                query_backend(&deps, eligible(backend_id), &req).await,
                                QueryResult::Error
                            ));
                            exp_cmds += 2;
                            exp_sent += 2 * cmd.len() as u64;
                            exp_recv += 2 * err_502.len() as u64;
                            exp_5xx += 2;
                        }
                    }
                }

                let snap = deps.metrics.snapshot(None);
                assert_eq!(snap.backend_stats[0].total_commands.get(), exp_cmds);
                assert_eq!(snap.backend_stats[0].bytes_sent.as_u64(), exp_sent);
                assert_eq!(snap.backend_stats[0].bytes_received.as_u64(), exp_recv);
                assert_eq!(snap.backend_stats[0].errors_4xx.get(), exp_4xx);
                assert_eq!(snap.backend_stats[0].errors_5xx.get(), exp_5xx);
                assert!(snap.user_stats.is_empty());

                server_task.abort();
            });
        }

        #[test]
        fn prop_adaptive_precheck_only_caches_authoritative_430_misses_across_backends(
            b0_outcome in 0u8..4u8,
            b1_outcome in 0u8..4u8,
        ) {
            // Outcomes: 0 = STAT 223, 1 = 430 Missing, 2 = 480 Fatal, 3 = 502 Fatal.
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            use tokio::net::TcpListener;

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let spawn_pc = |outcome: u8| async move {
                    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let port = listener.local_addr().unwrap().port();
                    let handle = tokio::spawn(async move {
                        while let Ok((stream, _)) = listener.accept().await {
                            tokio::spawn(async move {
                                let (r, mut w) = stream.into_split();
                                let mut reader = BufReader::new(r);
                                if w.write_all(b"200 Ready\r\n").await.is_err() {
                                    return;
                                }
                                let mut line = String::new();
                                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                                    let parsed = RequestContext::parse(line.as_bytes());
                                    let reply: &[u8] = match parsed.as_ref().map(RequestContext::kind) {
                                        Some(crate::protocol::RequestKind::Quit) => {
                                            let _ = w.write_all(b"205 Bye\r\n").await;
                                            break;
                                        }
                                        Some(crate::protocol::RequestKind::Stat) => match outcome {
                                            0 => b"223 0 <pc-race@example.com> status\r\n",
                                            1 => b"430 No such article\r\n",
                                            2 => b"480 Auth required\r\n",
                                            _ => b"502 Unavailable\r\n",
                                        },
                                        _ => b"200 OK\r\n",
                                    };
                                    if w.write_all(reply).await.is_err() {
                                        break;
                                    }
                                    line.clear();
                                }
                            });
                        }
                    });
                    (port, handle)
                };

                let (p0, s0) = spawn_pc(b0_outcome).await;
                let (p1, s1) = spawn_pc(b1_outcome).await;

                let mut router = BackendSelector::new();
                for (idx, port) in [p0, p1].into_iter().enumerate() {
                    let prov = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
                        .max_connections(2)
                        .build()
                        .unwrap();
                    router.add_backend_with_slot(
                        crate::types::ServerName::try_new(format!("pc-race-{idx}")).unwrap(),
                        prov,
                        0,
                        crate::cache::AvailabilitySlot::new(idx).unwrap(),
                    );
                }

                let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::from_secs(60)));
                let router = Arc::new(router);
                let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
                let metrics = MetricsCollector::new(2);
                let precheck_deps = PrecheckDeps {
                    router: &router,
                    cache: &cache,
                    buffer_pool: &buffer_pool,
                    metrics: &metrics,
                };

                let req = RequestContext::parse(b"STAT <pc-race@example.com>\r\n").unwrap();
                let msg_id =
                    crate::types::MessageId::new("<pc-race@example.com>".to_string()).unwrap();
                let mut caller_avail = crate::cache::ArticleAvailability::new();

                let res = precheck(&precheck_deps, &req, &msg_id, &mut caller_avail).await;
                let any_hit = b0_outcome == 0 || b1_outcome == 0;
                assert_eq!(
                    res.is_some(),
                    any_hit,
                    "precheck must return Some iff at least one backend answered 223"
                );
                if res.is_none() {
                    for (idx, outcome) in [b0_outcome, b1_outcome].into_iter().enumerate() {
                        let slot = crate::cache::AvailabilitySlot::new(idx).unwrap();
                        assert_eq!(
                            !caller_avail.should_try_slot(slot),
                            outcome == 1,
                            "precheck fallback must carry confirmed 430 directly in caller availability"
                        );
                    }
                }

                // When racing returns early on a hit, let the sibling background probe settle.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                loop {
                    cache.sync().await;
                    let avail = cache.get(&msg_id).await.map_or_else(
                        crate::cache::ArticleAvailability::new,
                        |entry| entry.availability(),
                    );
                    let b0_ok = b0_outcome != 1
                        || !avail.should_try_slot(crate::cache::AvailabilitySlot::new(0).unwrap());
                    let b1_ok = b1_outcome != 1
                        || !avail.should_try_slot(crate::cache::AvailabilitySlot::new(1).unwrap());
                    let snap = metrics.snapshot(None);
                    let cmds_done = snap.backend_stats[0].total_commands.get() >= 1
                        && snap.backend_stats[1].total_commands.get() >= 1;
                    if cmds_done && b0_ok && b1_ok {
                        break;
                    }
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "timed out waiting for precheck probes to settle (b0={b0_outcome}, b1={b1_outcome})"
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }

                let avail = cache.get(&msg_id).await.map_or_else(
                    crate::cache::ArticleAvailability::new,
                    |entry| entry.availability(),
                );
                for (idx, outcome) in [b0_outcome, b1_outcome].into_iter().enumerate() {
                    let slot = crate::cache::AvailabilitySlot::new(idx).unwrap();
                    assert_eq!(
                        !avail.should_try_slot(slot),
                        outcome == 1,
                        "only authoritative 430 (outcome=1) may mark slot {idx} missing"
                    );
                }

                s0.abort();
                s1.abort();
            });
        }
    }

    #[tokio::test]
    async fn precheck_payload_and_stat_hits_do_not_reread_cache() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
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
                            Some(crate::protocol::RequestKind::Article) => {
                                b"220 42 <p-hit@example.com>\r\nSubject: Hi\r\n\r\nBody\r\n.\r\n"
                                    .as_slice()
                            }
                            Some(crate::protocol::RequestKind::Stat) => {
                                b"223 42 <s-hit@example.com>\r\n".as_slice()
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

        let mut selector = BackendSelector::new();
        selector.add_backend(
            crate::types::ServerName::try_new("b0".to_string()).unwrap(),
            crate::pool::DeadpoolConnectionProvider::new(
                "127.0.0.1".to_string(),
                addr.port(),
                "b0".to_string(),
                2,
                None,
                None,
            ),
            0,
        );
        let router = Arc::new(selector);
        let cache = Arc::new(UnifiedCache::memory(1024 * 1024, Duration::from_secs(60)));
        let deps = PrecheckDeps {
            router: &router,
            cache: &cache,
            buffer_pool: &BufferPool::new(BufferSize::try_new(4096).unwrap(), 2),
            metrics: &MetricsCollector::new(1),
        };

        let article_req = RequestContext::parse(b"ARTICLE <p-hit@example.com>\r\n").unwrap();
        let article_id = MessageId::new("<p-hit@example.com>".to_string()).unwrap();
        let mut avail = ArticleAvailability::new();
        let res = precheck(&deps, &article_req, &article_id, &mut avail)
            .await
            .expect("article hit");
        assert!(matches!(res, PrecheckResponse::Cached(entry) if entry.is_complete_article()));

        let stat_req = RequestContext::parse(b"STAT <s-hit@example.com>\r\n").unwrap();
        let stat_id = MessageId::new("<s-hit@example.com>".to_string()).unwrap();
        let mut stat_avail = ArticleAvailability::new();
        let stat_res = precheck(&deps, &stat_req, &stat_id, &mut stat_avail)
            .await
            .expect("stat hit");
        match stat_res {
            PrecheckResponse::Cached(entry) => {
                assert!(
                    entry
                        .cached_response_for(crate::protocol::RequestKind::Stat, stat_id.as_str())
                        .is_some()
                );
            }
            PrecheckResponse::Direct(_) => panic!("expected cached STAT entry"),
        }

        let (hits, misses, _disk_hits) = cache.lookup_counts();
        assert_eq!(
            hits, 0,
            "precheck must return the upserted entry directly without a second cache.get()"
        );
        assert_eq!(
            misses, 2,
            "only the two initial precheck lookups should miss"
        );

        server.abort();
    }

    #[test]
    fn is_precheck_timeout_walks_error_chain() {
        let wrapped = crate::session::SessionError::Backend(
            anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                crate::session::multiline_framing::StatusLineTimeout {
                    buffered_bytes: 3,
                    timeout: Duration::from_secs(2),
                },
            ))
            .context("failed to splice initial backend bytes"),
        );
        assert!(is_precheck_timeout(&wrapped));
        assert_eq!(
            wrapped.same_backend_retry(),
            crate::connection_error::SameBackendRetry::Skip
        );

        let malformed =
            crate::session::SessionError::Backend(anyhow::Error::new(PrecheckMalformedStatusError));
        assert!(!is_precheck_timeout(&malformed));
    }

    #[tokio::test]
    async fn precheck_merges_late_sibling_430_when_returning_none_under_zero_ttl() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let spawn_server = |reply: &'static [u8], delay: Duration| async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(async move {
                        let (r, mut w) = socket.into_split();
                        let mut reader = BufReader::new(r);
                        let _ = w.write_all(b"200 Ready\r\n").await;
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            let req = RequestContext::parse(line.as_bytes());
                            let resp = match req.as_ref().map(RequestContext::kind) {
                                Some(crate::protocol::RequestKind::Mode) => {
                                    b"200 Reader\r\n".as_slice()
                                }
                                Some(crate::protocol::RequestKind::Compress) => {
                                    b"500 Unsupported\r\n".as_slice()
                                }
                                Some(crate::protocol::RequestKind::Stat) => {
                                    if !delay.is_zero() {
                                        tokio::time::sleep(delay).await;
                                    }
                                    reply
                                }
                                _ => b"200 OK\r\n".as_slice(),
                            };
                            if w.write_all(resp).await.is_err() {
                                break;
                            }
                            line.clear();
                        }
                    });
                }
            });
            (port, handle)
        };

        let (p0, s0) = spawn_server(b"223 0 <late-sibling@example.com>\r\n", Duration::ZERO).await;
        let (p1, s1) = spawn_server(b"430 No such article\r\n", Duration::from_millis(50)).await;

        let mut router = BackendSelector::new();
        for (idx, port) in [p0, p1].into_iter().enumerate() {
            let prov = crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
                .max_connections(2)
                .build()
                .unwrap();
            router.add_backend_with_slot(
                crate::types::ServerName::try_new(format!("pc-late-{idx}")).unwrap(),
                prov,
                0,
                crate::cache::AvailabilitySlot::new(idx).unwrap(),
            );
        }

        // Zero TTL makes cache.get() return None after cache_precheck_hit() so
        // precheck() falls back to None while the slower sibling 430 is in flight.
        let cache = Arc::new(UnifiedCache::memory(1_000_000, Duration::ZERO));
        let router = Arc::new(router);
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let metrics = MetricsCollector::new(2);
        let precheck_deps = PrecheckDeps {
            router: &router,
            cache: &cache,
            buffer_pool: &buffer_pool,
            metrics: &metrics,
        };

        let req = RequestContext::parse(b"STAT <late-sibling@example.com>\r\n").unwrap();
        let msg_id =
            crate::types::MessageId::new("<late-sibling@example.com>".to_string()).unwrap();
        let mut caller_avail = crate::cache::ArticleAvailability::new();

        let res = precheck(&precheck_deps, &req, &msg_id, &mut caller_avail).await;
        assert!(res.is_none(), "zero-TTL cache miss must return None");
        assert!(
            caller_avail.is_missing_slot(crate::cache::AvailabilitySlot::new(1).unwrap()),
            "late sibling 430 must be merged into caller availability when precheck returns None"
        );
        assert!(
            !caller_avail.is_missing_slot(crate::cache::AvailabilitySlot::new(0).unwrap()),
            "winning 223 backend must not be marked missing"
        );

        s0.abort();
        s1.abort();
    }
}
