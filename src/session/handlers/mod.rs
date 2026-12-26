//! Session handlers for different routing modes
//!
//! This module contains the core session handling logic split by routing mode:
//! - `stateful`: Stateful 1:1 routing with dedicated backend connection
//! - `per_command`: Per-command routing where each command can go to a different backend (stateless)
//! - `hybrid`: Hybrid mode that starts with per-command routing and switches to stateful
//!
//! Shared utilities are in the parent `session::common` module.
//!
//! All handler functions are implemented as methods on `ClientSession` in their
//! respective modules. No need to re-export since they're all impl blocks.
use crate::metrics::MetricsCollector;
use crate::pool::ConnectionGuard;
use crate::protocol::{RequestContext, StatusCode};
use crate::session::routing::{MetricsAction, determine_metrics_action_for_request};
use crate::types::BackendId;

/// Record backend-scoped response metrics (4xx/5xx errors, article sizes, transfer bytes).
///
/// Command counts are already recorded when requests are dispatched upstream.
pub(super) fn record_backend_response_metrics(
    metrics: &MetricsCollector,
    backend_id: BackendId,
    request: &RequestContext,
    status_code: StatusCode,
    cmd_bytes: u64,
    resp_bytes: u64,
) {
    match determine_metrics_action_for_request(request, status_code) {
        MetricsAction::Error4xx => metrics.record_error_4xx(backend_id),
        MetricsAction::Error5xx => metrics.record_error_5xx(backend_id),
        MetricsAction::Article => metrics.record_article(backend_id, resp_bytes),
        MetricsAction::None => {}
    }

    metrics.record_backend_transfer_bytes(backend_id, cmd_bytes, resp_bytes);
}

/// Record a complete backend command execution (command count, transfer bytes,
/// and status classification) without attributing work to a client user.
pub(super) fn record_backend_command_execution_metrics(
    metrics: &MetricsCollector,
    backend_id: BackendId,
    request: &RequestContext,
    status_code: Option<StatusCode>,
    cmd_bytes: u64,
    resp_bytes: u64,
) {
    let _ = metrics.record_command_execution(
        backend_id,
        crate::types::MetricsBytes::new(cmd_bytes),
        crate::types::MetricsBytes::new(resp_bytes),
    );
    if let Some(status_code) = status_code {
        match determine_metrics_action_for_request(request, status_code) {
            MetricsAction::Error4xx => metrics.record_error_4xx(backend_id),
            MetricsAction::Error5xx => metrics.record_error_5xx(backend_id),
            MetricsAction::Article => metrics.record_article(backend_id, resp_bytes),
            MetricsAction::None => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BatchLeaseReuse {
    PreferRetained,
    PreferIdlePool,
}

pub(super) struct BackendLease {
    pub(super) backend_id: BackendId,
    pub(super) connection: ConnectionGuard,
    pub(super) reuse: BatchLeaseReuse,
}

impl BackendLease {
    pub(super) const fn new(backend_id: BackendId, connection: ConnectionGuard) -> Self {
        Self {
            backend_id,
            connection,
            reuse: BatchLeaseReuse::PreferRetained,
        }
    }

    pub(super) fn complete_success(self) {
        self.connection.complete_success();
    }

    pub(super) fn fail_client(self) {
        self.connection.fail_client();
    }

    pub(super) fn has_lease_waiters(&self) -> bool {
        self.connection.provider().has_lease_waiters()
    }

    pub(super) fn idle_lease_release_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.connection.provider().idle_lease_release_notified()
    }
}

pub(super) fn release_backend_lease(backend_connection: &mut Option<BackendLease>) {
    if let Some(lease) = backend_connection.take() {
        lease.complete_success();
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum PassthroughTransferMode {
    #[default]
    Buffered,
    #[cfg(target_os = "linux")]
    SpliceLargeBodies,
}

impl PassthroughTransferMode {
    #[cfg(target_os = "linux")]
    const SMALL_BODY_FALLBACK_THRESHOLD: u64 = 32 * 1024;
    #[cfg(target_os = "linux")]
    const LARGE_BODY_ACTIVATION_THRESHOLD: u64 = 64 * 1024;

    pub(super) fn observe_byte_count(&mut self, bytes: u64) {
        #[cfg(target_os = "linux")]
        {
            if bytes >= Self::LARGE_BODY_ACTIVATION_THRESHOLD {
                *self = Self::SpliceLargeBodies;
            } else if bytes < Self::SMALL_BODY_FALLBACK_THRESHOLD {
                *self = Self::Buffered;
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = bytes;
    }

    pub(super) fn observe_streaming_chunk(
        &mut self,
        accumulated_response_bytes: &mut u64,
        chunk_len: u64,
        completed: bool,
    ) {
        *accumulated_response_bytes = accumulated_response_bytes.saturating_add(chunk_len);
        #[cfg(target_os = "linux")]
        {
            if *accumulated_response_bytes >= Self::LARGE_BODY_ACTIVATION_THRESHOLD {
                *self = Self::SpliceLargeBodies;
            } else if completed && *accumulated_response_bytes < Self::SMALL_BODY_FALLBACK_THRESHOLD
            {
                *self = Self::Buffered;
            }
        }
        if completed {
            *accumulated_response_bytes = 0;
        }
    }

    pub(super) fn observe_passthrough_response(
        &mut self,
        request: &crate::protocol::RequestContext,
        status: crate::protocol::StatusCode,
        bytes_written: u64,
        stores_payload_responses: bool,
    ) {
        if stores_payload_responses
            || !matches!(
                request.kind(),
                crate::protocol::RequestKind::Article | crate::protocol::RequestKind::Body
            )
            || !request.has_response_body(status)
        {
            return;
        }
        self.observe_byte_count(bytes_written);
    }
}

mod article_retry;
mod cache_operations;
mod command_execution;
pub(crate) use command_execution::should_sample_backend_timing;
mod hybrid;
mod per_command;
mod pipeline;
pub(crate) mod pipeline_worker;
#[cfg(response_contract)]
mod reader_contracts;
mod stateful;

// A client can send an entire article immediately after TAKETHIS. Stop
// reading commands before any of those article lines can be dispatched.
fn closes_after_local_reply(
    kind: crate::protocol::RequestKind,
    status: crate::protocol::StatusCode,
) -> bool {
    use crate::protocol::{RequestKind, codes};
    kind == RequestKind::TakeThis
        || (kind == RequestKind::Mode && status.as_u16() == codes::ACCESS_DENIED)
}

#[cfg(test)]
mod tests {
    use super::PassthroughTransferMode;
    use crate::protocol::{RequestContext, StatusCode};

    #[test]
    fn passthrough_transfer_mode_hysteresis_and_eligibility() {
        let article = RequestContext::parse(b"ARTICLE <m@example.com>\r\n").unwrap();
        let body = RequestContext::parse(b"BODY <m@example.com>\r\n").unwrap();
        let head = RequestContext::parse(b"HEAD <m@example.com>\r\n").unwrap();
        let ok_article = StatusCode::new(220);
        let ok_body = StatusCode::new(222);
        let ok_head = StatusCode::new(221);
        let missing = StatusCode::new(430);

        let mut mode = PassthroughTransferMode::default();
        assert_eq!(mode, PassthroughTransferMode::Buffered);

        // 4 KiB stays Buffered.
        mode.observe_passthrough_response(&article, ok_article, 4096, false);
        assert_eq!(mode, PassthroughTransferMode::Buffered);

        // 48 KiB hysteresis band keeps Buffered.
        mode.observe_passthrough_response(&article, ok_article, 48 * 1024, false);
        assert_eq!(mode, PassthroughTransferMode::Buffered);

        // Payload caching never activates splice.
        mode.observe_passthrough_response(&article, ok_article, 768 * 1024, true);
        assert_eq!(mode, PassthroughTransferMode::Buffered);

        // HEAD never activates splice.
        mode.observe_passthrough_response(&head, ok_head, 128 * 1024, false);
        assert_eq!(mode, PassthroughTransferMode::Buffered);

        // >= 64 KiB activates SpliceLargeBodies on Linux.
        mode.observe_passthrough_response(&body, ok_body, 64 * 1024, false);
        #[cfg(target_os = "linux")]
        assert_eq!(mode, PassthroughTransferMode::SpliceLargeBodies);

        // 430 missing does not turn off splice.
        mode.observe_passthrough_response(&article, missing, 23, false);
        #[cfg(target_os = "linux")]
        assert_eq!(mode, PassthroughTransferMode::SpliceLargeBodies);

        // 48 KiB hysteresis band keeps SpliceLargeBodies.
        mode.observe_passthrough_response(&article, ok_article, 48 * 1024, false);
        #[cfg(target_os = "linux")]
        assert_eq!(mode, PassthroughTransferMode::SpliceLargeBodies);

        // < 32 KiB switches back to Buffered.
        mode.observe_passthrough_response(&article, ok_article, 4096, false);
        assert_eq!(mode, PassthroughTransferMode::Buffered);
    }

    #[test]
    fn passthrough_transfer_mode_streaming_chunks_accumulate_per_response() {
        let mut mode = PassthroughTransferMode::default();
        let mut accumulated = 0u64;

        // 3 x 16 KiB = 48 KiB stays Buffered mid-article.
        for _ in 0..3 {
            mode.observe_streaming_chunk(&mut accumulated, 16 * 1024, false);
            assert_eq!(mode, PassthroughTransferMode::Buffered);
        }
        assert_eq!(accumulated, 48 * 1024);

        // 4th 16 KiB chunk reaches 64 KiB and activates SpliceLargeBodies immediately.
        mode.observe_streaming_chunk(&mut accumulated, 16 * 1024, false);
        #[cfg(target_os = "linux")]
        assert_eq!(mode, PassthroughTransferMode::SpliceLargeBodies);
        assert_eq!(accumulated, 64 * 1024);

        // Continue accumulating up to 764 KiB including a small 4 KiB pipe read; stays SpliceLargeBodies.
        for _ in 0..43 {
            mode.observe_streaming_chunk(&mut accumulated, 16 * 1024, false);
            #[cfg(target_os = "linux")]
            assert_eq!(mode, PassthroughTransferMode::SpliceLargeBodies);
        }
        mode.observe_streaming_chunk(&mut accumulated, 12 * 1024, false);
        assert_eq!(accumulated, 764 * 1024);
        #[cfg(target_os = "linux")]
        assert_eq!(mode, PassthroughTransferMode::SpliceLargeBodies);

        // Final 4 KiB chunk completes the 768 KiB response: stays SpliceLargeBodies and resets accumulator.
        mode.observe_streaming_chunk(&mut accumulated, 4 * 1024, true);
        #[cfg(target_os = "linux")]
        assert_eq!(mode, PassthroughTransferMode::SpliceLargeBodies);
        assert_eq!(accumulated, 0);

        // A 48 KiB response in 16 KiB chunks stays in SpliceLargeBodies (hysteresis band).
        mode.observe_streaming_chunk(&mut accumulated, 16 * 1024, false);
        mode.observe_streaming_chunk(&mut accumulated, 16 * 1024, false);
        #[cfg(target_os = "linux")]
        assert_eq!(mode, PassthroughTransferMode::SpliceLargeBodies);
        mode.observe_streaming_chunk(&mut accumulated, 16 * 1024, true);
        #[cfg(target_os = "linux")]
        assert_eq!(mode, PassthroughTransferMode::SpliceLargeBodies);
        assert_eq!(accumulated, 0);

        // A subsequent complete 4 KiB response reverts to Buffered and resets accumulator.
        mode.observe_streaming_chunk(&mut accumulated, 4 * 1024, true);
        assert_eq!(mode, PassthroughTransferMode::Buffered);
        assert_eq!(accumulated, 0);
    }
}
