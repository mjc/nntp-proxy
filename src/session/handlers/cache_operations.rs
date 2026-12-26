//! Cache interaction helpers for per-command routing
//!
//! Handles serving responses from cache, spawning cache upserts,
//! and tier-aware cache operations.

use super::{BackendLease, release_backend_lease};
use crate::cache::ttl::CacheTier;
use crate::cache::{ArticleAvailability, FramedChunkedResponse, UnifiedCache};
use crate::command::ArticleLookupRequest;
use crate::protocol::{
    RequestCacheEntryMetadata, RequestCacheStatus, RequestContext, RequestKind,
    RequestResponseMetadata, ResponseWireLen, StatusCode,
};
use crate::router::BackendSelector;
use crate::session::multiline_framing::CapturedChunkedResponse;
use crate::session::routing::CacheAction;
use crate::session::{ClientSession, precheck};
use crate::types::{BackendId, BackendToClientBytes, MessageId};
use anyhow::Result;
use std::sync::Arc;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tracing::{debug, warn};

/// Result of a cache lookup attempt in `try_serve_from_cache`.
///
/// Distinguishes between a full cache hit (response served), a partial hit
/// (entry existed but wasn't servable), and a complete miss (no entry in cache
/// at all). Cache metadata is recorded on the request context.
pub(super) enum CacheLookupResult {
    /// Response was served directly from cache.
    Hit,
    /// Entry existed but wasn't servable; availability metadata is recorded on the request.
    PartialHit,
    /// No entry in cache at all.
    Miss,
}

impl ClientSession {
    /// Try to serve from cache
    ///
    /// Returns `CacheLookupResult::Hit` if served, `PartialHit` if entry existed but
    /// wasn't servable, or `Miss`.
    #[cfg(test)]
    pub(super) async fn try_serve_from_cache<W>(
        &self,
        request: &mut RequestContext,
        router: &Arc<BackendSelector>,
        client_write: &mut W,
        backend_to_client_bytes: &mut BackendToClientBytes,
    ) -> Result<CacheLookupResult>
    where
        W: AsyncWrite + Unpin,
    {
        let Some(msg_id_for_lookup) = request.message_id() else {
            request.record_cache_status(RequestCacheStatus::Miss);
            return Ok(CacheLookupResult::Miss);
        };

        let cached = self.cache.get_request_message_id(msg_id_for_lookup).await;
        let mut no_lease = None;
        self.try_serve_from_cached(
            request,
            router,
            client_write,
            backend_to_client_bytes,
            cached,
            &mut no_lease,
        )
        .await
    }

    pub(super) async fn try_serve_from_cached<W>(
        &self,
        request: &mut RequestContext,
        router: &Arc<BackendSelector>,
        client_write: &mut W,
        backend_to_client_bytes: &mut BackendToClientBytes,
        cached: Option<crate::cache::CachedArticle>,
        backend_connection: &mut Option<BackendLease>,
    ) -> Result<CacheLookupResult>
    where
        W: AsyncWrite + Unpin,
    {
        let Some(msg_id_for_lookup) = request.message_id() else {
            request.record_cache_status(RequestCacheStatus::Miss);
            return Ok(CacheLookupResult::Miss);
        };

        debug!(
            "Client {} checking cache for {}",
            self.client_addr, msg_id_for_lookup
        );

        let Some(cached) = cached else {
            debug!("Cache MISS for message-ID: {}", msg_id_for_lookup);
            request.record_cache_status(RequestCacheStatus::Miss);
            return Ok(CacheLookupResult::Miss);
        };

        // Extract stored availability before any early returns so we can pass it back.
        // Cache-hit metadata should preserve both checked and missing bits; retry routing
        // can derive backend attempts later when it actually needs router.backend_count().
        let availability = cached.availability();
        request.record_cache_entry_metadata(cache_entry_metadata(&cached, &availability));

        debug!(
            "Client {} cache HIT for {} (payload_policy={:?})",
            self.client_addr,
            request.message_id().unwrap_or("<invalid>"),
            self.cache.payload_policy()
        );

        // If full article caching enabled, try to serve from cache
        if !self.cache.stores_payload_responses() {
            // Availability-only mode - spawn background precheck to update availability
            // then fall through to use availability info for routing
            if self.adaptive_precheck && request.is_stat() {
                precheck::spawn_background_precheck(
                    self.precheck_deps(router),
                    request.clone_for_background_probe(),
                    MessageId::from_borrowed(
                        request
                            .message_id()
                            .expect("cached request still has message id"),
                    )
                    .expect("cached request has validated message id")
                    .to_owned(),
                );
            }
            request.record_cache_status(RequestCacheStatus::PartialHit);
            return Ok(CacheLookupResult::PartialHit);
        }

        // Serve from cache, avoiding buffer copies for the common path. The
        // typed response view decides whether this entry satisfies the request;
        // HEAD entries, for example, are valid HEAD hits without a full body.
        let request_kind = request.kind();
        let msg_id_for_write = request
            .message_id()
            .expect("cached request still has message id");
        let Some(write) = write_cached_article_response(
            client_write,
            &cached,
            request_kind,
            msg_id_for_write,
            backend_connection,
        )
        .await?
        else {
            let status_code = cached.status_code().as_u16();
            debug!(
                "Client {} cached response (code={}) can't serve request kind {:?}",
                self.client_addr, status_code, request_kind
            );
            request.record_cache_status(RequestCacheStatus::PartialHit);
            return Ok(CacheLookupResult::PartialHit);
        };
        *backend_to_client_bytes = backend_to_client_bytes.add(write.wire_len.get());
        self.record_user_command();
        self.record_user_bytes_transferred(
            request.request_wire_len().as_u64(),
            write.wire_len.get() as u64,
        );

        request.record_cache_response(write.metadata());
        Ok(CacheLookupResult::Hit)
    }

    /// Get the tier for a backend, defaulting to 0 if router or backend not found.
    pub(super) fn tier_for_backend(&self, backend_id: BackendId) -> CacheTier {
        self.router
            .as_ref()
            .and_then(|r| r.get_tier(backend_id))
            .unwrap_or(0)
            .into()
    }

    /// Create precheck dependencies
    pub(super) const fn precheck_deps<'a>(
        &'a self,
        router: &'a Arc<BackendSelector>,
    ) -> precheck::PrecheckDeps<'a> {
        precheck::PrecheckDeps {
            router,
            cache: &self.cache,
            buffer_pool: &self.buffer_pool,
            metrics: &self.metrics,
        }
    }
}

/// Target cache and backend coordinates for background article cache updates.
pub(super) struct CacheActionTarget<'a> {
    pub(super) cache: &'a Arc<UnifiedCache>,
    pub(super) backend_id: BackendId,
    pub(super) tier: CacheTier,
}

enum CacheUpdateJob {
    UpsertFramed { buffer: Box<FramedChunkedResponse> },
    RecordBackendHasStatus { status_code: StatusCode },
    RecordBackendStat,
}

fn spawn_cache_update(
    cache: &Arc<UnifiedCache>,
    msg_id: &MessageId<'_>,
    backend: BackendId,
    tier: CacheTier,
    kind_label: &'static str,
    job: CacheUpdateJob,
) {
    let Some(update_permit) = cache.try_acquire_update() else {
        debug!("Skipping cache {kind_label} update because the update queue is full");
        return;
    };
    let cache_clone = Arc::clone(cache);
    let msg_id_owned = msg_id.to_owned();
    tokio::spawn(async move {
        let _update_permit = update_permit;
        match job {
            CacheUpdateJob::UpsertFramed { buffer } => {
                cache_clone
                    .upsert_framed_ingest(msg_id_owned, *buffer, backend, tier)
                    .await;
            }
            CacheUpdateJob::RecordBackendHasStatus { status_code } => {
                cache_clone
                    .record_backend_has_status(msg_id_owned, status_code, backend, tier)
                    .await;
            }
            CacheUpdateJob::RecordBackendStat => {
                cache_clone
                    .record_backend_stat(msg_id_owned, backend, tier)
                    .await;
            }
        }
    });
}

fn spawn_cache_upsert_framed_on(
    cache: &Arc<UnifiedCache>,
    msg_id: &MessageId<'_>,
    buffer: FramedChunkedResponse,
    backend: BackendId,
    tier: CacheTier,
) {
    if cache.stores_payload_responses() {
        spawn_cache_update(
            cache,
            msg_id,
            backend,
            tier,
            "payload",
            CacheUpdateJob::UpsertFramed {
                buffer: Box::new(buffer),
            },
        );
    }
}

fn spawn_cache_upsert_availability_on(
    cache: &Arc<UnifiedCache>,
    msg_id: &MessageId<'_>,
    status_code: StatusCode,
    backend: BackendId,
    tier: CacheTier,
) {
    if cache.records_backend_has_status() {
        spawn_cache_update(
            cache,
            msg_id,
            backend,
            tier,
            "availability",
            CacheUpdateJob::RecordBackendHasStatus { status_code },
        );
    }
}

fn spawn_cache_record_stat_on(
    cache: &Arc<UnifiedCache>,
    msg_id: &MessageId<'_>,
    backend: BackendId,
    tier: CacheTier,
) {
    if cache.stores_payload_responses() {
        spawn_cache_update(
            cache,
            msg_id,
            backend,
            tier,
            "STAT",
            CacheUpdateJob::RecordBackendStat,
        );
    }
}

/// Dispatch the post-response cache update shared by direct and pipelined article execution.
pub(super) fn apply_article_cache_action(
    target: CacheActionTarget<'_>,
    cache_action: CacheAction,
    request: &RequestContext,
    article_request: Option<ArticleLookupRequest<'_>>,
    status_code: StatusCode,
    captured: Option<CapturedChunkedResponse>,
) {
    let msg_id = article_request.map(|lookup| lookup.message_id());
    let captured = captured.map(CapturedChunkedResponse::into_cache_ingest);
    if let (Some(msg_id), Some(response)) = (msg_id.as_ref(), captured.as_ref())
        && let Err(actual) = response.status_line_matches_message_id(msg_id)
    {
        warn!(
            requested = %msg_id,
            response = ?actual,
            status = status_code.as_u16(),
            "Refusing to cache response with mismatched or missing status-line message-ID"
        );
        return;
    }
    match (cache_action, msg_id.as_ref(), captured) {
        (CacheAction::CaptureArticle, Some(msg_id), Some(response)) => {
            spawn_cache_upsert_framed_on(
                target.cache,
                msg_id,
                response,
                target.backend_id,
                target.tier,
            );
        }
        (CacheAction::TrackAvailability, Some(msg_id), _)
        | (CacheAction::CaptureArticle, Some(msg_id), None)
            if !request.cache_records_backend_has_article(target.backend_id) =>
        {
            spawn_cache_upsert_availability_on(
                target.cache,
                msg_id,
                status_code,
                target.backend_id,
                target.tier,
            );
        }
        (CacheAction::TrackStat, Some(msg_id), _) if target.cache.stores_payload_responses() => {
            spawn_cache_record_stat_on(target.cache, msg_id, target.backend_id, target.tier);
        }
        (CacheAction::TrackStat, Some(msg_id), _)
            if !request.cache_records_backend_has_article(target.backend_id) =>
        {
            spawn_cache_upsert_availability_on(
                target.cache,
                msg_id,
                status_code,
                target.backend_id,
                target.tier,
            );
        }
        (CacheAction::None, _, _)
        | (CacheAction::TrackAvailability, _, _)
        | (CacheAction::TrackStat, _, _)
        | (CacheAction::CaptureArticle, _, _) => {}
    }
}

fn cache_entry_metadata(
    cached: &crate::cache::CachedArticle,
    availability: &ArticleAvailability,
) -> RequestCacheEntryMetadata {
    cached.request_cache_metadata(availability)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CachedResponseWrite {
    pub status: StatusCode,
    pub wire_len: ResponseWireLen,
}

impl CachedResponseWrite {
    #[must_use]
    pub const fn metadata(self) -> RequestResponseMetadata {
        RequestResponseMetadata::new(self.status, self.wire_len)
    }
}

pub(super) async fn write_cached_article_response<W>(
    client_write: &mut W,
    cached: &crate::cache::CachedArticle,
    request_kind: RequestKind,
    message_id: &str,
    backend_connection: &mut Option<BackendLease>,
) -> std::io::Result<Option<CachedResponseWrite>>
where
    W: AsyncWrite + Unpin,
{
    let Some(response) = cached.cached_response_for(request_kind, message_id) else {
        return Ok(None);
    };
    release_backend_lease(backend_connection);
    let wire_len = response.wire_len();
    response.write_to(client_write).await?;
    client_write.flush().await?;
    Ok(Some(CachedResponseWrite {
        status: response.status(),
        wire_len,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthHandler;
    use crate::cache::UnifiedCache;
    use crate::metrics::MetricsCollector;
    use crate::pool::{BufferPool, DeadpoolConnectionProvider};
    use crate::protocol::{RequestCachePayloadKind, RequestCacheTimestampMillis};
    use crate::types::{BufferSize, ClientAddress, ServerName};
    use std::net::SocketAddr;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::net::{TcpListener, TcpStream};

    fn test_session() -> ClientSession {
        let addr: SocketAddr = "127.0.0.1:0".parse().expect("valid address");
        ClientSession::builder(
            ClientAddress::from(addr),
            BufferPool::new(BufferSize::try_new(1024).expect("valid buffer size"), 1),
            Arc::new(AuthHandler::new(None, None).expect("auth disabled")),
            MetricsCollector::new(1),
        )
        .with_cache(Arc::new(UnifiedCache::memory(
            1024,
            Duration::from_secs(60),
        )))
        .build()
    }

    async fn tcp_write_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("listener address");
        let connect = TcpStream::connect(addr);
        let accept = listener.accept();
        let (client, server) = tokio::join!(connect, accept);
        (
            client.expect("connect client"),
            server.expect("accept client").0,
        )
    }

    fn request_context(line: &[u8]) -> RequestContext {
        RequestContext::parse(line).expect("valid request line")
    }

    #[tokio::test]
    async fn cache_miss_is_recorded_on_request_context() {
        let session = test_session();
        let router = Arc::new(BackendSelector::new());
        let mut metrics = BackendToClientBytes::zero();
        let (mut client, _server) = tcp_write_pair().await;
        let (_read, mut write) = client.split();
        let mut request = request_context(b"ARTICLE <missing@example>\r\n");

        let result = session
            .try_serve_from_cache(&mut request, &router, &mut write, &mut metrics)
            .await
            .expect("lookup succeeds");

        assert!(matches!(result, CacheLookupResult::Miss));
        assert_eq!(request.cache_status(), Some(RequestCacheStatus::Miss));
        assert_eq!(metrics, BackendToClientBytes::zero());
    }

    #[tokio::test]
    async fn request_without_message_id_records_cache_miss() {
        let session = test_session();
        let router = Arc::new(BackendSelector::new());
        let mut metrics = BackendToClientBytes::zero();
        let (mut client, _server) = tcp_write_pair().await;
        let (_read, mut write) = client.split();
        let mut request = request_context(b"DATE\r\n");

        let result = session
            .try_serve_from_cache(&mut request, &router, &mut write, &mut metrics)
            .await
            .expect("lookup succeeds");

        assert!(matches!(result, CacheLookupResult::Miss));
        assert_eq!(request.cache_status(), Some(RequestCacheStatus::Miss));
        assert_eq!(metrics, BackendToClientBytes::zero());
    }

    #[tokio::test]
    async fn cache_replay_requires_the_requested_sections_and_counts_only_written_bytes() {
        use crate::session::multiline_framing::framing_pipeline_fixture;

        let session = test_session();
        let router = Arc::new(BackendSelector::new());
        for size in [0, 129, 8193] {
            let article = framing_pipeline_fixture(0, size);
            let body = framing_pipeline_fixture(1, size);
            let head = framing_pipeline_fixture(2, 0);
            let stat = (
                b"STAT <test@example.com>\r\n".to_vec(),
                b"223 0 <test@example.com>\r\n".to_vec(),
            );
            for (source, available) in [
                (&article, &[220, 221, 222, 223][..]),
                (&head, &[221, 223]),
                (&body, &[222, 223]),
                (&stat, &[223]),
            ] {
                let entry = crate::cache::CachedArticle::from_unframed_ingest_for_test(
                    source.1.clone(),
                    crate::cache::ttl::CacheTier::new(0),
                );
                for (code, (command, expected)) in
                    [(220, &article), (221, &head), (222, &body), (223, &stat)]
                {
                    let mut request = request_context(command);
                    let mut bytes = BackendToClientBytes::zero();
                    let mut output = Vec::new();
                    let result = session
                        .try_serve_from_cached(
                            &mut request,
                            &router,
                            &mut output,
                            &mut bytes,
                            Some(entry.clone()),
                            &mut None,
                        )
                        .await
                        .unwrap();
                    assert!(request.cache_availability().is_some());
                    if available.contains(&code) {
                        assert!(
                            matches!(result, CacheLookupResult::Hit),
                            "cached {available:?}, requested {code}, size {size}"
                        );
                        assert_eq!(&output, expected);
                        assert_eq!(request.cache_status(), Some(RequestCacheStatus::Hit));
                        assert_eq!(request.response_status(), Some(StatusCode::new(code)));
                        assert_eq!(
                            request.response_wire_len(),
                            Some(ResponseWireLen::new(expected.len()))
                        );
                        assert_eq!(bytes, BackendToClientBytes::zero().add(expected.len()));
                    } else {
                        assert!(matches!(result, CacheLookupResult::PartialHit));
                        assert_eq!(request.cache_status(), Some(RequestCacheStatus::PartialHit));
                        assert_eq!(request.response_status(), None);
                        assert_eq!(request.response_wire_len(), None);
                        assert!(output.is_empty());
                        assert_eq!(bytes, BackendToClientBytes::zero());
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn cache_hit_records_response_metadata_on_request_context() {
        let session = test_session();
        let msg_id = MessageId::new("<hit@example>".to_string()).expect("valid message id");
        let expected = b"220 0 <hit@example>\r\nHeader: v\r\n\r\nBody\r\n.\r\n";
        session
            .cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                expected.to_vec(),
                BackendId::from_index(0),
                0.into(),
            )
            .await;

        let router = Arc::new(BackendSelector::new());

        let mut metrics = BackendToClientBytes::zero();
        let (mut client, mut server) = tcp_write_pair().await;
        let (_read, mut write) = client.split();
        let mut request = request_context(b"ARTICLE <hit@example>\r\n");

        let result = session
            .try_serve_from_cache(&mut request, &router, &mut write, &mut metrics)
            .await
            .expect("lookup succeeds");

        let mut written = vec![0; expected.len()];
        server
            .read_exact(&mut written)
            .await
            .expect("cached response written");

        assert!(matches!(result, CacheLookupResult::Hit));
        assert_eq!(written, expected);
        assert_eq!(request.cache_status(), Some(RequestCacheStatus::Hit));
        assert_eq!(request.backend_id(), None);
        assert_eq!(request.response_status(), Some(StatusCode::new(220)));
        assert_eq!(
            request
                .cache_availability()
                .expect("cache hit records cache metadata")
                .missing_bits(),
            0
        );
        assert!(!request.cache_records_backend_has_article(BackendId::from_index(0)));
        assert_eq!(
            request.response_wire_len(),
            Some(ResponseWireLen::new(expected.len()))
        );
        assert_eq!(metrics, BackendToClientBytes::zero().add(expected.len()));
    }

    #[tokio::test]
    async fn head_cache_entry_is_served_for_head_request() {
        let session = test_session();
        let msg_id = MessageId::new("<head-only@example>".to_string()).expect("valid message id");
        let expected = b"221 0 <head-only@example>\r\nSubject: cached\r\n.\r\n";
        session
            .cache
            .upsert_unframed_ingest(
                msg_id,
                expected.to_vec(),
                BackendId::from_index(0),
                0.into(),
            )
            .await;

        let router = Arc::new(BackendSelector::new());
        let mut metrics = BackendToClientBytes::zero();
        let (mut client, mut server) = tcp_write_pair().await;
        let (_read, mut write) = client.split();
        let mut request = request_context(b"HEAD <head-only@example>\r\n");

        let result = session
            .try_serve_from_cache(&mut request, &router, &mut write, &mut metrics)
            .await
            .expect("lookup succeeds");

        let mut written = vec![0; expected.len()];
        server
            .read_exact(&mut written)
            .await
            .expect("cached response written");
        assert!(matches!(result, CacheLookupResult::Hit));
        assert_eq!(written, expected);
    }

    #[tokio::test]
    async fn availability_only_hits_never_emit_payload_or_complete_the_request() {
        let router = Arc::new(BackendSelector::new());
        let slot = crate::cache::AvailabilitySlot::new(0).unwrap();
        let id = MessageId::from_borrowed("<partial@example>").unwrap();
        for adaptive in [false, true] {
            let mut session = test_session();
            session.cache = Arc::new(UnifiedCache::availability(Duration::from_secs(60)));
            session.adaptive_precheck = adaptive;
            session
                .cache
                .record_availability_missing(id.to_owned(), slot)
                .await;
            for verb in ["ARTICLE", "BODY", "HEAD", "STAT"] {
                let mut request =
                    request_context(format!("{verb} <partial@example>\r\n").as_bytes());
                let mut client = Vec::new();
                let mut metrics = BackendToClientBytes::zero();
                let outcome = session
                    .try_serve_from_cache(&mut request, &router, &mut client, &mut metrics)
                    .await
                    .unwrap();
                assert!(matches!(outcome, CacheLookupResult::PartialHit));
                assert_eq!(request.cache_status(), Some(RequestCacheStatus::PartialHit));
                assert!(request.response_metadata().is_none());
                assert_eq!(metrics.as_u64(), 0);
                assert!(client.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn saturated_update_queue_drops_stat_without_fabricating_a_cache_entry() {
        let cache = Arc::new(UnifiedCache::memory(1024, Duration::from_secs(60)));
        let id = MessageId::from_borrowed("<overloaded@example>").unwrap();
        let backend = BackendId::from_index(0);
        let tier = CacheTier::new(0);
        let permits = std::iter::from_fn(|| cache.try_acquire_update()).collect::<Vec<_>>();
        assert!(!permits.is_empty());
        spawn_cache_record_stat_on(&cache, &id, backend, tier);
        drop(permits);
        cache.close().await.unwrap();
        assert!(cache.get(&id).await.is_none());
        spawn_cache_record_stat_on(&cache, &id, backend, tier);
        cache.close().await.unwrap();
        assert!(cache.get(&id).await.is_some());
        let availability = Arc::new(UnifiedCache::availability(Duration::from_secs(60)));
        spawn_cache_record_stat_on(&availability, &id, backend, tier);
        availability.close().await.unwrap();
        assert!(availability.get(&id).await.is_none());
    }

    #[tokio::test]
    async fn partial_cache_hit_records_availability_on_request_context() {
        let session = test_session();
        let msg_id = MessageId::new("<partial@example>".to_string()).expect("valid message id");
        session
            .cache
            .record_availability_missing(
                msg_id.clone(),
                crate::cache::AvailabilitySlot::new(0).unwrap(),
            )
            .await;
        let expected_timestamp = session
            .cache
            .get(&msg_id)
            .await
            .expect("cached availability entry")
            .inserted_at();

        let mut router = BackendSelector::new();
        router.add_backend(
            ServerName::try_new("partial-backend".to_string()).expect("server name"),
            DeadpoolConnectionProvider::new(
                "127.0.0.1".to_string(),
                119,
                "partial-backend".to_string(),
                1,
                None,
                None,
            ),
            0,
        );
        let router = Arc::new(router);
        let mut metrics = BackendToClientBytes::zero();
        let (mut client, _server) = tcp_write_pair().await;
        let (_read, mut write) = client.split();
        let mut request = request_context(b"ARTICLE <partial@example>\r\n");

        let result = session
            .try_serve_from_cache(&mut request, &router, &mut write, &mut metrics)
            .await
            .expect("lookup succeeds");

        assert!(matches!(result, CacheLookupResult::PartialHit));
        assert_eq!(request.cache_status(), Some(RequestCacheStatus::PartialHit));
        assert_eq!(request.cache_entry_status(), Some(StatusCode::new(430)));
        assert_eq!(
            request.cache_entry_tier(),
            Some(crate::protocol::RequestCacheTier::new(0))
        );
        assert_eq!(
            request.cache_entry_timestamp(),
            Some(RequestCacheTimestampMillis::new(expected_timestamp.get()))
        );
        assert_eq!(
            request.cache_payload_kind(),
            Some(RequestCachePayloadKind::Missing)
        );
        assert_eq!(
            request.cache_availability().map(|availability| (
                availability.missing_bits(),
                availability.backend_has_article(BackendId::from_index(0))
            )),
            Some((0b0000_0001, false))
        );
        assert_eq!(metrics, BackendToClientBytes::zero());
    }

    #[tokio::test]
    async fn apply_article_cache_action_rejects_mismatched_message_id_and_corrupt_yenc() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1).with_capture_pool(8, 4);
        let cache = Arc::new(UnifiedCache::memory(1024 * 1024, Duration::from_secs(60)));
        let backend_id = BackendId::from_index(0);
        let tier = CacheTier::new(0);

        let make_captured = |kind: RequestKind, status: u16, wire: &[u8]| {
            let status_line_end =
                crate::protocol::single_line::status_line_len(wire).expect("status line");
            let payload_end = wire.strip_suffix(b".\r\n").map_or(wire.len(), <[u8]>::len);
            let mut chunked = crate::pool::ChunkedResponse::default();
            chunked.extend_from_slice(&pool, wire);
            CapturedChunkedResponse::from_capture(
                kind,
                StatusCode::new(status),
                crate::protocol::StatusLineEnd::new(status_line_end),
                chunked,
                crate::cache::CachePayloadEnd::new(payload_end, wire.len()).unwrap(),
            )
        };

        // 1. Mismatched BODY response must not be cached under requested message-ID.
        let req = request_context(b"BODY <req-body@example.com>\r\n");
        let lookup = crate::command::CommandHandler::article_lookup_request(&req);
        let wrong_body = make_captured(
            RequestKind::Body,
            222,
            b"222 0 <wrong-body@example.com>\r\nBody\r\n.\r\n",
        );
        apply_article_cache_action(
            CacheActionTarget {
                cache: &cache,
                backend_id,
                tier,
            },
            CacheAction::CaptureArticle,
            &req,
            lookup,
            StatusCode::new(222),
            Some(wrong_body),
        );
        cache.close().await.unwrap();
        assert!(
            cache
                .get_request_message_id("<req-body@example.com>")
                .await
                .is_none()
        );

        // 2. Mismatched captured STAT response must not record STAT under requested ID.
        let stat_req = request_context(b"STAT <req-stat@example.com>\r\n");
        let stat_lookup = crate::command::CommandHandler::article_lookup_request(&stat_req);
        let wrong_stat = make_captured(
            RequestKind::Stat,
            223,
            b"223 0 <wrong-stat@example.com>\r\n",
        );
        apply_article_cache_action(
            CacheActionTarget {
                cache: &cache,
                backend_id,
                tier,
            },
            CacheAction::TrackStat,
            &stat_req,
            stat_lookup,
            StatusCode::new(223),
            Some(wrong_stat),
        );
        cache.close().await.unwrap();
        assert!(
            cache
                .get_request_message_id("<req-stat@example.com>")
                .await
                .is_none()
        );

        // 3. Corrupt yEnc BODY must not be cached when validate_yenc is enabled.
        let yenc_req = request_context(b"BODY <corrupt-yenc@example.com>\r\n");
        let yenc_lookup = crate::command::CommandHandler::article_lookup_request(&yenc_req);
        let corrupt_yenc = make_captured(
            RequestKind::Body,
            222,
            b"222 0 <corrupt-yenc@example.com>\r\n\
=ybegin line=128 size=12 name=test.txt\r\n\
r\x8f\x96\x96\x99VJ\xa3o\x98\x8dK\r\n\
=yend size=12 crc32=deadbeef\r\n\
.\r\n",
        );
        apply_article_cache_action(
            CacheActionTarget {
                cache: &cache,
                backend_id,
                tier,
            },
            CacheAction::CaptureArticle,
            &yenc_req,
            yenc_lookup,
            StatusCode::new(222),
            Some(corrupt_yenc),
        );
        cache.close().await.unwrap();
        assert!(
            cache
                .get_request_message_id("<corrupt-yenc@example.com>")
                .await
                .is_none()
        );
    }
}
