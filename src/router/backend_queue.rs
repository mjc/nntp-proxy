//! Per-backend lock-free request queue for cross-client backend pipelining.
//!
//! Multiple non-pipelining client sessions (`d=1`) targeting the same backend can
//! enqueue article lookups here. Backend pipeline workers multiplex those
//! requests onto pooled backend connections using a continuous sliding window
//! while streaming responses directly to each client's write half.

use crossbeam::atomic::AtomicCell;
use crossbeam::queue::SegQueue;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;

use crate::protocol::{RequestContext, StatusCode};
use crate::session::ClientWriter;
use crate::session::response_transfer::ResponseTransferError;
use crate::types::ClientAddress;

/// Result delivered back to the client session that queued a backend pipeline request.
pub(crate) enum PipelineRequestOutcome {
    /// The backend response was streamed and flushed to `client_writer`.
    Completed {
        client_writer: ClientWriter,
        status_code: StatusCode,
        wire_len: usize,
        sent_wire_len: u64,
    },
    /// The backend returned an authoritative `430` response; nothing was written
    /// to `client_writer`, so the client session should retry the next backend/tier.
    ArticleNotFound {
        client_writer: ClientWriter,
        status_code: StatusCode,
        sent_wire_len: u64,
    },
    /// The backend returned a well-formed non-430 4xx/5xx refusal for a
    /// message-ID lookup before any bytes reached `client_writer`, so the
    /// client session should suppress only this backend and fail over within
    /// the same tier (or reply 503 if the tier cannot finish).
    LookupRefused {
        client_writer: ClientWriter,
        status_code: StatusCode,
        sent_wire_len: u64,
    },
    /// No bytes reached this client. Only a backend failure should exclude
    /// the provider from this request's next attempt.
    BackendRetryable {
        client_writer: ClientWriter,
        sent_wire_len: u64,
        reason: PipelineInterruption,
    },
    /// Transferring or flushing the response to `client_writer` failed.
    TransferError {
        client_writer: ClientWriter,
        error: ResponseTransferError,
        sent_wire_len: u64,
        client_bytes_written: crate::session::response_transfer::ClientBytesWritten,
    },
}

pub(crate) enum PipelineInterruption {
    Backend(&'static str),
    OtherClient,
}

/// The session can reclaim the writer until the worker starts reading this
/// reply. Once claimed, only the worker may finish or fail the transfer.
pub(crate) struct PipelineLookup {
    pub(crate) request: RequestContext,
    pub(crate) deadline: Instant,
    writer: AtomicCell<Option<ClientWriter>>,
}

impl PipelineLookup {
    pub(crate) fn take_writer(&self) -> Option<ClientWriter> {
        self.writer.take()
    }

    pub(crate) fn into_request(self: Arc<Self>) -> RequestContext {
        match Arc::try_unwrap(self) {
            Ok(lookup) => lookup.request,
            // Expiry can leave an unsent or in-flight request with the worker.
            Err(shared) => shared.request.clone_for_background_probe(),
        }
    }
}

/// A single client request queued for cross-client backend pipelining.
pub(crate) struct QueuedPipelineRequest {
    pub(crate) lookup: Arc<PipelineLookup>,
    pub(crate) client_writer: ClientWriter,
    pub(crate) client_addr: ClientAddress,
    pub(crate) return_tx: oneshot::Sender<PipelineRequestOutcome>,
}

impl std::fmt::Debug for QueuedPipelineRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueuedPipelineRequest")
            .field("kind", &self.lookup.request.kind())
            .field("verb", &self.lookup.request.verb())
            .field("client_addr", &self.client_addr)
            .finish_non_exhaustive()
    }
}

impl QueuedPipelineRequest {
    #[cfg(test)]
    fn new(
        request: RequestContext,
        writer: ClientWriter,
        addr: ClientAddress,
        tx: oneshot::Sender<PipelineRequestOutcome>,
    ) -> Self {
        Self::with_deadline(
            request,
            writer,
            addr,
            tx,
            Instant::now() + crate::constants::timeout::ARTICLE_LOOKUP,
        )
    }

    #[must_use]
    pub(crate) fn with_deadline(
        request: RequestContext,
        client_writer: ClientWriter,
        client_addr: ClientAddress,
        return_tx: oneshot::Sender<PipelineRequestOutcome>,
        deadline: Instant,
    ) -> Self {
        let mut client_writer = client_writer;
        let writer = AtomicCell::new(client_writer.take_detached());
        Self {
            lookup: Arc::new(PipelineLookup {
                request,
                deadline,
                writer,
            }),
            client_writer,
            client_addr,
            return_tx,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_client_waiting(&self) -> bool {
        !self.return_tx.is_closed()
    }

    pub(crate) fn claim_writer(&mut self) -> bool {
        if let Some(writer) = self.lookup.take_writer() {
            self.client_writer.restore_detached(writer);
            true
        } else {
            self.client_writer.is_attached()
        }
    }

    pub(crate) fn complete_success(
        self,
        status_code: StatusCode,
        wire_len: usize,
        sent_wire_len: u64,
    ) {
        let Self {
            lookup,
            client_writer,
            return_tx,
            ..
        } = self;
        drop(lookup);
        let _ = return_tx.send(PipelineRequestOutcome::Completed {
            client_writer,
            status_code,
            wire_len,
            sent_wire_len,
        });
    }

    pub(crate) fn complete_article_not_found(self, status_code: StatusCode, sent_wire_len: u64) {
        let Self {
            lookup,
            client_writer,
            return_tx,
            ..
        } = self;
        drop(lookup);
        let _ = return_tx.send(PipelineRequestOutcome::ArticleNotFound {
            client_writer,
            status_code,
            sent_wire_len,
        });
    }

    pub(crate) fn complete_lookup_refused(self, status_code: StatusCode, sent_wire_len: u64) {
        let Self {
            lookup,
            client_writer,
            return_tx,
            ..
        } = self;
        drop(lookup);
        let _ = return_tx.send(PipelineRequestOutcome::LookupRefused {
            client_writer,
            status_code,
            sent_wire_len,
        });
    }

    pub(crate) fn complete_transfer_error(
        self,
        error: ResponseTransferError,
        sent_wire_len: u64,
        client_bytes_written: crate::session::response_transfer::ClientBytesWritten,
    ) {
        let Self {
            lookup,
            client_writer,
            return_tx,
            ..
        } = self;
        drop(lookup);
        let _ = return_tx.send(PipelineRequestOutcome::TransferError {
            client_writer,
            error,
            sent_wire_len,
            client_bytes_written,
        });
    }

    pub(crate) fn fail_backend_retryable(self, sent_wire_len: u64, reason: &'static str) {
        self.interrupt(sent_wire_len, PipelineInterruption::Backend(reason));
    }

    pub(crate) fn interrupt(mut self, sent_wire_len: u64, reason: PipelineInterruption) {
        if !self.claim_writer() {
            return;
        }
        let Self {
            lookup,
            client_writer,
            return_tx,
            ..
        } = self;
        drop(lookup);
        let _ = return_tx.send(PipelineRequestOutcome::BackendRetryable {
            client_writer,
            sent_wire_len,
            reason,
        });
    }
}

/// Outcome of attempting to enqueue a request onto a [`BackendQueue`].
pub(crate) enum EnqueueOutcome {
    /// Request was queued; indicates whether another lazy worker should be spawned.
    Enqueued { needs_worker_spawn: bool },
    /// Queue is full or shutting down; caller retains ownership of its request and writer.
    Rejected(Box<QueuedPipelineRequest>),
}

struct EnqueueSlotGuard<'a> {
    depth: &'a AtomicUsize,
    committed: bool,
}

impl Drop for EnqueueSlotGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.depth.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// RAII guard tracking a worker that currently holds a backend connection and active work.
pub(crate) struct BusyWorkerGuard<'a> {
    queue: &'a BackendQueue,
}

impl Drop for BusyWorkerGuard<'_> {
    fn drop(&mut self) {
        self.queue.busy_workers.fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII guard tracking commands currently written to a backend connection and awaiting replies.
pub(crate) struct InFlightCounterGuard<'a> {
    queue: &'a BackendQueue,
    count: usize,
}

impl<'a> InFlightCounterGuard<'a> {
    #[must_use]
    pub(crate) fn new(queue: &'a BackendQueue) -> Self {
        Self { queue, count: 0 }
    }

    #[inline]
    #[must_use]
    pub(crate) const fn current(&self) -> usize {
        self.count
    }

    #[inline]
    pub(crate) fn add(&mut self, delta: usize) {
        if delta > 0 {
            self.queue.in_flight.fetch_add(delta, Ordering::AcqRel);
            self.count += delta;
        }
    }

    #[inline]
    pub(crate) fn resolve(&mut self, delta: usize) {
        let resolved = delta.min(self.count);
        if resolved > 0 {
            self.queue.in_flight.fetch_sub(resolved, Ordering::AcqRel);
            self.count -= resolved;
        }
    }
}

impl Drop for InFlightCounterGuard<'_> {
    fn drop(&mut self) {
        if self.count > 0 {
            self.queue.in_flight.fetch_sub(self.count, Ordering::AcqRel);
        }
    }
}

/// Lock-free per-backend request queue with separate idle and busy-pipeline wakeups.
///
/// Idle workers are woken first so all `max_workers` backend connections fill to
/// depth 1 before busy workers stack depth 2..=`max_batch_size` on existing connections.
#[derive(Debug)]
pub(crate) struct BackendQueue {
    queue: SegQueue<QueuedPipelineRequest>,
    idle_notify: Notify,
    pipeline_notify: Notify,
    depth: AtomicUsize,
    in_flight: AtomicUsize,
    busy_workers: AtomicUsize,
    spawned_workers: AtomicUsize,
    max_workers: usize,
    max_batch_size: usize,
    max_depth: usize,
    shutdown: AtomicBool,
}

impl BackendQueue {
    #[must_use]
    pub(crate) fn new(max_workers: usize, max_batch_size: usize, max_depth: usize) -> Self {
        Self {
            queue: SegQueue::new(),
            idle_notify: Notify::new(),
            pipeline_notify: Notify::new(),
            depth: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            busy_workers: AtomicUsize::new(0),
            spawned_workers: AtomicUsize::new(0),
            max_workers: max_workers.max(1),
            max_batch_size: max_batch_size.max(1),
            max_depth: max_depth.max(1),
            shutdown: AtomicBool::new(false),
        }
    }

    #[inline]
    #[must_use]
    pub(crate) const fn max_batch_size(&self) -> usize {
        self.max_batch_size
    }

    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) fn depth(&self) -> usize {
        self.depth.load(Ordering::Acquire)
    }

    #[inline]
    #[must_use]
    pub(crate) fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Signal all parked workers to wake up and exit once active responses finish.
    pub(crate) fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.idle_notify.notify_waiters();
        self.pipeline_notify.notify_waiters();
    }

    /// Attempt to enqueue one client request without blocking.
    pub(crate) fn try_enqueue(&self, request: QueuedPipelineRequest) -> EnqueueOutcome {
        if self.is_shutdown() {
            return EnqueueOutcome::Rejected(Box::new(request));
        }

        let mut current = self.depth.load(Ordering::Acquire);
        loop {
            if current >= self.max_depth {
                return EnqueueOutcome::Rejected(Box::new(request));
            }
            match self.depth.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }

        let new_depth = current + 1;
        let mut slot = EnqueueSlotGuard {
            depth: &self.depth,
            committed: false,
        };
        self.queue.push(request);
        slot.committed = true;

        let busy = self.busy_workers.load(Ordering::Acquire);
        let needs_worker_spawn = if busy < self.max_workers {
            self.idle_notify.notify_one();
            self.try_reserve_worker_slot(busy, new_depth)
        } else {
            self.pipeline_notify.notify_one();
            false
        };

        EnqueueOutcome::Enqueued { needs_worker_spawn }
    }

    fn try_reserve_worker_slot(&self, busy: usize, queued_depth: usize) -> bool {
        let needed = busy.saturating_add(queued_depth).min(self.max_workers);
        let mut spawned = self.spawned_workers.load(Ordering::Acquire);
        while spawned < needed {
            match self.spawned_workers.compare_exchange_weak(
                spawned,
                spawned + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => spawned = actual,
            }
        }
        false
    }

    /// Release a reserved worker slot if spawning failed or a worker exits.
    pub(crate) fn release_worker_slot(&self) {
        self.spawned_workers.fetch_sub(1, Ordering::AcqRel);
    }

    /// Non-blocking pop of one queued request.
    pub(crate) fn try_pop(&self) -> Option<QueuedPipelineRequest> {
        let req = self.queue.pop()?;
        self.depth.fetch_sub(1, Ordering::AcqRel);
        Some(req)
    }

    /// Whether the backend's current aggregate in-flight depth allows a worker
    /// already holding `worker_in_flight` commands to accept another level.
    ///
    /// Enforces level-balanced depth spreading: every backend connection fills
    /// to depth 1 before any stacks depth 2, and every connection reaches
    /// depth `k` (`in_flight >= max_workers * k`) before any stacks depth `k + 1`.
    #[inline]
    #[must_use]
    pub(crate) fn can_accept_depth(&self, worker_in_flight: usize) -> bool {
        if worker_in_flight <= 1 {
            return true;
        }
        self.in_flight.load(Ordering::Acquire) >= self.max_workers.saturating_mul(worker_in_flight)
    }

    /// Whether a busy worker holding `worker_in_flight` commands is allowed to
    /// pipeline an additional queued request onto its connection.
    #[inline]
    #[must_use]
    pub(crate) fn can_busy_worker_pipeline(&self, worker_in_flight: usize) -> bool {
        self.busy_workers.load(Ordering::Acquire) >= self.max_workers
            && self.depth.load(Ordering::Acquire) > 0
            && self.can_accept_depth(worker_in_flight)
    }

    /// Pop one additional request for a busy worker if all connections are busy
    /// and the current level-balance threshold permits `worker_in_flight + 1`.
    pub(crate) fn try_pop_for_busy_worker(
        &self,
        worker_in_flight: usize,
    ) -> Option<QueuedPipelineRequest> {
        if self.busy_workers.load(Ordering::Acquire) < self.max_workers
            || !self.can_accept_depth(worker_in_flight)
        {
            return None;
        }
        let req = self.try_pop()?;
        // If more work remains and all workers are still busy, wake another busy worker
        // so depth spreads evenly (1 -> 2 across all connections before 2 -> 3).
        if self.depth.load(Ordering::Acquire) > 0 {
            self.pipeline_notify.notify_one();
        }
        Some(req)
    }

    /// Register interest in a busy-worker pipeline wakeup.
    #[inline]
    pub(crate) fn pipeline_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.pipeline_notify.notified()
    }

    /// Enter the busy state while a worker holds a backend connection and active requests.
    #[must_use]
    pub(crate) fn enter_busy(&self) -> BusyWorkerGuard<'_> {
        let prev = self.busy_workers.fetch_add(1, Ordering::AcqRel);
        if prev.saturating_add(1) >= self.max_workers && self.depth.load(Ordering::Acquire) > 0 {
            self.pipeline_notify.notify_one();
        }
        BusyWorkerGuard { queue: self }
    }

    /// Wait for the next queued request for an idle worker, returning `None` on shutdown.
    pub(crate) async fn pop_for_idle_worker(&self) -> Option<QueuedPipelineRequest> {
        loop {
            let notified = self.idle_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(req) = self.try_pop() {
                if self.depth.load(Ordering::Acquire) > 0 {
                    self.idle_notify.notify_one();
                }
                return Some(req);
            }
            if self.is_shutdown() {
                return None;
            }
            notified.await;
        }
    }

    /// Drain all remaining queued requests on shutdown so no waiting client hangs.
    pub(crate) fn drain_on_shutdown(&self) {
        while let Some(req) = self.try_pop() {
            req.fail_backend_retryable(0, "backend pipeline shutting down");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

    async fn dummy_writer() -> ClientWriter {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, _server) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let (_read, write) = client.unwrap().into_split();
        ClientWriter::new(write)
    }

    fn dummy_request(id: usize) -> RequestContext {
        let line = format!("BODY <article-{id}@example.com>\r\n");
        RequestContext::parse(line.as_bytes()).unwrap()
    }

    #[tokio::test]
    async fn busy_worker_does_not_pipeline_while_idle_connections_remain() {
        let queue = BackendQueue::new(2, 4, 16);
        let (tx1, _rx1) = oneshot::channel();
        let (tx2, _rx2) = oneshot::channel();
        let addr = ClientAddress::new("127.0.0.1:50000".parse().unwrap());

        let first = QueuedPipelineRequest::new(dummy_request(1), dummy_writer().await, addr, tx1);
        let second = QueuedPipelineRequest::new(dummy_request(2), dummy_writer().await, addr, tx2);

        assert!(matches!(
            queue.try_enqueue(first),
            EnqueueOutcome::Enqueued {
                needs_worker_spawn: true
            }
        ));
        assert!(matches!(
            queue.try_enqueue(second),
            EnqueueOutcome::Enqueued {
                needs_worker_spawn: true
            }
        ));

        let _busy1 = queue.enter_busy();
        assert_eq!(queue.busy_workers.load(Ordering::Relaxed), 1);
        assert!(queue.try_pop_for_busy_worker(1).is_none());

        let _busy2 = queue.enter_busy();
        assert!(queue.try_pop_for_busy_worker(1).is_some());
    }

    #[tokio::test]
    async fn busy_worker_does_not_stack_depth_three_before_all_workers_reach_depth_two() {
        let queue = BackendQueue::new(2, 4, 16);
        let addr = ClientAddress::new("127.0.0.1:50003".parse().unwrap());
        let mut rxs = Vec::new();
        for id in 1..=3 {
            let (tx, rx) = oneshot::channel();
            rxs.push(rx);
            let req = QueuedPipelineRequest::new(dummy_request(id), dummy_writer().await, addr, tx);
            assert!(matches!(
                queue.try_enqueue(req),
                EnqueueOutcome::Enqueued { .. }
            ));
        }

        let _busy1 = queue.enter_busy();
        let _busy2 = queue.enter_busy();

        // Worker 1 has 2 in flight, Worker 2 has 1 in flight (total = 3 < 2 * 2).
        let mut inflight1 = InFlightCounterGuard::new(&queue);
        let mut inflight2 = InFlightCounterGuard::new(&queue);
        inflight1.add(2);
        inflight2.add(1);

        // Worker 1 (at depth 2) must NOT stack depth 3 while Worker 2 is still at depth 1.
        assert!(!queue.can_busy_worker_pipeline(2));
        assert!(queue.try_pop_for_busy_worker(2).is_none());

        // Worker 2 (at depth 1) IS allowed to pop and reach depth 2.
        assert!(queue.can_busy_worker_pipeline(1));
        assert!(queue.try_pop_for_busy_worker(1).is_some());
        inflight2.add(1);

        // Now total in_flight == 4 == max_workers * 2, so depth 3 is unlocked.
        assert!(queue.can_busy_worker_pipeline(2));
        assert!(queue.try_pop_for_busy_worker(2).is_some());
        assert_eq!(rxs.len(), 3);
    }

    #[tokio::test]
    async fn queue_full_returns_request_and_writer_to_caller() {
        let queue = BackendQueue::new(1, 4, 1);
        let (tx1, _rx1) = oneshot::channel();
        let (tx2, _rx2) = oneshot::channel();
        let addr = ClientAddress::new("127.0.0.1:50001".parse().unwrap());

        let first = QueuedPipelineRequest::new(dummy_request(1), dummy_writer().await, addr, tx1);
        let second = QueuedPipelineRequest::new(dummy_request(2), dummy_writer().await, addr, tx2);

        assert!(matches!(
            queue.try_enqueue(first),
            EnqueueOutcome::Enqueued { .. }
        ));
        match queue.try_enqueue(second) {
            EnqueueOutcome::Rejected(returned) => {
                assert_eq!(returned.lookup.request.verb(), b"BODY");
            }
            EnqueueOutcome::Enqueued { .. } => panic!("expected queue full rejection"),
        }
        assert_eq!(queue.depth(), 1);
    }

    #[tokio::test]
    async fn shutdown_wakes_idle_worker_and_drains_queued_requests() {
        let queue = std::sync::Arc::new(BackendQueue::new(1, 4, 8));
        let waiter_queue = std::sync::Arc::clone(&queue);
        let worker = tokio::spawn(async move { waiter_queue.pop_for_idle_worker().await });

        tokio::task::yield_now().await;
        queue.shutdown();

        let popped = tokio::time::timeout(std::time::Duration::from_secs(1), worker)
            .await
            .expect("worker must wake on shutdown")
            .unwrap();
        assert!(popped.is_none());

        // Drain on shutdown returns BackendRetryable to any queued request.
        let queue2 = BackendQueue::new(1, 4, 8);
        let (tx, rx) = oneshot::channel();
        let addr = ClientAddress::new("127.0.0.1:50002".parse().unwrap());
        let req = QueuedPipelineRequest::new(dummy_request(9), dummy_writer().await, addr, tx);
        assert!(matches!(
            queue2.try_enqueue(req),
            EnqueueOutcome::Enqueued { .. }
        ));
        queue2.shutdown();
        queue2.drain_on_shutdown();
        assert_eq!(queue2.depth(), 0);
        assert!(matches!(
            rx.await,
            Ok(PipelineRequestOutcome::BackendRetryable { .. })
        ));
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]

        #[test]
        fn prop_backend_queue_preserves_fifo_depth_bounds_and_worker_fairness(
            max_workers in 1usize..=4usize,
            max_pipeline_depth in 1usize..=4usize,
            max_queue_depth in 1usize..=10usize,
            ops in proptest::collection::vec((0u8..7u8, 0usize..8usize), 1..=50),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let queue = BackendQueue::new(max_workers, max_pipeline_depth, max_queue_depth);
                let addr = ClientAddress::new("127.0.0.1:50099".parse().unwrap());
                let mut next_id = 1usize;
                let mut expected_fifo: std::collections::VecDeque<usize> =
                    std::collections::VecDeque::new();
                let mut receivers: Vec<oneshot::Receiver<PipelineRequestOutcome>> = Vec::new();
                let mut busy_guards: Vec<BusyWorkerGuard<'_>> = Vec::new();
                let mut inflight_guards: Vec<(InFlightCounterGuard<'_>, usize)> = Vec::new();

                for (op, arg) in ops {
                    match op {
                        // Enqueue a request and verify capacity enforcement.
                        0 => {
                            let id = next_id;
                            next_id += 1;
                            let (tx, rx) = oneshot::channel();
                            let req = QueuedPipelineRequest::new(
                                dummy_request(id),
                                dummy_writer().await,
                                addr,
                                tx,
                            );
                            let was_full = expected_fifo.len() >= max_queue_depth;
                            match queue.try_enqueue(req) {
                                EnqueueOutcome::Enqueued { .. } => {
                                    assert!(!was_full, "enqueue must reject when queue is full");
                                    expected_fifo.push_back(id);
                                    receivers.push(rx);
                                }
                                EnqueueOutcome::Rejected(returned) => {
                                    assert!(was_full, "enqueue rejected while queue had capacity");
                                    assert_eq!(
                                        returned.lookup.request.message_id(),
                                        Some(format!("<article-{id}@example.com>").as_str())
                                    );
                                }
                            }
                        }
                        // Mark a worker busy (up to max_workers).
                        1 => {
                            if busy_guards.len() < max_workers {
                                busy_guards.push(queue.enter_busy());
                                let mut guard = InFlightCounterGuard::new(&queue);
                                guard.add(1);
                                inflight_guards.push((guard, 1));
                            }
                        }
                        // Release a busy worker and its in-flight counter.
                        2 => {
                            if !busy_guards.is_empty() {
                                let idx = arg % busy_guards.len();
                                drop(busy_guards.remove(idx));
                                drop(inflight_guards.remove(idx));
                            }
                        }
                        // Attempt busy-worker pipeline pop at an existing worker's current depth.
                        3 => {
                            if !inflight_guards.is_empty() {
                                let idx = arg % inflight_guards.len();
                                let cur_depth = inflight_guards[idx].1;
                                let total_in_flight: usize =
                                    inflight_guards.iter().map(|(_, d)| *d).sum();
                                let level_ok = cur_depth <= 1
                                    || total_in_flight >= max_workers.saturating_mul(cur_depth);
                                let should_allow = busy_guards.len() >= max_workers
                                    && !expected_fifo.is_empty()
                                    && level_ok;
                                assert_eq!(queue.can_busy_worker_pipeline(cur_depth), should_allow);
                                if cur_depth < max_pipeline_depth {
                                    let popped = queue.try_pop_for_busy_worker(cur_depth);
                                    if should_allow {
                                        let expected_id = expected_fifo.pop_front().unwrap();
                                        let req = popped
                                            .expect("eligible busy worker must pop FIFO item");
                                        assert_eq!(
                                            req.lookup.request.message_id(),
                                            Some(
                                                format!("<article-{expected_id}@example.com>")
                                                    .as_str()
                                            )
                                        );
                                        inflight_guards[idx].0.add(1);
                                        inflight_guards[idx].1 += 1;
                                    } else {
                                        assert!(popped.is_none());
                                    }
                                }
                            }
                        }
                        // Complete one in-flight item on a busy worker.
                        4 => {
                            if !inflight_guards.is_empty() {
                                let idx = arg % inflight_guards.len();
                                if inflight_guards[idx].1 > 1 {
                                    inflight_guards[idx].0.resolve(1);
                                    inflight_guards[idx].1 -= 1;
                                }
                            }
                        }
                        // Pop via idle worker when queue is non-empty.
                        5 | 6 => {
                            if !expected_fifo.is_empty() {
                                let expected_id = expected_fifo.pop_front().unwrap();
                                let req = queue
                                    .pop_for_idle_worker()
                                    .await
                                    .expect("non-empty queue must yield FIFO item");
                                assert_eq!(
                                    req.lookup.request.message_id(),
                                    Some(format!("<article-{expected_id}@example.com>").as_str())
                                );
                            }
                        }
                        _ => unreachable!(),
                    }

                    assert_eq!(queue.depth(), expected_fifo.len());
                    assert!(queue.depth() <= max_queue_depth);
                    assert_eq!(queue.busy_workers.load(Ordering::Relaxed), busy_guards.len());
                    let expected_in_flight: usize =
                        inflight_guards.iter().map(|(_, d)| *d).sum();
                    assert_eq!(queue.in_flight.load(Ordering::Relaxed), expected_in_flight);
                }

                // Drop all worker guards -> busy_workers and in_flight return to 0.
                busy_guards.clear();
                inflight_guards.clear();
                assert_eq!(queue.busy_workers.load(Ordering::Relaxed), 0);
                assert_eq!(queue.in_flight.load(Ordering::Relaxed), 0);

                // Shutdown + drain clears every remaining queued request cleanly.
                let remaining = expected_fifo.len();
                queue.shutdown();
                queue.drain_on_shutdown();
                assert_eq!(queue.depth(), 0);
                let mut retryable_count = 0usize;
                for rx in receivers {
                    if matches!(rx.await, Ok(PipelineRequestOutcome::BackendRetryable { .. })) {
                        retryable_count += 1;
                    }
                }
                assert_eq!(retryable_count, remaining);
            });
        }
    }
}
