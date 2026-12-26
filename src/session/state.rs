//! Session loop state management
//!
//! This module provides the `SessionLoopState` struct which encapsulates
//! all mutable state needed during a session command loop.

use std::collections::VecDeque;

use crate::command::AuthenticationAccess;
use crate::protocol::RequestKind;
use crate::session::ClientAuthState;
use crate::session::backend::BackendResponseOrder;
use crate::session::multiline_framing::{OrderedClientWrites, ReadyDeferredReplies};
use crate::types::{BackendToClientBytes, ClientToBackendBytes, TransferMetrics};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatefulReadMode {
    Bidirectional,
    DrainBackendReplies,
}

/// Deferred local `AUTHINFO` outcome waiting for its queued reply to write and flush.
#[derive(Clone, PartialEq, Eq, Default)]
pub(in crate::session) enum PendingAuthPublication {
    /// No local `AUTHINFO` transition is awaiting client delivery.
    #[default]
    None,
    /// Commit a non-authenticating `ClientAuthState` update after the queued reply flushes.
    StateTransition { next_state: ClientAuthState },
    /// Commit authentication state and publish the authenticated identity after `281` flushes.
    Authenticated {
        next_state: Option<ClientAuthState>,
        username: Option<String>,
    },
}

impl std::fmt::Debug for PendingAuthPublication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::StateTransition { next_state } => f
                .debug_struct("StateTransition")
                .field("next_state", next_state)
                .finish(),
            Self::Authenticated {
                next_state,
                username,
            } => f
                .debug_struct("Authenticated")
                .field("next_state", next_state)
                .field("username", &username.as_ref().map(|_| "[redacted]"))
                .finish(),
        }
    }
}

/// Session loop state for tracking bytes, auth, and metrics
///
/// This struct encapsulates all mutable state needed during a session loop,
/// making it easy to pass around and test in isolation.
///
/// # Example
/// ```
/// use nntp_proxy::session::SessionLoopState;
///
/// let state = SessionLoopState::new(true)
///     .with_initial_bytes(1000, 500);
/// assert_eq!(state.client_to_backend.as_u64(), 1000);
/// assert_eq!(state.backend_to_client.as_u64(), 500);
/// assert_eq!(state.last_reported_c2b, state.client_to_backend);
/// assert_eq!(state.last_reported_b2c, state.backend_to_client);
/// ```
pub struct SessionLoopState {
    /// Bytes sent from client to backend
    pub client_to_backend: ClientToBackendBytes,
    /// Bytes sent from backend to client
    pub backend_to_client: BackendToClientBytes,
    /// Bytes read from the backend (may exceed `backend_to_client` if a client write fails)
    backend_bytes_read: crate::session::response_transfer::BackendBytesRead,
    /// Last reported client-to-backend bytes (for incremental metrics)
    pub last_reported_c2b: ClientToBackendBytes,
    /// Last reported backend-to-client bytes (for incremental metrics)
    pub last_reported_b2c: BackendToClientBytes,
    /// Last reported backend-read bytes (for incremental backend metrics)
    last_reported_backend_read: crate::session::response_transfer::BackendBytesRead,
    /// Iteration counter for metrics flush timing
    iteration_count: u32,
    /// Runtime authentication state for this session loop.
    pub auth_username: ClientAuthState,
    /// Effective access for this session loop.
    pub auth_access: AuthenticationAccess,
    /// Forwarded backend replies and deferred local replies in client-visible order.
    backend_replies: BackendResponseOrder,
    /// Monotonic counter of deferred local replies enqueued in `backend_replies`.
    deferred_local_enqueued: u64,
    /// Monotonic counter of deferred local replies flushed to the client.
    deferred_local_flushed: u64,
    /// Lazily allocated FIFO queue of `(deferred_local_seq, outcome)` pairs for
    /// deferred `AUTHINFO` replies only; empty `VecDeque::new()` never allocates,
    /// and non-auth deferred replies only bump `deferred_local_enqueued`.
    pending_auth_publications: VecDeque<(u64, PendingAuthPublication)>,
}

impl Default for SessionLoopState {
    fn default() -> Self {
        Self::new(false)
    }
}

impl SessionLoopState {
    /// Create new session loop state
    ///
    /// # Arguments
    /// * `auth_enabled` - If true, auth checking starts enabled; if false, it's skipped
    #[must_use]
    pub fn new(auth_enabled: bool) -> Self {
        Self {
            client_to_backend: ClientToBackendBytes::zero(),
            backend_to_client: BackendToClientBytes::zero(),
            backend_bytes_read: crate::session::response_transfer::BackendBytesRead::new(0),
            last_reported_c2b: ClientToBackendBytes::zero(),
            last_reported_b2c: BackendToClientBytes::zero(),
            last_reported_backend_read: crate::session::response_transfer::BackendBytesRead::new(0),
            iteration_count: 0,
            auth_username: ClientAuthState::anonymous(),
            auth_access: AuthenticationAccess::from_auth_enabled(auth_enabled),
            backend_replies: BackendResponseOrder::default(),
            deferred_local_enqueued: 0,
            deferred_local_flushed: 0,
            pending_auth_publications: VecDeque::new(),
        }
    }

    /// Create session loop state with initial byte counts
    ///
    /// Used by hybrid mode when switching from per-command to stateful,
    /// to carry forward the bytes already transferred.
    #[must_use]
    pub fn from_initial_bytes(
        client_to_backend: u64,
        backend_to_client: u64,
        auth_enabled: bool,
    ) -> Self {
        Self::new(auth_enabled).with_initial_bytes(client_to_backend, backend_to_client)
    }

    /// Builder method: set initial byte counts
    #[must_use]
    pub const fn with_initial_bytes(mut self, c2b: u64, b2c: u64) -> Self {
        self.client_to_backend = ClientToBackendBytes::new(c2b);
        self.backend_to_client = BackendToClientBytes::new(b2c);
        self.backend_bytes_read = crate::session::response_transfer::BackendBytesRead::new(b2c);
        self.last_reported_c2b = self.client_to_backend;
        self.last_reported_b2c = self.backend_to_client;
        self.last_reported_backend_read =
            crate::session::response_transfer::BackendBytesRead::new(b2c);
        self
    }

    /// Check if metrics should be flushed and reset counter if so
    ///
    /// Returns `true` every `METRICS_FLUSH_INTERVAL` iterations.
    #[inline]
    pub const fn check_and_maybe_flush_metrics(&mut self) -> bool {
        self.iteration_count += 1;
        if self.iteration_count >= crate::constants::session::METRICS_FLUSH_INTERVAL {
            self.iteration_count = 0;
            true
        } else {
            false
        }
    }

    /// Add bytes to client-to-backend counter
    #[inline]
    pub const fn add_client_to_backend(&mut self, bytes: usize) {
        self.client_to_backend = self.client_to_backend.add(bytes);
    }

    /// Add bytes to backend-to-client counter and backend-read counter together.
    #[inline]
    pub const fn add_backend_to_client(&mut self, bytes: u64) {
        self.backend_to_client = self.backend_to_client.add_u64(bytes);
        self.backend_bytes_read = crate::session::response_transfer::BackendBytesRead::new(
            self.backend_bytes_read.as_u64().saturating_add(bytes),
        );
    }

    /// Record bytes read from the backend immediately when reply tally advances.
    #[inline]
    pub(in crate::session) const fn add_backend_bytes_read(
        &mut self,
        bytes: crate::session::response_transfer::BackendBytesRead,
    ) {
        self.backend_bytes_read = crate::session::response_transfer::BackendBytesRead::new(
            self.backend_bytes_read
                .as_u64()
                .saturating_add(bytes.as_u64()),
        );
    }

    /// Record backend bytes actually written to the client.
    #[inline]
    pub(in crate::session) const fn add_client_backend_bytes(
        &mut self,
        bytes: crate::session::response_transfer::ClientBytesWritten,
    ) {
        self.backend_to_client = self.backend_to_client.add_u64(bytes.as_u64());
    }

    #[inline]
    const fn take_byte_deltas(&mut self) -> (u64, u64, u64) {
        let delta_c2b = self
            .client_to_backend
            .as_u64()
            .saturating_sub(self.last_reported_c2b.as_u64());
        let delta_b2c = self
            .backend_to_client
            .as_u64()
            .saturating_sub(self.last_reported_b2c.as_u64());
        let delta_backend_read = self
            .backend_bytes_read
            .as_u64()
            .saturating_sub(self.last_reported_backend_read.as_u64());
        self.last_reported_c2b = self.client_to_backend;
        self.last_reported_b2c = self.backend_to_client;
        self.last_reported_backend_read = self.backend_bytes_read;
        (delta_c2b, delta_b2c, delta_backend_read)
    }

    /// Flush accumulated byte and reply-classification deltas to the metrics collector.
    ///
    /// Reports the difference since the last flush and updates the last-reported watermarks.
    /// Used by both the periodic in-loop flush and the final flush on disconnect.
    pub fn flush_byte_deltas(
        &mut self,
        metrics: &crate::metrics::MetricsCollector,
        backend_id: crate::types::BackendId,
        username: Option<&str>,
    ) {
        let (delta_c2b, delta_b2c, delta_backend_read) = self.take_byte_deltas();

        if delta_c2b > 0 || delta_backend_read > 0 {
            metrics.record_backend_transfer_bytes(backend_id, delta_c2b, delta_backend_read);
        }
        if delta_c2b > 0 || delta_b2c > 0 {
            metrics.user_bytes_transferred(username, delta_c2b, delta_b2c);
        }
        metrics.record_response_tally(backend_id, self.backend_replies.take_reply_tally());
    }

    /// Flush accumulated byte and reply-classification deltas using `session`'s
    /// cached user-metrics handle.
    pub(in crate::session) fn flush_byte_deltas_for_session(
        &mut self,
        session: &crate::session::ClientSession,
        backend_id: crate::types::BackendId,
    ) {
        let (delta_c2b, delta_b2c, delta_backend_read) = self.take_byte_deltas();

        if delta_c2b > 0 || delta_backend_read > 0 {
            session.metrics.record_backend_transfer_bytes(
                backend_id,
                delta_c2b,
                delta_backend_read,
            );
        }
        if delta_c2b > 0 || delta_b2c > 0 {
            session.record_user_bytes_transferred(delta_c2b, delta_b2c);
        }
        session
            .metrics
            .record_response_tally(backend_id, self.backend_replies.take_reply_tally());
    }

    /// Convert to final transfer metrics
    #[must_use]
    pub fn into_metrics(self) -> TransferMetrics {
        TransferMetrics {
            client_to_backend: self.client_to_backend,
            backend_to_client: self.backend_to_client,
        }
    }

    /// Mark authentication as complete (skip future checks)
    #[inline]
    pub fn mark_authenticated(&mut self) {
        self.auth_access = self.auth_access.after_success();
    }

    /// Update state based on auth handler result.
    ///
    /// Returns the local reply bytes written to the client without adding them
    /// to upstream backend counters.
    pub fn apply_auth_result(&mut self, result: &super::common::AuthHandlerResult) -> u64 {
        let bytes = result.bytes_written();
        if result.should_skip_further_checks() {
            self.mark_authenticated();
        }
        bytes
    }

    /// Mark that a backend request was forwarded and its reply must be ordered first.
    #[inline]
    pub fn mark_backend_request_sent(&mut self, kind: RequestKind) {
        self.backend_replies.push_request(kind);
    }

    /// Whether earlier forwarded backend replies are still ahead of any deferred local replies.
    #[inline]
    #[must_use]
    pub fn has_pending_backend_replies(&self) -> bool {
        self.backend_replies.has_pending_backend_replies()
    }

    /// Number of forwarded backend replies still awaiting completion.
    #[inline]
    #[must_use]
    pub fn pending_backend_reply_count(&self) -> usize {
        self.backend_replies.pending_backend_reply_count()
    }

    /// Monotonic identifier of the front flushed backend reply awaiting a
    /// complete status line, or `None` when idle, unflushed, or streaming a body.
    #[inline]
    #[must_use]
    pub(in crate::session) fn awaiting_flushed_status_reply_id(
        &self,
        pending_unflushed_writes: usize,
    ) -> Option<u64> {
        let flushed_limit = self
            .backend_replies
            .total_backend_requests_pushed()
            .saturating_sub(pending_unflushed_writes as u64);
        self.backend_replies
            .awaiting_status_reply_id()
            .filter(|&reply_id| reply_id < flushed_limit)
    }

    /// Return client writes made ready by a backend read.
    ///
    /// This preserves client-visible response ordering even when one read
    /// satisfies multiple pipelined backend replies.
    #[must_use]
    pub(in crate::session) fn client_writes_for_backend_read<'a>(
        &mut self,
        backend_read: &'a [u8],
    ) -> OrderedClientWrites<'a> {
        self.backend_replies
            .client_writes_for_backend_read(backend_read)
    }

    /// Queue a local reply until earlier backend output has been sent.
    pub fn push_deferred_reply(&mut self, reply: &'static [u8]) {
        self.backend_replies.push_deferred_reply(reply);
        self.deferred_local_enqueued = self.deferred_local_enqueued.wrapping_add(1);
    }

    /// Queue a local `AUTHINFO` reply paired with its deferred publication outcome.
    pub(in crate::session) fn push_deferred_auth_reply(
        &mut self,
        reply: &'static [u8],
        next_state: Option<ClientAuthState>,
        authenticated: bool,
    ) {
        let incoming = self.build_auth_publication(next_state, authenticated);
        let seq = self.deferred_local_enqueued;
        self.deferred_local_enqueued = seq.wrapping_add(1);
        self.backend_replies.push_deferred_reply(reply);
        if !matches!(incoming, PendingAuthPublication::None) {
            self.pending_auth_publications.push_back((seq, incoming));
        }
    }

    /// Whether deferred local replies remain queued.
    #[inline]
    #[must_use]
    pub fn has_deferred_replies(&self) -> bool {
        self.backend_replies.has_deferred_replies()
    }

    /// Whether any tracked backend reply completed via malformed/overlong framing.
    #[inline]
    #[must_use]
    pub const fn has_malformed_backend_replies(&self) -> bool {
        self.backend_replies.has_malformed_reply()
    }

    pub(in crate::session) const fn backend_requires_close(&self) -> bool {
        self.backend_replies.must_close()
    }

    /// Reading mode for the stateful loop.
    #[must_use]
    pub fn read_mode(&self) -> StatefulReadMode {
        if self.backend_replies.should_drain_backend_replies() {
            StatefulReadMode::DrainBackendReplies
        } else {
            StatefulReadMode::Bidirectional
        }
    }

    /// Drain deferred local replies that are ready at the front of the ordered queue.
    #[must_use]
    pub fn take_ready_deferred_replies(&mut self) -> ReadyDeferredReplies {
        self.backend_replies.take_ready_deferred_replies()
    }

    /// Effective `ClientAuthState` after applying all queued local `AUTHINFO` outcomes.
    #[must_use]
    pub(in crate::session) fn effective_auth_state(&self) -> &ClientAuthState {
        for (_, pending) in self.pending_auth_publications.iter().rev() {
            match pending {
                PendingAuthPublication::None
                | PendingAuthPublication::Authenticated {
                    next_state: None, ..
                } => {}
                PendingAuthPublication::StateTransition { next_state }
                | PendingAuthPublication::Authenticated {
                    next_state: Some(next_state),
                    ..
                } => return next_state,
            }
        }
        &self.auth_username
    }

    /// Whether a queued local `AUTHINFO` outcome has already succeeded ahead of flushing.
    #[must_use]
    pub(in crate::session) fn effective_is_authenticated(&self) -> bool {
        self.pending_auth_publications
            .iter()
            .any(|(_, pending)| matches!(pending, PendingAuthPublication::Authenticated { .. }))
    }

    fn build_auth_publication(
        &self,
        next_state: Option<ClientAuthState>,
        authenticated: bool,
    ) -> PendingAuthPublication {
        if authenticated {
            let username = next_state
                .as_ref()
                .unwrap_or_else(|| self.effective_auth_state())
                .username()
                .map(str::to_owned);
            PendingAuthPublication::Authenticated {
                next_state,
                username,
            }
        } else if let Some(next_state) = next_state {
            PendingAuthPublication::StateTransition { next_state }
        } else {
            PendingAuthPublication::None
        }
    }

    /// Defer a local `AUTHINFO` outcome until its queued reply is written and flushed.
    ///
    /// Outcomes are kept in strict FIFO order so pipelined `AUTHINFO` commands
    /// validate against the effective pending state and publish only as each reply flushes.
    #[cfg(test)]
    pub(in crate::session) fn defer_auth_publication(
        &mut self,
        next_state: Option<ClientAuthState>,
        authenticated: bool,
    ) {
        let incoming = self.build_auth_publication(next_state, authenticated);
        if matches!(incoming, PendingAuthPublication::None) {
            return;
        }
        let seq = self.deferred_local_enqueued;
        self.deferred_local_enqueued = seq.wrapping_add(1);
        self.pending_auth_publications.push_back((seq, incoming));
    }

    /// Take the oldest deferred `AUTHINFO` outcome once its queued reply has written and flushed.
    #[must_use]
    pub(in crate::session) fn take_pending_auth_publication(&mut self) -> PendingAuthPublication {
        if self.deferred_local_flushed == self.deferred_local_enqueued {
            return PendingAuthPublication::None;
        }
        let seq = self.deferred_local_flushed;
        self.deferred_local_flushed = seq.wrapping_add(1);
        if self
            .pending_auth_publications
            .front()
            .is_some_and(|(queued_seq, _)| *queued_seq == seq)
        {
            let (_, publication) = self
                .pending_auth_publications
                .pop_front()
                .expect("checked front");
            publication
        } else {
            PendingAuthPublication::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::common::AuthHandlerResult;
    use proptest::prelude::*;

    fn drain_backend_bytes(state: &mut SessionLoopState, bytes: &[u8]) -> Vec<Vec<u8>> {
        state
            .client_writes_for_backend_read(bytes)
            .into_iter()
            .map(|write| write.as_bytes().to_vec())
            .collect()
    }

    #[test]
    fn test_session_loop_state_new() {
        let state = SessionLoopState::new(true);
        assert_eq!(state.client_to_backend.as_u64(), 0);
        assert_eq!(state.backend_to_client.as_u64(), 0);
        assert_eq!(state.auth_access, AuthenticationAccess::Required);
        assert!(state.auth_username.is_none());

        let state2 = SessionLoopState::new(false);
        assert_eq!(state2.auth_access, AuthenticationAccess::Unrestricted);
    }

    #[test]
    fn test_session_loop_state_default() {
        let state = SessionLoopState::default();
        assert_eq!(state.client_to_backend.as_u64(), 0);
        assert_eq!(state.auth_access, AuthenticationAccess::Unrestricted);
        assert!(!state.has_pending_backend_replies());
    }

    #[test]
    fn test_session_loop_state_builder_pattern() {
        let state = SessionLoopState::new(false).with_initial_bytes(1000, 500);

        assert_eq!(state.client_to_backend.as_u64(), 1000);
        assert_eq!(state.backend_to_client.as_u64(), 500);
    }

    #[test]
    fn test_session_loop_state_from_initial_bytes() {
        let state = SessionLoopState::from_initial_bytes(100, 200, true);
        assert_eq!(state.client_to_backend.as_u64(), 100);
        assert_eq!(state.backend_to_client.as_u64(), 200);
        assert_eq!(state.last_reported_c2b.as_u64(), 100);
        assert_eq!(state.last_reported_b2c.as_u64(), 200);
        assert_eq!(state.auth_access, AuthenticationAccess::Required);
    }

    #[test]
    fn test_session_loop_state_add_bytes() {
        let mut state = SessionLoopState::new(false);

        state.add_client_to_backend(100);
        assert_eq!(state.client_to_backend.as_u64(), 100);

        state.add_backend_to_client(200);
        assert_eq!(state.backend_to_client.as_u64(), 200);

        // Cumulative
        state.add_client_to_backend(50);
        state.add_backend_to_client(50);
        assert_eq!(state.client_to_backend.as_u64(), 150);
        assert_eq!(state.backend_to_client.as_u64(), 250);
    }

    #[test]
    fn test_session_loop_state_mark_authenticated() {
        let mut state = SessionLoopState::new(true);
        assert_eq!(state.auth_access, AuthenticationAccess::Required);

        state.mark_authenticated();
        assert_eq!(state.auth_access, AuthenticationAccess::Authenticated);
    }

    #[test]
    fn test_session_loop_state_deferred_replies() {
        let mut state = SessionLoopState::new(false);

        state.mark_backend_request_sent(RequestKind::Date);
        assert!(state.has_pending_backend_replies());

        state.push_deferred_reply(b"205 Goodbye\r\n");
        assert!(state.take_ready_deferred_replies().is_empty());

        let rendered = drain_backend_bytes(&mut state, b"111 20260505120000\r\n");
        assert!(!state.has_pending_backend_replies());
        assert_eq!(
            rendered,
            vec![
                b"111 20260505120000\r\n".to_vec(),
                b"205 Goodbye\r\n".to_vec()
            ]
        );
    }

    #[test]
    fn test_session_loop_state_ready_deferred_replies_stay_inline() {
        let mut state = SessionLoopState::new(false);

        state.push_deferred_reply(b"205 Goodbye\r\n");
        let replies = state.take_ready_deferred_replies();

        assert!(
            !replies.spilled(),
            "ready deferred replies should not allocate in the common case"
        );
        assert_eq!(replies.as_slice(), [b"205 Goodbye\r\n".as_slice()]);
    }

    #[test]
    fn test_session_loop_state_enters_backend_drain_mode_for_deferred_locals() {
        let mut state = SessionLoopState::new(false);

        assert_eq!(state.read_mode(), StatefulReadMode::Bidirectional);

        state.mark_backend_request_sent(RequestKind::Help);
        state.push_deferred_reply(b"101 Capability list:\r\n.\r\n");
        assert_eq!(state.read_mode(), StatefulReadMode::DrainBackendReplies);

        drain_backend_bytes(&mut state, b"100 Help follows\r\n.\r\n");
        assert_eq!(state.read_mode(), StatefulReadMode::Bidirectional);
    }

    #[test]
    fn test_pending_backend_replies_handle_empty_response_body() {
        let mut state = SessionLoopState::new(false);

        state.mark_backend_request_sent(RequestKind::Help);
        drain_backend_bytes(&mut state, b"100 Help follows\r\n.\r\n");
        assert!(
            !state.has_pending_backend_replies(),
            "empty response body replies should complete immediately"
        );
    }

    #[test]
    fn test_deferred_local_reply_flushes_before_later_backend_reply() {
        let mut state = SessionLoopState::new(false);
        let deferred = b"101 Capability list:\r\n.\r\n";

        state.mark_backend_request_sent(RequestKind::Date);
        state.push_deferred_reply(deferred);
        state.mark_backend_request_sent(RequestKind::Date);

        let rendered = drain_backend_bytes(&mut state, b"111 20260505120000\r\n");
        assert!(
            state.has_pending_backend_replies(),
            "later backend replies must remain pending after the first one completes"
        );
        assert_eq!(state.read_mode(), StatefulReadMode::Bidirectional);
        assert_eq!(
            rendered,
            vec![b"111 20260505120000\r\n".to_vec(), deferred.to_vec()]
        );

        drain_backend_bytes(&mut state, b"111 20260505120001\r\n");
        assert!(!state.has_pending_backend_replies());
    }

    #[test]
    fn test_client_writes_for_backend_read_orders_replies_around_deferred_reply() {
        let mut state = SessionLoopState::new(false);
        let deferred = b"101 Capability list:\r\n.\r\n";

        state.mark_backend_request_sent(RequestKind::Date);
        state.push_deferred_reply(deferred);
        state.mark_backend_request_sent(RequestKind::Date);

        let rendered: Vec<Vec<u8>> = state
            .client_writes_for_backend_read(b"111 20260505120000\r\n111 20260505120001\r\n")
            .into_iter()
            .map(|write| write.as_bytes().to_vec())
            .collect();

        assert_eq!(
            rendered,
            vec![
                b"111 20260505120000\r\n".to_vec(),
                deferred.to_vec(),
                b"111 20260505120001\r\n".to_vec(),
            ]
        );
        assert!(!state.has_pending_backend_replies());
    }

    #[test]
    fn test_client_writes_for_backend_read_orders_multiline_before_deferred_reply() {
        let mut state = SessionLoopState::new(false);
        let deferred = b"101 Capability list:\r\n.\r\n";

        state.mark_backend_request_sent(RequestKind::Help);
        state.push_deferred_reply(deferred);
        state.mark_backend_request_sent(RequestKind::Date);

        let rendered: Vec<Vec<u8>> = state
            .client_writes_for_backend_read(
                b"100 Help follows\r\nbody\r\n.\r\n111 20260505120000\r\n",
            )
            .into_iter()
            .map(|write| write.as_bytes().to_vec())
            .collect();

        assert_eq!(
            rendered,
            vec![
                b"100 Help follows\r\nbody\r\n.\r\n".to_vec(),
                deferred.to_vec(),
                b"111 20260505120000\r\n".to_vec(),
            ]
        );
        assert!(!state.has_pending_backend_replies());
        assert!(!state.has_deferred_replies());
    }

    #[test]
    fn test_client_writes_for_backend_read_orders_pipelined_body_replies() {
        let mut state = SessionLoopState::new(false);
        state.mark_backend_request_sent(RequestKind::Help);
        state.mark_backend_request_sent(RequestKind::Help);

        let rendered: Vec<Vec<u8>> = state
            .client_writes_for_backend_read(
                b"100 Help follows\r\nbody one\r\n.\r\n100 Help follows\r\nbody two\r\n.\r\n",
            )
            .into_iter()
            .map(|write| write.as_bytes().to_vec())
            .collect();

        assert_eq!(
            rendered,
            vec![
                b"100 Help follows\r\nbody one\r\n.\r\n".to_vec(),
                b"100 Help follows\r\nbody two\r\n.\r\n".to_vec(),
            ]
        );
        assert!(!state.has_pending_backend_replies());
    }

    #[test]
    fn test_session_loop_state_apply_auth_result() {
        let mut state = SessionLoopState::new(true);
        assert_eq!(state.auth_access, AuthenticationAccess::Required);
        assert_eq!(state.backend_to_client.as_u64(), 0);

        // Authenticated result should advance auth state without billing local reply bytes to backend counters.
        let result = AuthHandlerResult::Authenticated { bytes_written: 100 };
        let bytes = state.apply_auth_result(&result);

        assert_eq!(bytes, 100);
        assert_eq!(state.backend_to_client.as_u64(), 0);
        assert_eq!(state.auth_access, AuthenticationAccess::Authenticated);
    }

    #[test]
    fn test_session_loop_state_apply_auth_result_not_authenticated() {
        let mut state = SessionLoopState::new(true);

        let result = AuthHandlerResult::NotAuthenticated { bytes_written: 50 };
        let bytes = state.apply_auth_result(&result);

        assert_eq!(bytes, 50);
        assert_eq!(state.backend_to_client.as_u64(), 0);
        assert_eq!(state.auth_access, AuthenticationAccess::Required);
    }

    #[test]
    fn test_session_loop_state_into_metrics() {
        let state = SessionLoopState::new(false).with_initial_bytes(1000, 2000);

        let metrics = state.into_metrics();
        assert_eq!(metrics.client_to_backend.as_u64(), 1000);
        assert_eq!(metrics.backend_to_client.as_u64(), 2000);
    }

    #[test]
    fn test_session_loop_state_metrics_flush_interval() {
        use crate::constants::session::METRICS_FLUSH_INTERVAL;

        let mut state = SessionLoopState::new(false);

        // Should return false until we hit the interval
        for _ in 0..(METRICS_FLUSH_INTERVAL - 1) {
            assert!(!state.check_and_maybe_flush_metrics());
        }

        // Should return true at the interval
        assert!(state.check_and_maybe_flush_metrics());

        // Counter should reset, so next METRICS_FLUSH_INTERVAL-1 should be false
        assert!(!state.check_and_maybe_flush_metrics());
    }

    #[test]
    fn test_pending_auth_publication_lifecycle() {
        let mut state = SessionLoopState::new(false);
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::None
        );

        state.defer_auth_publication(None, false);
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::None
        );

        let alice = crate::types::Username::try_new("alice".to_string()).unwrap();
        let awaiting = ClientAuthState::AwaitingPassword(alice.clone());
        state.defer_auth_publication(Some(awaiting.clone()), false);
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::StateTransition {
                next_state: awaiting,
            }
        );
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::None
        );

        let authenticated = ClientAuthState::Authenticated(alice);
        let pub_event = PendingAuthPublication::Authenticated {
            next_state: Some(authenticated.clone()),
            username: Some("alice".to_string()),
        };
        let pub_dbg = format!("{pub_event:?}");
        let pub_pretty = format!("{pub_event:#?}");
        assert!(!pub_dbg.contains("alice") && !pub_pretty.contains("alice"));
        state.defer_auth_publication(Some(authenticated.clone()), true);
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::Authenticated {
                next_state: Some(authenticated),
                username: Some("alice".to_string()),
            }
        );
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::None
        );
    }

    #[test]
    fn test_defer_auth_publication_preserves_fifo_order_and_effective_state() {
        let mut state = SessionLoopState::new(true);
        let alice = crate::types::Username::try_new("alice".to_string()).unwrap();
        let awaiting = ClientAuthState::AwaitingPassword(alice.clone());
        let authenticated = ClientAuthState::Authenticated(alice);

        assert_eq!(state.effective_auth_state(), &ClientAuthState::Anonymous);
        assert!(!state.effective_is_authenticated());

        // Pipelined USER then bad PASS: effective state reflects Anonymous immediately,
        // while FIFO pops preserve the exact sequence.
        state.defer_auth_publication(Some(awaiting.clone()), false);
        assert_eq!(state.effective_auth_state(), &awaiting);
        assert!(!state.effective_is_authenticated());

        state.defer_auth_publication(Some(ClientAuthState::Anonymous), false);
        assert_eq!(state.effective_auth_state(), &ClientAuthState::Anonymous);
        assert!(!state.effective_is_authenticated());

        state.defer_auth_publication(None, false);
        assert_eq!(state.effective_auth_state(), &ClientAuthState::Anonymous);

        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::StateTransition {
                next_state: awaiting.clone(),
            }
        );
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::StateTransition {
                next_state: ClientAuthState::Anonymous,
            }
        );
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::None
        );

        // Pipelined USER then valid PASS updates effective state and effective_is_authenticated,
        // and Authenticated { next_state: None } inherits the effective pending username.
        state.defer_auth_publication(Some(awaiting.clone()), false);
        state.defer_auth_publication(Some(authenticated.clone()), true);
        assert_eq!(state.effective_auth_state(), &authenticated);
        assert!(state.effective_is_authenticated());
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::StateTransition {
                next_state: awaiting
            }
        );
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::Authenticated {
                next_state: Some(authenticated),
                username: Some("alice".to_string()),
            }
        );
        assert!(!state.effective_is_authenticated());
        assert_eq!(state.effective_auth_state(), &ClientAuthState::Anonymous);

        state.defer_auth_publication(
            Some(ClientAuthState::AwaitingPassword(
                crate::types::Username::try_new("bob".to_string()).unwrap(),
            )),
            false,
        );
        state.defer_auth_publication(None, true);
        assert!(state.effective_is_authenticated());
        let _ = state.take_pending_auth_publication();
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::Authenticated {
                next_state: None,
                username: Some("bob".to_string()),
            }
        );
    }

    #[test]
    fn test_pipelined_auth_replies_stay_lockstep_with_non_auth_deferred_replies() {
        let mut state = SessionLoopState::new(false);
        let alice = crate::types::Username::try_new("alice".to_string()).unwrap();
        let awaiting = ClientAuthState::AwaitingPassword(alice.clone());
        let authenticated = ClientAuthState::Authenticated(alice);

        state.mark_backend_request_sent(RequestKind::Date);
        state.push_deferred_reply(b"101 Capability list:\r\n.\r\n");
        assert!(state.pending_auth_publications.is_empty());
        assert_eq!(state.pending_auth_publications.capacity(), 0);
        state.push_deferred_auth_reply(
            crate::protocol::AUTH_REQUIRED,
            Some(awaiting.clone()),
            false,
        );
        state.mark_backend_request_sent(RequestKind::Date);
        state.push_deferred_auth_reply(
            crate::protocol::AUTH_ACCEPTED,
            Some(authenticated.clone()),
            true,
        );
        state.push_deferred_auth_reply(crate::protocol::AUTH_ALREADY_AUTHENTICATED, None, false);

        assert_eq!(state.effective_auth_state(), &authenticated);
        assert!(state.effective_is_authenticated());

        let first_writes = state.client_writes_for_backend_read(b"111 20260526101010\r\n");
        let first_locals = first_writes
            .iter()
            .filter(|w| {
                matches!(
                    w,
                    crate::session::multiline_framing::OrderedClientWrite::Local(_)
                )
            })
            .count();
        assert_eq!(first_locals, 2);
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::None
        );
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::StateTransition {
                next_state: awaiting,
            }
        );
        assert!(state.effective_is_authenticated());

        let second_writes = state.client_writes_for_backend_read(b"111 20260526101011\r\n");
        let second_locals = second_writes
            .iter()
            .filter(|w| {
                matches!(
                    w,
                    crate::session::multiline_framing::OrderedClientWrite::Local(_)
                )
            })
            .count();
        assert_eq!(second_locals, 2);
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::Authenticated {
                next_state: Some(authenticated),
                username: Some("alice".to_string()),
            }
        );
        assert_eq!(
            state.take_pending_auth_publication(),
            PendingAuthPublication::None
        );
        assert!(!state.effective_is_authenticated());
    }

    proptest::proptest! {
        #[test]
        fn prop_flush_byte_deltas_conserves_exact_totals(
            ops in proptest::collection::vec(
                proptest::prop_oneof![
                    (1u64..=65535).prop_map(|n| (0u8, n)),
                    (1u64..=65535).prop_map(|n| (1u8, n)),
                    (1u64..=512).prop_map(|n| (2u8, n)),
                    proptest::strategy::Just((3u8, 0u64)),
                ],
                1..=40,
            )
        ) {
            let mut state = SessionLoopState::new(true);
            let metrics = crate::metrics::MetricsCollector::new(1);
            let backend_id = crate::types::BackendId::from_index(0);
            let mut expected_c2b = 0u64;
            let mut expected_b2c = 0u64;

            for (kind, amount) in ops {
                match kind {
                    0 => {
                        state.add_client_to_backend(usize::try_from(amount).unwrap());
                        expected_c2b += amount;
                    }
                    1 => {
                        state.add_backend_to_client(amount);
                        expected_b2c += amount;
                    }
                    2 => {
                        let auth_res = AuthHandlerResult::NotAuthenticated {
                            bytes_written: amount,
                        };
                        let local = state.apply_auth_result(&auth_res);
                        proptest::prop_assert_eq!(local, amount);
                    }
                    _ => {
                        state.flush_byte_deltas(&metrics, backend_id, None);
                    }
                }
            }

            // Final flush plus a duplicate flush at exit must not double-count.
            state.flush_byte_deltas(&metrics, backend_id, None);
            state.flush_byte_deltas(&metrics, backend_id, None);

            let snapshot = metrics.snapshot(None);
            proptest::prop_assert_eq!(snapshot.backend_stats[0].bytes_sent.as_u64(), expected_c2b);
            proptest::prop_assert_eq!(
                snapshot.backend_stats[0].bytes_received.as_u64(),
                expected_b2c
            );
            let final_metrics = state.into_metrics();
            proptest::prop_assert_eq!(final_metrics.client_to_backend.as_u64(), expected_c2b);
            proptest::prop_assert_eq!(final_metrics.backend_to_client.as_u64(), expected_b2c);
        }
    }

    #[test]
    fn flush_byte_deltas_records_stateful_reply_tally_without_double_counting() {
        let mut state = SessionLoopState::new(false);
        let metrics = crate::metrics::MetricsCollector::new(1);
        let backend_id = crate::types::BackendId::from_index(0);

        let article_reply = b"220 1 <ok@example>\r\nSubject: hi\r\n\r\nbody\r\n.\r\n";
        let missing_reply = b"430 no such article\r\n";
        let err_4xx_reply = b"411 no such group\r\n";
        let err_423_reply = b"423 no such article number\r\n";
        let err_5xx_reply = b"502 backend unavailable\r\n";

        state.mark_backend_request_sent(RequestKind::Article);
        state.mark_backend_request_sent(RequestKind::Article);
        let mut first_batch = Vec::new();
        first_batch.extend_from_slice(article_reply);
        first_batch.extend_from_slice(missing_reply);
        let _ = state.client_writes_for_backend_read(&first_batch);
        state.add_backend_to_client(first_batch.len() as u64);

        // Periodic flush mid-session
        state.flush_byte_deltas(&metrics, backend_id, None);

        state.mark_backend_request_sent(RequestKind::Group);
        state.mark_backend_request_sent(RequestKind::Article);
        state.mark_backend_request_sent(RequestKind::Body);
        let mut second_batch = Vec::new();
        second_batch.extend_from_slice(err_4xx_reply);
        second_batch.extend_from_slice(err_423_reply);
        second_batch.extend_from_slice(err_5xx_reply);
        let _ = state.client_writes_for_backend_read(&second_batch);
        state.add_backend_to_client(second_batch.len() as u64);

        // Final flush plus duplicate flush must not double-count
        state.flush_byte_deltas(&metrics, backend_id, None);
        state.flush_byte_deltas(&metrics, backend_id, None);

        let stats = &metrics.snapshot(None).backend_stats[0];
        assert_eq!(stats.article_count.get(), 1);
        assert_eq!(stats.article_bytes_total.get(), article_reply.len() as u64);
        assert_eq!(stats.errors_4xx.get(), 2, "430 + 411 counted; 423 excluded");
        assert_eq!(stats.errors_5xx.get(), 1, "502 counted");
        assert_eq!(stats.errors.get(), 3, "430 + 411 + 502 total errors");
    }

    #[test]
    fn flush_byte_deltas_separates_backend_bytes_read_from_client_bytes_written() {
        let metrics = crate::metrics::MetricsCollector::new(1);
        let backend_id = crate::types::BackendId::from_index(0);
        let mut state = SessionLoopState::from_initial_bytes(10, 20, false);

        state.add_client_to_backend(6);
        state.add_backend_bytes_read(crate::session::response_transfer::BackendBytesRead::new(
            100,
        ));
        state.add_client_backend_bytes(crate::session::response_transfer::ClientBytesWritten::new(
            40,
        ));
        state.flush_byte_deltas(&metrics, backend_id, Some("alice"));
        state.flush_byte_deltas(&metrics, backend_id, Some("alice"));

        let snapshot = metrics.snapshot(None);
        assert_eq!(snapshot.backend_stats[0].bytes_sent.as_u64(), 6);
        assert_eq!(snapshot.backend_stats[0].bytes_received.as_u64(), 100);
        let alice = snapshot
            .user_stats
            .iter()
            .find(|u| u.username == "alice")
            .expect("alice stats present");
        assert_eq!(alice.bytes_sent.as_u64(), 6);
        assert_eq!(alice.bytes_received.as_u64(), 40);
        assert_eq!(state.backend_to_client.as_u64(), 60);
    }
}
