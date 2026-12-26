//! Idle stateful socket lending and owner reclaim coordination.
//!
//! When a stateful 1:1 session is idle with no pending replies or buffered
//! bytes, its backend socket can be parked in [`StatefulLoanRegistry`] so
//! cursor-preserving pooled requests may borrow it at pool saturation.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;
use tracing::debug;

use crate::pool::connection_guard::{ConnectionGuard, IdleConnection};
use crate::pool::deadpool_connection::PooledConnection;
use crate::pool::health_check::check_tcp_alive;
use crate::pool::provider::DeadpoolConnectionProvider;

const IDLE_LIVENESS_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Policy controlling whether a checkout may borrow an idle stateful socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckoutPolicy {
    /// Only check out unowned connections from deadpool.
    Standard,
    /// Allow borrowing an idle stateful socket when deadpool is saturated.
    AllowIdleStatefulBorrow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReclaimError {
    Retired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StatefulExitDisposition {
    RetireClient,
    RetireBackend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SlotKey {
    index: usize,
    generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerWaitState {
    Idle,
    WaitingToReclaim,
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // Avoid boxing PooledConnection on the hot park/borrow path.
enum SlotPhase {
    Active,
    /// Parked and linked in `ParkedQueue`; available to borrowers.
    ParkedLendable(PooledConnection),
    /// Returned by a borrower for a waking owner; unlinked from `ParkedQueue`.
    ParkedForOwner(PooledConnection),
    Borrowed(OwnerWaitState),
    OwnerExitedWhileBorrowed,
    Retired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueLink {
    Unlinked,
    Linked {
        prev: Option<usize>,
        next: Option<usize>,
    },
}

#[derive(Debug)]
struct SlotEntry {
    phase: SlotPhase,
    queue_link: QueueLink,
    owner_notify: Arc<Notify>,
    retired_notify: Arc<Notify>,
}

#[derive(Debug, Default)]
struct SlotRecord {
    generation: u64,
    entry: Option<SlotEntry>,
}

#[derive(Debug, Default)]
struct ParkedQueue {
    head: Option<usize>,
    tail: Option<usize>,
    len: usize,
}

#[derive(Debug, Default)]
struct RegistryInner {
    slots: Vec<SlotRecord>,
    free_ids: Vec<usize>,
    parked_queue: ParkedQueue,
}

impl RegistryInner {
    fn allocate_active(&mut self) -> (SlotKey, Arc<Notify>, Arc<Notify>) {
        let owner_notify = Arc::new(Notify::new());
        let retired_notify = Arc::new(Notify::new());
        let entry = SlotEntry {
            phase: SlotPhase::Active,
            queue_link: QueueLink::Unlinked,
            owner_notify: Arc::clone(&owner_notify),
            retired_notify: Arc::clone(&retired_notify),
        };

        let key = if let Some(index) = self.free_ids.pop() {
            let record = &mut self.slots[index];
            record.entry = Some(entry);
            SlotKey {
                index,
                generation: record.generation,
            }
        } else {
            let index = self.slots.len();
            self.slots.push(SlotRecord {
                generation: 0,
                entry: Some(entry),
            });
            SlotKey {
                index,
                generation: 0,
            }
        };

        (key, owner_notify, retired_notify)
    }

    fn slot_mut(&mut self, key: SlotKey) -> Option<&mut SlotEntry> {
        let record = self.slots.get_mut(key.index)?;
        if record.generation != key.generation {
            return None;
        }
        record.entry.as_mut()
    }

    fn push_back(&mut self, index: usize) {
        let old_tail = self.parked_queue.tail;
        let entry = self.slots[index]
            .entry
            .as_ref()
            .expect("queued slot must be live");
        assert_eq!(
            entry.queue_link,
            QueueLink::Unlinked,
            "cannot enqueue an already linked slot"
        );
        assert!(
            matches!(entry.phase, SlotPhase::ParkedLendable(_)),
            "only ParkedLendable slots may enter ParkedQueue"
        );

        if let Some(tail_idx) = old_tail {
            let tail_entry = self.slots[tail_idx]
                .entry
                .as_mut()
                .expect("queue tail slot must be live");
            match &mut tail_entry.queue_link {
                QueueLink::Linked { next, .. } => {
                    debug_assert!(next.is_none());
                    *next = Some(index);
                }
                QueueLink::Unlinked => unreachable!("queue tail must be linked"),
            }
        } else {
            debug_assert!(self.parked_queue.head.is_none());
            self.parked_queue.head = Some(index);
        }

        self.parked_queue.tail = Some(index);
        self.parked_queue.len += 1;
        let entry = self.slots[index]
            .entry
            .as_mut()
            .expect("queued slot must be live");
        entry.queue_link = QueueLink::Linked {
            prev: old_tail,
            next: None,
        };
    }

    fn unlink(&mut self, index: usize) -> bool {
        let Some(entry) = self
            .slots
            .get_mut(index)
            .and_then(|record| record.entry.as_mut())
        else {
            return false;
        };
        let QueueLink::Linked { prev, next } =
            std::mem::replace(&mut entry.queue_link, QueueLink::Unlinked)
        else {
            return false;
        };

        match prev {
            Some(prev_idx) => {
                let prev_entry = self.slots[prev_idx]
                    .entry
                    .as_mut()
                    .expect("linked predecessor slot must be live");
                match &mut prev_entry.queue_link {
                    QueueLink::Linked {
                        next: prev_next, ..
                    } => *prev_next = next,
                    QueueLink::Unlinked => unreachable!("linked predecessor must be Linked"),
                }
            }
            None => self.parked_queue.head = next,
        }

        match next {
            Some(next_idx) => {
                let next_entry = self.slots[next_idx]
                    .entry
                    .as_mut()
                    .expect("linked successor slot must be live");
                match &mut next_entry.queue_link {
                    QueueLink::Linked {
                        prev: next_prev, ..
                    } => *next_prev = prev,
                    QueueLink::Unlinked => unreachable!("linked successor must be Linked"),
                }
            }
            None => self.parked_queue.tail = prev,
        }

        self.parked_queue.len -= 1;
        true
    }

    fn pop_front(&mut self) -> Option<usize> {
        let head = self.parked_queue.head?;
        let removed = self.unlink(head);
        debug_assert!(removed);
        Some(head)
    }

    fn free_slot(&mut self, key: SlotKey) -> Option<SlotEntry> {
        let record = self.slots.get(key.index)?;
        if record.generation != key.generation || record.entry.is_none() {
            return None;
        }
        self.unlink(key.index);
        let record = &mut self.slots[key.index];
        let entry = record.entry.take()?;
        record.generation = record.generation.wrapping_add(1);
        self.free_ids.push(key.index);
        Some(entry)
    }

    fn take_parked(&mut self, key: SlotKey, next_phase: SlotPhase) -> Option<PooledConnection> {
        let is_parked = matches!(
            self.slot_mut(key).map(|entry| &entry.phase),
            Some(SlotPhase::ParkedLendable(_) | SlotPhase::ParkedForOwner(_))
        );
        if !is_parked {
            return None;
        }
        let unlinked = self.unlink(key.index);
        let entry = self.slot_mut(key)?;
        let old = std::mem::replace(&mut entry.phase, next_phase);
        match old {
            SlotPhase::ParkedLendable(conn) => {
                debug_assert!(unlinked);
                Some(conn)
            }
            SlotPhase::ParkedForOwner(conn) => {
                debug_assert!(!unlinked);
                Some(conn)
            }
            _ => unreachable!("checked parked phase above"),
        }
    }

    fn pop_parked_for_borrow(
        &mut self,
    ) -> Option<(SlotKey, PooledConnection, Arc<Notify>, Arc<Notify>)> {
        let index = self.pop_front()?;
        let record = &mut self.slots[index];
        let entry = record
            .entry
            .as_mut()
            .expect("popped parked slot must be live");
        let old = std::mem::replace(&mut entry.phase, SlotPhase::Borrowed(OwnerWaitState::Idle));
        let SlotPhase::ParkedLendable(conn) = old else {
            unreachable!("ParkedQueue must only contain ParkedLendable slots");
        };
        Some((
            SlotKey {
                index,
                generation: record.generation,
            },
            conn,
            Arc::clone(&entry.owner_notify),
            Arc::clone(&entry.retired_notify),
        ))
    }

    #[cfg(test)]
    fn assert_queue_invariants(&self) {
        let mut visited = vec![false; self.slots.len()];
        let mut forward = Vec::new();
        let mut cursor = self.parked_queue.head;
        let mut expected_prev = None;

        while let Some(idx) = cursor {
            assert!(!visited[idx], "cycle detected in ParkedQueue at slot {idx}");
            visited[idx] = true;
            forward.push(idx);

            let entry = self.slots[idx]
                .entry
                .as_ref()
                .expect("linked queue node must have live SlotEntry");
            assert!(
                matches!(entry.phase, SlotPhase::ParkedLendable(_)),
                "linked slot {idx} must be in ParkedLendable phase"
            );
            let QueueLink::Linked { prev, next } = entry.queue_link else {
                panic!("queued slot {idx} must have QueueLink::Linked");
            };
            assert_eq!(prev, expected_prev, "mismatched prev link at slot {idx}");
            expected_prev = Some(idx);
            cursor = next;
        }

        assert_eq!(
            expected_prev, self.parked_queue.tail,
            "ParkedQueue tail mismatch"
        );
        assert_eq!(
            forward.len(),
            self.parked_queue.len,
            "ParkedQueue len mismatch"
        );

        let mut backward = Vec::new();
        let mut back_cursor = self.parked_queue.tail;
        let mut expected_next = None;
        while let Some(idx) = back_cursor {
            backward.push(idx);
            let entry = self.slots[idx]
                .entry
                .as_ref()
                .expect("backward linked queue node must have live SlotEntry");
            let QueueLink::Linked { prev, next } = entry.queue_link else {
                panic!("backward queued slot {idx} must have QueueLink::Linked");
            };
            assert_eq!(next, expected_next, "mismatched next link at slot {idx}");
            expected_next = Some(idx);
            back_cursor = prev;
        }
        assert_eq!(
            expected_next, self.parked_queue.head,
            "ParkedQueue backward head mismatch"
        );
        backward.reverse();
        assert_eq!(
            forward, backward,
            "forward/backward queue traversal mismatch"
        );

        for (idx, record) in self.slots.iter().enumerate() {
            let Some(entry) = record.entry.as_ref() else {
                assert!(!visited[idx], "freed slot {idx} is still in ParkedQueue");
                continue;
            };
            match (&entry.phase, entry.queue_link) {
                (SlotPhase::ParkedLendable(_), QueueLink::Linked { .. }) => {
                    assert!(
                        visited[idx],
                        "ParkedLendable slot {idx} is Linked but unreachable from head"
                    );
                }
                (SlotPhase::ParkedLendable(_), QueueLink::Unlinked) => {
                    panic!("ParkedLendable slot {idx} must be Linked");
                }
                (_, QueueLink::Linked { .. }) => {
                    panic!("non-ParkedLendable slot {idx} must be Unlinked");
                }
                (_, QueueLink::Unlinked) => {
                    assert!(
                        !visited[idx],
                        "Unlinked slot {idx} reached from ParkedQueue head"
                    );
                }
            }
        }
    }
}

/// RAII handle carried inside `GuardedConnection::BorrowedStateful` for an active loan.
#[derive(Debug)]
pub(crate) struct BorrowedStatefulGuard {
    provider: DeadpoolConnectionProvider,
    key: Option<SlotKey>,
}

impl BorrowedStatefulGuard {
    pub(crate) fn return_borrowed(mut self, conn: PooledConnection) {
        let key = self
            .key
            .take()
            .expect("borrowed stateful guard already consumed");
        self.provider
            .stateful_loans()
            .return_borrowed(&self.provider, key, conn);
    }

    pub(crate) fn retire(mut self) {
        if let Some(key) = self.key.take() {
            self.provider.stateful_loans().retire_borrowed(key);
        }
    }
}

impl Drop for BorrowedStatefulGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.provider.stateful_loans().retire_borrowed(key);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LivenessPoll {
    Healthy,
    WaitForNotify,
    Retired,
}

/// Queue and wakeup registry of parked idle stateful sockets.
#[derive(Debug, Default)]
pub(crate) struct StatefulLoanRegistry {
    inner: std::sync::Mutex<RegistryInner>,
    /// Mirrors `inner.parked_queue.len` so `StatefulLoanWakeGuard` skips pool status
    /// checks and `Notify` traffic when no stateful sockets are parked.
    parked_lendable_count: AtomicUsize,
    borrower_notify: Notify,
    /// Number of `AllowIdleStatefulBorrow` callers currently waiting for a loan.
    waiting_borrowers: AtomicUsize,
    /// Wakes unparked idle stateful sessions when a borrower starts waiting.
    borrower_arrived_notify: Notify,
}

impl StatefulLoanRegistry {
    fn with_inner<R>(&self, f: impl FnOnce(&mut RegistryInner) -> R) -> R {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = f(&mut inner);
        let new_len = inner.parked_queue.len;
        if self.parked_lendable_count.load(Ordering::Relaxed) != new_len {
            self.parked_lendable_count.store(new_len, Ordering::SeqCst);
        }
        result
    }

    #[cfg(test)]
    pub(crate) fn has_owner_waiting_to_reclaim(&self) -> bool {
        self.with_inner(|inner| {
            inner.slots.iter().any(|record| {
                record.entry.as_ref().is_some_and(|entry| {
                    matches!(
                        entry.phase,
                        SlotPhase::Borrowed(OwnerWaitState::WaitingToReclaim)
                    )
                })
            })
        })
    }

    #[cfg(test)]
    fn is_parked_socket_closed(&self, key: SlotKey) -> bool {
        self.with_inner(|inner| {
            let Some(entry) = inner.slot_mut(key) else {
                return false;
            };
            let (SlotPhase::ParkedLendable(conn) | SlotPhase::ParkedForOwner(conn)) = &entry.phase
            else {
                return false;
            };
            let mut buf = [0u8; 1];
            matches!(conn.underlying_tcp_stream().try_read(&mut buf), Ok(0))
        })
    }

    pub(crate) fn has_parked_lendable(&self) -> bool {
        self.parked_lendable_count.load(Ordering::SeqCst) > 0
    }

    pub(crate) fn has_waiting_borrowers(&self) -> bool {
        self.waiting_borrowers.load(Ordering::SeqCst) > 0
    }

    pub(crate) fn borrower_arrived_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.borrower_arrived_notify.notified()
    }

    pub(super) fn notify_borrower_arrived(&self) {
        self.borrower_arrived_notify.notify_waiters();
    }

    fn allocate_active(&self) -> (SlotKey, Arc<Notify>, Arc<Notify>) {
        self.with_inner(RegistryInner::allocate_active)
    }

    fn park(&self, key: SlotKey, conn: PooledConnection) {
        self.with_inner(|inner| {
            let entry = inner
                .slot_mut(key)
                .expect("parking stateful session must hold a live slot");
            assert_eq!(
                entry.queue_link,
                QueueLink::Unlinked,
                "active stateful slot must not already be queued"
            );
            assert!(
                matches!(entry.phase, SlotPhase::Active),
                "active stateful slot must not hold a parked or borrowed socket"
            );
            entry.phase = SlotPhase::ParkedLendable(conn);
            inner.push_back(key.index);
        });
        self.borrower_notify.notify_one();
    }

    pub(super) fn notify_waiters(&self) {
        self.borrower_notify.notify_waiters();
    }

    pub(super) fn try_borrow(
        &self,
        provider: &DeadpoolConnectionProvider,
    ) -> Option<IdleConnection> {
        #[allow(clippy::large_enum_variant)]
        enum BorrowAttempt {
            Empty,
            Borrowed {
                key: SlotKey,
                conn: PooledConnection,
            },
            Dead {
                conn: PooledConnection,
                owner_notify: Arc<Notify>,
                retired_notify: Arc<Notify>,
                err: deadpool::managed::RecycleError<crate::connection_error::ConnectionError>,
            },
        }

        loop {
            if !provider.can_borrow_parked_stateful() {
                return None;
            }
            let attempt = self.with_inner(|inner| {
                let Some((key, mut conn, owner_notify, retired_notify)) =
                    inner.pop_parked_for_borrow()
                else {
                    return BorrowAttempt::Empty;
                };
                match check_tcp_alive(&mut conn) {
                    Ok(()) => BorrowAttempt::Borrowed { key, conn },
                    Err(err) => {
                        let entry = inner
                            .slot_mut(key)
                            .expect("popped slot must remain live under lock");
                        entry.phase = SlotPhase::Retired;
                        BorrowAttempt::Dead {
                            conn,
                            owner_notify,
                            retired_notify,
                            err,
                        }
                    }
                }
            });

            match attempt {
                BorrowAttempt::Empty => return None,
                BorrowAttempt::Borrowed { key, conn } => {
                    let borrowed_guard = BorrowedStatefulGuard {
                        provider: provider.clone(),
                        key: Some(key),
                    };
                    return Some(IdleConnection::new_borrowed_stateful(
                        conn,
                        provider.clone(),
                        borrowed_guard,
                    ));
                }
                BorrowAttempt::Dead {
                    conn,
                    owner_notify,
                    retired_notify,
                    err,
                } => {
                    debug!(
                        pool = %provider.name(),
                        error = %err,
                        "Parked stateful connection failed pre-borrow liveness check; retiring"
                    );
                    owner_notify.notify_one();
                    retired_notify.notify_waiters();
                    provider.remove_with_cooldown(conn);
                }
            }
        }
    }

    pub(super) async fn wait_and_borrow(
        &self,
        provider: &DeadpoolConnectionProvider,
    ) -> IdleConnection {
        struct BorrowWaitGuard<'a> {
            registry: &'a StatefulLoanRegistry,
            provider: &'a DeadpoolConnectionProvider,
            notify_next_on_cancel: bool,
        }

        impl BorrowWaitGuard<'_> {
            fn disarm(&mut self) {
                self.notify_next_on_cancel = false;
            }
        }

        impl Drop for BorrowWaitGuard<'_> {
            fn drop(&mut self) {
                self.registry
                    .waiting_borrowers
                    .fetch_sub(1, Ordering::SeqCst);
                if self.notify_next_on_cancel
                    && self.registry.has_parked_lendable()
                    && self.provider.can_borrow_parked_stateful()
                {
                    self.registry.borrower_notify.notify_one();
                }
            }
        }

        self.waiting_borrowers.fetch_add(1, Ordering::SeqCst);
        let mut wait_guard = BorrowWaitGuard {
            registry: self,
            provider,
            notify_next_on_cancel: true,
        };
        if provider.can_borrow_parked_stateful() {
            self.borrower_arrived_notify.notify_waiters();
        }

        loop {
            let notified = self.borrower_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(conn) = self.try_borrow(provider) {
                wait_guard.disarm();
                return conn;
            }

            notified.await;
        }
    }

    fn return_borrowed(
        &self,
        provider: &DeadpoolConnectionProvider,
        key: SlotKey,
        conn: PooledConnection,
    ) {
        #[allow(clippy::large_enum_variant)]
        enum ReturnOutcome {
            ReturnedToOwner {
                owner_notify: Arc<Notify>,
                retired_notify: Arc<Notify>,
            },
            ReEnqueued {
                retired_notify: Arc<Notify>,
            },
            OwnerExited {
                conn: PooledConnection,
                retired_notify: Option<Arc<Notify>>,
            },
        }

        let outcome = self.with_inner(|inner| match inner.slot_mut(key) {
            None => ReturnOutcome::OwnerExited {
                conn,
                retired_notify: None,
            },
            Some(entry) => match entry.phase {
                SlotPhase::Borrowed(OwnerWaitState::WaitingToReclaim) => {
                    entry.phase = SlotPhase::ParkedForOwner(conn);
                    ReturnOutcome::ReturnedToOwner {
                        owner_notify: Arc::clone(&entry.owner_notify),
                        retired_notify: Arc::clone(&entry.retired_notify),
                    }
                }
                SlotPhase::Borrowed(OwnerWaitState::Idle) => {
                    entry.phase = SlotPhase::ParkedLendable(conn);
                    let retired_notify = Arc::clone(&entry.retired_notify);
                    inner.push_back(key.index);
                    ReturnOutcome::ReEnqueued { retired_notify }
                }
                SlotPhase::OwnerExitedWhileBorrowed => {
                    let retired_notify = inner.free_slot(key).map(|entry| entry.retired_notify);
                    ReturnOutcome::OwnerExited {
                        conn,
                        retired_notify,
                    }
                }
                SlotPhase::Active
                | SlotPhase::ParkedLendable(_)
                | SlotPhase::ParkedForOwner(_)
                | SlotPhase::Retired => {
                    unreachable!("return_borrowed called on non-borrowed stateful slot")
                }
            },
        });

        match outcome {
            ReturnOutcome::ReturnedToOwner {
                owner_notify,
                retired_notify,
            } => {
                owner_notify.notify_one();
                retired_notify.notify_waiters();
            }
            ReturnOutcome::ReEnqueued { retired_notify } => {
                retired_notify.notify_waiters();
                self.borrower_notify.notify_one();
            }
            ReturnOutcome::OwnerExited {
                conn,
                retired_notify,
            } => {
                if let Some(retired_notify) = retired_notify {
                    retired_notify.notify_waiters();
                }
                provider.remove_without_cooldown(conn);
            }
        }
    }

    fn retire_borrowed(&self, key: SlotKey) {
        enum RetireAction {
            OwnerExited {
                retired_notify: Arc<Notify>,
            },
            OwnerAlive {
                owner_notify: Arc<Notify>,
                retired_notify: Arc<Notify>,
            },
            AlreadyGone,
        }

        let action = self.with_inner(|inner| match inner.slot_mut(key) {
            None => RetireAction::AlreadyGone,
            Some(entry) => match entry.phase {
                SlotPhase::OwnerExitedWhileBorrowed => {
                    inner
                        .free_slot(key)
                        .map_or(RetireAction::AlreadyGone, |entry| {
                            RetireAction::OwnerExited {
                                retired_notify: entry.retired_notify,
                            }
                        })
                }
                SlotPhase::Borrowed(_) => {
                    let owner_notify = Arc::clone(&entry.owner_notify);
                    let retired_notify = Arc::clone(&entry.retired_notify);
                    entry.phase = SlotPhase::Retired;
                    RetireAction::OwnerAlive {
                        owner_notify,
                        retired_notify,
                    }
                }
                SlotPhase::Active
                | SlotPhase::ParkedLendable(_)
                | SlotPhase::ParkedForOwner(_)
                | SlotPhase::Retired => RetireAction::AlreadyGone,
            },
        });

        match action {
            RetireAction::OwnerExited { retired_notify } => {
                retired_notify.notify_waiters();
            }
            RetireAction::OwnerAlive {
                owner_notify,
                retired_notify,
            } => {
                owner_notify.notify_one();
                retired_notify.notify_waiters();
            }
            RetireAction::AlreadyGone => {}
        }
    }

    fn poll_parked_liveness(
        &self,
        key: SlotKey,
        provider: &DeadpoolConnectionProvider,
        retired_notify: &Arc<Notify>,
    ) -> LivenessPoll {
        #[allow(clippy::large_enum_variant)]
        enum PollAction {
            Healthy,
            WaitForNotify,
            AlreadyRetired,
            RetireDead {
                conn: PooledConnection,
                owner_notify: Arc<Notify>,
                err: deadpool::managed::RecycleError<crate::connection_error::ConnectionError>,
            },
        }

        let action = self.with_inner(|inner| {
            let Some(entry) = inner.slot_mut(key) else {
                return PollAction::AlreadyRetired;
            };
            match &mut entry.phase {
                SlotPhase::Retired | SlotPhase::OwnerExitedWhileBorrowed => {
                    PollAction::AlreadyRetired
                }
                SlotPhase::Active | SlotPhase::Borrowed(_) => PollAction::WaitForNotify,
                SlotPhase::ParkedLendable(conn) | SlotPhase::ParkedForOwner(conn) => {
                    match check_tcp_alive(conn) {
                        Ok(()) => PollAction::Healthy,
                        Err(err) => {
                            let owner_notify = Arc::clone(&entry.owner_notify);
                            let conn = inner
                                .take_parked(key, SlotPhase::Retired)
                                .expect("matched parked phase");
                            PollAction::RetireDead {
                                conn,
                                owner_notify,
                                err,
                            }
                        }
                    }
                }
            }
        });

        match action {
            PollAction::Healthy => LivenessPoll::Healthy,
            PollAction::WaitForNotify => LivenessPoll::WaitForNotify,
            PollAction::AlreadyRetired => LivenessPoll::Retired,
            PollAction::RetireDead {
                conn,
                owner_notify,
                err,
            } => {
                debug!(
                    pool = %provider.name(),
                    error = %err,
                    "Parked stateful connection failed idle liveness check; retiring"
                );
                owner_notify.notify_one();
                retired_notify.notify_waiters();
                provider.remove_with_cooldown(conn);
                LivenessPoll::Retired
            }
        }
    }

    async fn wait_for_retirement(
        &self,
        key: SlotKey,
        provider: &DeadpoolConnectionProvider,
        retired_notify: &Arc<Notify>,
    ) {
        loop {
            let notified = retired_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            match self.poll_parked_liveness(key, provider, retired_notify) {
                LivenessPoll::Retired => return,
                LivenessPoll::WaitForNotify => notified.await,
                LivenessPoll::Healthy => {
                    tokio::select! {
                        () = &mut notified => {}
                        () = tokio::time::sleep(IDLE_LIVENESS_POLL_INTERVAL) => {}
                    }
                }
            }
        }
    }

    fn cancel_reclaim(&self, key: SlotKey) {
        let should_notify_borrowers = self.with_inner(|inner| {
            let Some(entry) = inner.slot_mut(key) else {
                return false;
            };
            match &mut entry.phase {
                SlotPhase::Borrowed(wait_state) => {
                    *wait_state = OwnerWaitState::Idle;
                    false
                }
                SlotPhase::ParkedForOwner(_) => {
                    let SlotPhase::ParkedForOwner(conn) =
                        std::mem::replace(&mut entry.phase, SlotPhase::Active)
                    else {
                        unreachable!("matched ParkedForOwner");
                    };
                    entry.phase = SlotPhase::ParkedLendable(conn);
                    inner.push_back(key.index);
                    true
                }
                SlotPhase::ParkedLendable(_)
                | SlotPhase::Active
                | SlotPhase::OwnerExitedWhileBorrowed
                | SlotPhase::Retired => false,
            }
        });

        if should_notify_borrowers {
            self.borrower_notify.notify_one();
        }
    }

    async fn reclaim(
        &self,
        key: SlotKey,
        provider: &DeadpoolConnectionProvider,
        owner_notify: &Arc<Notify>,
    ) -> Result<PooledConnection, ReclaimError> {
        struct ReclaimCancelGuard<'a> {
            registry: &'a StatefulLoanRegistry,
            key: Option<SlotKey>,
        }

        impl ReclaimCancelGuard<'_> {
            fn disarm(&mut self) {
                self.key = None;
            }
        }

        impl Drop for ReclaimCancelGuard<'_> {
            fn drop(&mut self) {
                if let Some(key) = self.key.take() {
                    self.registry.cancel_reclaim(key);
                }
            }
        }

        let mut cancel_guard = ReclaimCancelGuard {
            registry: self,
            key: Some(key),
        };

        loop {
            let notified = owner_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            #[allow(clippy::large_enum_variant)]
            enum ReclaimStep {
                Take(PooledConnection),
                Wait,
                Retired(Option<Arc<Notify>>),
            }

            let step = self.with_inner(|inner| match inner.slot_mut(key) {
                None => ReclaimStep::Retired(None),
                Some(entry) => match &mut entry.phase {
                    SlotPhase::ParkedLendable(_) | SlotPhase::ParkedForOwner(_) => {
                        let conn = inner
                            .take_parked(key, SlotPhase::Active)
                            .expect("matched parked phase");
                        ReclaimStep::Take(conn)
                    }
                    SlotPhase::Retired => {
                        let retired_notify = inner.free_slot(key).map(|entry| entry.retired_notify);
                        ReclaimStep::Retired(retired_notify)
                    }
                    SlotPhase::Borrowed(wait_state) => {
                        *wait_state = OwnerWaitState::WaitingToReclaim;
                        ReclaimStep::Wait
                    }
                    SlotPhase::Active | SlotPhase::OwnerExitedWhileBorrowed => {
                        unreachable!("reclaim called on non-parked stateful slot")
                    }
                },
            });

            match step {
                ReclaimStep::Take(mut conn) => {
                    cancel_guard.disarm();
                    match check_tcp_alive(&mut conn) {
                        Ok(()) => return Ok(conn),
                        Err(err) => {
                            debug!(
                                pool = %provider.name(),
                                error = %err,
                                "Parked stateful connection failed reclaim liveness check; retiring"
                            );
                            let retired_notify = self
                                .with_inner(|inner| inner.free_slot(key))
                                .map(|entry| entry.retired_notify);
                            if let Some(retired_notify) = retired_notify {
                                retired_notify.notify_waiters();
                            }
                            provider.remove_with_cooldown(conn);
                            return Err(ReclaimError::Retired);
                        }
                    }
                }
                ReclaimStep::Retired(retired_notify) => {
                    cancel_guard.disarm();
                    if let Some(retired_notify) = retired_notify {
                        retired_notify.notify_waiters();
                    }
                    return Err(ReclaimError::Retired);
                }
                ReclaimStep::Wait => {
                    notified.await;
                }
            }
        }
    }

    fn release_on_owner_exit(
        &self,
        key: SlotKey,
        provider: &DeadpoolConnectionProvider,
        disposition: StatefulExitDisposition,
    ) {
        #[allow(clippy::large_enum_variant)]
        enum ReleaseOutcome {
            None,
            NotifyRetired(Arc<Notify>),
            RemoveParked {
                conn: PooledConnection,
                retired_notify: Arc<Notify>,
            },
        }

        let outcome = self.with_inner(|inner| {
            let Some(entry) = inner.slot_mut(key) else {
                return ReleaseOutcome::None;
            };
            match entry.phase {
                SlotPhase::Borrowed(_) => {
                    entry.phase = SlotPhase::OwnerExitedWhileBorrowed;
                    ReleaseOutcome::NotifyRetired(Arc::clone(&entry.retired_notify))
                }
                SlotPhase::Active
                | SlotPhase::ParkedLendable(_)
                | SlotPhase::ParkedForOwner(_)
                | SlotPhase::Retired => {
                    let entry = inner
                        .free_slot(key)
                        .expect("slot_mut just matched live slot");
                    match entry.phase {
                        SlotPhase::ParkedLendable(conn) | SlotPhase::ParkedForOwner(conn) => {
                            ReleaseOutcome::RemoveParked {
                                conn,
                                retired_notify: entry.retired_notify,
                            }
                        }
                        SlotPhase::Active
                        | SlotPhase::Retired
                        | SlotPhase::Borrowed(_)
                        | SlotPhase::OwnerExitedWhileBorrowed => {
                            ReleaseOutcome::NotifyRetired(entry.retired_notify)
                        }
                    }
                }
                SlotPhase::OwnerExitedWhileBorrowed => ReleaseOutcome::None,
            }
        });

        match outcome {
            ReleaseOutcome::None => {}
            ReleaseOutcome::NotifyRetired(retired_notify) => {
                retired_notify.notify_waiters();
            }
            ReleaseOutcome::RemoveParked {
                conn,
                retired_notify,
            } => {
                retired_notify.notify_waiters();
                match disposition {
                    StatefulExitDisposition::RetireClient => {
                        provider.remove_without_cooldown(conn);
                    }
                    StatefulExitDisposition::RetireBackend => {
                        provider.remove_with_cooldown(conn);
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn queue_len(&self) -> usize {
        self.with_inner(|inner| inner.parked_queue.len)
    }

    #[cfg(test)]
    pub(super) fn live_slot_count(&self) -> usize {
        self.with_inner(|inner| {
            inner
                .slots
                .iter()
                .filter(|record| record.entry.is_some())
                .count()
        })
    }

    #[cfg(test)]
    fn assert_queue_invariants(&self) {
        let len = self.with_inner(|inner| {
            inner.assert_queue_invariants();
            inner.parked_queue.len
        });
        assert_eq!(self.has_parked_lendable(), len > 0);
    }

    #[cfg(test)]
    fn queued_slot_indices(&self) -> Vec<usize> {
        self.with_inner(|inner| {
            let mut indices = Vec::with_capacity(inner.parked_queue.len);
            let mut cursor = inner.parked_queue.head;
            while let Some(idx) = cursor {
                indices.push(idx);
                let entry = inner.slots[idx]
                    .entry
                    .as_ref()
                    .expect("queued slot must be live");
                let QueueLink::Linked { next, .. } = entry.queue_link else {
                    panic!("queued slot must be Linked");
                };
                cursor = next;
            }
            indices
        })
    }
}

#[allow(clippy::large_enum_variant)]
enum SessionState {
    Active { conn: ConnectionGuard, key: SlotKey },
    Parked { key: SlotKey },
    Closed,
}

/// Stateful session owner handle for a dedicated backend connection that can
/// be lent to cursor-preserving pooled requests while idle.
pub(crate) struct StatefulConnectionSession {
    state: SessionState,
    provider: DeadpoolConnectionProvider,
    owner_notify: Arc<Notify>,
    retired_notify: Arc<Notify>,
}

impl StatefulConnectionSession {
    pub(crate) fn new(conn: ConnectionGuard) -> Self {
        let provider = conn.provider().clone();
        let (key, owner_notify, retired_notify) = provider.stateful_loans().allocate_active();
        Self {
            state: SessionState::Active { conn, key },
            provider,
            owner_notify,
            retired_notify,
        }
    }

    pub(crate) const fn provider(&self) -> &DeadpoolConnectionProvider {
        &self.provider
    }

    pub(crate) fn framing_stream(
        &mut self,
        access: crate::session::multiline_framing::FramerAccess,
    ) -> &mut crate::stream::ConnectionStream {
        match &mut self.state {
            SessionState::Active { conn, .. } => conn.framing_stream(access),
            SessionState::Parked { .. } | SessionState::Closed => {
                panic!("stateful session must hold active connection when accessing stream")
            }
        }
    }

    pub(crate) fn can_park(&self) -> bool {
        match &self.state {
            SessionState::Active { conn, .. } => conn.pending_bytes_len() == 0,
            SessionState::Parked { .. } | SessionState::Closed => false,
        }
    }

    pub(crate) fn has_waiting_borrowers(&self) -> bool {
        self.provider.stateful_loans().has_waiting_borrowers()
    }

    pub(crate) fn clone_loan_registry(&self) -> Arc<StatefulLoanRegistry> {
        self.provider.stateful_loans_arc()
    }

    pub(crate) fn park(&mut self) {
        let SessionState::Active { conn, key } =
            std::mem::replace(&mut self.state, SessionState::Closed)
        else {
            panic!("stateful session must hold active connection before parking");
        };
        let pooled = conn.into_parked_stateful_connection();
        self.state = SessionState::Parked { key };
        self.provider.stateful_loans().park(key, pooled);
    }

    pub(crate) fn wait_for_retirement(
        &self,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let provider = self.provider.clone();
        let key = match self.state {
            SessionState::Active { key, .. } | SessionState::Parked { key } => Some(key),
            SessionState::Closed => None,
        };
        let retired_notify = Arc::clone(&self.retired_notify);
        async move {
            let Some(key) = key else {
                return;
            };
            provider
                .stateful_loans()
                .wait_for_retirement(key, &provider, &retired_notify)
                .await;
        }
    }

    pub(crate) async fn reclaim(&mut self) -> Result<(), ReclaimError> {
        let key = match self.state {
            SessionState::Parked { key } => key,
            SessionState::Active { .. } => {
                panic!("stateful session must be parked before reclaiming")
            }
            SessionState::Closed => return Err(ReclaimError::Retired),
        };
        match self
            .provider
            .stateful_loans()
            .reclaim(key, &self.provider, &self.owner_notify)
            .await
        {
            Ok(pooled) => {
                self.state = SessionState::Active {
                    conn: ConnectionGuard::from_reclaimed_stateful(pooled, self.provider.clone()),
                    key,
                };
                Ok(())
            }
            Err(ReclaimError::Retired) => {
                self.state = SessionState::Closed;
                Err(ReclaimError::Retired)
            }
        }
    }

    pub(crate) fn finish(mut self, disposition: StatefulExitDisposition) {
        self.exit(disposition);
    }

    #[cfg(test)]
    pub(crate) fn wait_for_parked_socket_closed(
        &self,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let SessionState::Parked { key } = self.state else {
            panic!("stateful session must be parked");
        };
        let provider = self.provider.clone();
        async move {
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while !provider.stateful_loans().is_parked_socket_closed(key) {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("parked socket did not observe backend EOF before deadline");
        }
    }

    fn exit(&mut self, disposition: StatefulExitDisposition) {
        match std::mem::replace(&mut self.state, SessionState::Closed) {
            SessionState::Active { conn, key } => {
                self.provider.stateful_loans().release_on_owner_exit(
                    key,
                    &self.provider,
                    disposition,
                );
                match disposition {
                    StatefulExitDisposition::RetireClient => conn.fail_client(),
                    StatefulExitDisposition::RetireBackend => conn.fail_backend(),
                }
            }
            SessionState::Parked { key } => {
                self.provider.stateful_loans().release_on_owner_exit(
                    key,
                    &self.provider,
                    disposition,
                );
            }
            SessionState::Closed => {}
        }
    }
}

impl Drop for StatefulConnectionSession {
    fn drop(&mut self) {
        self.exit(StatefulExitDisposition::RetireClient);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::RequestContext;
    use std::future::Future;
    use std::sync::atomic::AtomicBool;
    use std::task::{Context, Poll, Wake, Waker};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    struct FlagWaker(AtomicBool);

    impl FlagWaker {
        fn new() -> Arc<Self> {
            Arc::new(Self(AtomicBool::new(false)))
        }

        fn was_woken(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    async fn spawn_greeting_server_with_first_close(
        close_first: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut close_first = close_first;
            while let Ok((stream, _)) = listener.accept().await {
                let mut close_rx = close_first.take();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = String::new();
                    loop {
                        line.clear();
                        let read_res = if let Some(rx) = close_rx.as_mut() {
                            tokio::select! {
                                _ = rx => break,
                                res = reader.read_line(&mut line) => res,
                            }
                        } else {
                            reader.read_line(&mut line).await
                        };
                        match read_res {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let cmd = line.trim().to_ascii_uppercase();
                                if cmd == "COMPRESS DEFLATE" {
                                    let _ = write_half.write_all(b"500 Not supported\r\n").await;
                                } else if cmd == "QUIT" {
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
        port
    }

    async fn spawn_greeting_server() -> u16 {
        spawn_greeting_server_with_first_close(None).await
    }

    async fn park_in_provider(provider: &DeadpoolConnectionProvider) -> StatefulConnectionSession {
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut session = StatefulConnectionSession::new(guard);
        session.park();
        session
    }

    async fn park_session(
        port: u16,
        max_connections: usize,
    ) -> (DeadpoolConnectionProvider, StatefulConnectionSession) {
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(max_connections)
            .build()
            .unwrap();
        let session = park_in_provider(&provider).await;
        (provider, session)
    }

    fn session_key(session: &StatefulConnectionSession) -> SlotKey {
        match session.state {
            SessionState::Active { key, .. } | SessionState::Parked { key } => key,
            SessionState::Closed => panic!("closed session has no slot key"),
        }
    }

    #[tokio::test]
    async fn intrusive_queue_unlink_head_middle_tail_preserves_invariants() {
        let port = spawn_greeting_server().await;
        let (provider, s1) = park_session(port, 3).await;
        let mut s2 = park_in_provider(&provider).await;
        let mut s3 = park_in_provider(&provider).await;
        let registry = provider.stateful_loans();

        let k1 = session_key(&s1);
        let k2 = session_key(&s2);
        let k3 = session_key(&s3);

        registry.assert_queue_invariants();
        assert_eq!(
            registry.queued_slot_indices(),
            vec![k1.index, k2.index, k3.index]
        );

        // Unlink middle node via reclaim().
        s2.reclaim().await.unwrap();
        registry.assert_queue_invariants();
        assert_eq!(registry.queued_slot_indices(), vec![k1.index, k3.index]);

        // Re-park at tail.
        s2.park();
        registry.assert_queue_invariants();
        assert_eq!(
            registry.queued_slot_indices(),
            vec![k1.index, k3.index, k2.index]
        );

        // Unlink tail node via finish().
        s2.finish(StatefulExitDisposition::RetireClient);
        registry.assert_queue_invariants();
        assert_eq!(registry.queued_slot_indices(), vec![k1.index, k3.index]);

        // Saturate remaining pool slot so try_borrow can pop head.
        let held = provider.get_pooled_connection().await.unwrap();
        let borrowed = registry.try_borrow(&provider).unwrap();
        registry.assert_queue_invariants();
        assert_eq!(registry.queued_slot_indices(), vec![k3.index]);

        // Returning borrowed slot pushes back at tail.
        borrowed.release();
        registry.assert_queue_invariants();
        assert_eq!(registry.queued_slot_indices(), vec![k3.index, k1.index]);

        // Unlink head via reclaim().
        s3.reclaim().await.unwrap();
        registry.assert_queue_invariants();
        assert_eq!(registry.queued_slot_indices(), vec![k1.index]);

        // Unlink sole remaining node via finish().
        s1.finish(StatefulExitDisposition::RetireClient);
        registry.assert_queue_invariants();
        assert!(registry.queued_slot_indices().is_empty());

        s3.finish(StatefulExitDisposition::RetireClient);
        drop(held);
        assert_eq!(registry.queue_len(), 0);
        assert_eq!(registry.live_slot_count(), 0);
        registry.assert_queue_invariants();
    }

    #[tokio::test]
    async fn healthy_poll_parked_liveness_preserves_order_and_does_not_wake_borrowers() {
        let port = spawn_greeting_server().await;
        let (provider, mut s1) = park_session(port, 3).await;
        let mut s2 = park_in_provider(&provider).await;
        let registry = provider.stateful_loans();

        let k1 = session_key(&s1);
        let k2 = session_key(&s2);

        // Pool capacity is 3 with 2 parked slots, so wait_and_borrow sleeps.
        let flag_waker = FlagWaker::new();
        let waker = Waker::from(Arc::clone(&flag_waker));
        let mut cx = Context::from_waker(&waker);
        let mut wait_fut = Box::pin(registry.wait_and_borrow(&provider));
        assert!(matches!(wait_fut.as_mut().poll(&mut cx), Poll::Pending));
        assert!(!flag_waker.was_woken());

        assert_eq!(
            registry.poll_parked_liveness(k1, &provider, &s1.retired_notify),
            LivenessPoll::Healthy
        );
        assert!(!flag_waker.was_woken());
        registry.assert_queue_invariants();
        assert_eq!(registry.queued_slot_indices(), vec![k1.index, k2.index]);

        // Also check ParkedForOwner in-place liveness tick does not enqueue or wake borrowers.
        drop(wait_fut);
        let held = provider.get_pooled_connection().await.unwrap();
        let borrowed = registry.try_borrow(&provider).unwrap();
        drop(held);
        let retired_notify = Arc::clone(&s1.retired_notify);
        {
            let mut reclaim_fut = Box::pin(s1.reclaim());
            let mut noop_cx = Context::from_waker(Waker::noop());
            assert!(matches!(
                reclaim_fut.as_mut().poll(&mut noop_cx),
                Poll::Pending
            ));
            borrowed.release();
            assert_eq!(registry.queued_slot_indices(), vec![k2.index]);

            let flag_waker = FlagWaker::new();
            let waker = Waker::from(Arc::clone(&flag_waker));
            let mut cx = Context::from_waker(&waker);
            let mut wait_fut = Box::pin(registry.wait_and_borrow(&provider));
            assert!(matches!(wait_fut.as_mut().poll(&mut cx), Poll::Pending));
            assert!(!flag_waker.was_woken());

            assert_eq!(
                registry.poll_parked_liveness(k1, &provider, &retired_notify),
                LivenessPoll::Healthy
            );
            assert!(!flag_waker.was_woken());
            registry.assert_queue_invariants();
            assert_eq!(registry.queued_slot_indices(), vec![k2.index]);
            drop(wait_fut);
        }
        // Dropping reclaim_fut above re-enqueued s1; reclaim it cleanly before exit.
        s1.reclaim().await.unwrap();
        s1.finish(StatefulExitDisposition::RetireClient);
        s2.reclaim().await.unwrap();
        s2.finish(StatefulExitDisposition::RetireClient);
        registry.assert_queue_invariants();
    }

    #[tokio::test]
    async fn unhealthy_poll_parked_liveness_retires_dead_slot_and_notifies_owner() {
        let (close_tx, close_rx) = tokio::sync::oneshot::channel();
        let port = spawn_greeting_server_with_first_close(Some(close_rx)).await;
        let (provider, mut s1) = park_session(port, 2).await;
        let mut s2 = park_in_provider(&provider).await;
        let registry = provider.stateful_loans();

        let k1 = session_key(&s1);
        let k2 = session_key(&s2);

        let retired_notify = Arc::clone(&s1.retired_notify);
        let owner_notify = Arc::clone(&s1.owner_notify);
        let retired_notified = retired_notify.notified();
        let owner_notified = owner_notify.notified();
        tokio::pin!(retired_notified);
        tokio::pin!(owner_notified);
        retired_notified.as_mut().enable();
        owner_notified.as_mut().enable();

        close_tx.send(()).unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            match registry.poll_parked_liveness(k1, &provider, &retired_notify) {
                LivenessPoll::Retired => break,
                LivenessPoll::Healthy => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "dead backend TCP socket was not detected by poll_parked_liveness"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                LivenessPoll::WaitForNotify => {
                    panic!("parked slot should not report WaitForNotify");
                }
            }
        }

        tokio::time::timeout(std::time::Duration::from_millis(50), retired_notified)
            .await
            .expect("retired_notify must wake on unhealthy poll");
        tokio::time::timeout(std::time::Duration::from_millis(50), owner_notified)
            .await
            .expect("owner_notify must wake on unhealthy poll");

        registry.assert_queue_invariants();
        assert_eq!(registry.queued_slot_indices(), vec![k2.index]);
        assert_eq!(s1.reclaim().await.err(), Some(ReclaimError::Retired));

        s2.reclaim().await.unwrap();
        s2.finish(StatefulExitDisposition::RetireClient);
        assert_eq!(registry.queue_len(), 0);
        assert_eq!(registry.live_slot_count(), 0);
        registry.assert_queue_invariants();
    }

    #[tokio::test]
    async fn reclaim_cancellation_handles_borrowed_parked_for_owner_and_parked_lendable() {
        let port = spawn_greeting_server().await;
        let article_req = RequestContext::parse(b"ARTICLE <a@b>\r\n").unwrap();

        // 1. Cancellation while Borrowed resets OwnerWaitState::Idle and re-enqueues on return.
        {
            let (provider, mut session) = park_session(port, 1).await;
            let registry = provider.stateful_loans();
            let borrowed = provider
                .checkout_connection_guard_for_request(&article_req)
                .await
                .unwrap();
            {
                let mut reclaim_fut = Box::pin(session.reclaim());
                let mut cx = Context::from_waker(Waker::noop());
                assert!(matches!(reclaim_fut.as_mut().poll(&mut cx), Poll::Pending));
                drop(reclaim_fut);
            }
            borrowed.release();
            assert_eq!(registry.queue_len(), 1);
            registry.assert_queue_invariants();

            // 2. Cancellation while ParkedForOwner re-enqueues and wakes a pinned borrower.
            let borrowed = provider
                .checkout_connection_guard_for_request(&article_req)
                .await
                .unwrap();
            let mut reclaim_fut = Box::pin(session.reclaim());
            let mut noop_cx = Context::from_waker(Waker::noop());
            assert!(matches!(
                reclaim_fut.as_mut().poll(&mut noop_cx),
                Poll::Pending
            ));
            borrowed.release();
            assert_eq!(registry.queue_len(), 0);
            registry.assert_queue_invariants();

            let flag_waker = FlagWaker::new();
            let waker = Waker::from(Arc::clone(&flag_waker));
            let mut cx = Context::from_waker(&waker);
            let mut wait_fut = Box::pin(registry.wait_and_borrow(&provider));
            assert!(matches!(wait_fut.as_mut().poll(&mut cx), Poll::Pending));
            assert!(!flag_waker.was_woken());

            drop(reclaim_fut);
            assert!(flag_waker.was_woken());
            assert_eq!(registry.queue_len(), 1);
            registry.assert_queue_invariants();

            let Poll::Ready(borrowed2) = wait_fut.as_mut().poll(&mut cx) else {
                panic!("borrower must borrow re-enqueued slot after ParkedForOwner cancel");
            };
            borrowed2.release();
            session.reclaim().await.unwrap();
            session.finish(StatefulExitDisposition::RetireClient);
            assert_eq!(registry.queue_len(), 0);
            assert_eq!(registry.live_slot_count(), 0);
        }

        // 3. Cancellation while already ParkedLendable does not spuriously wake borrowers.
        {
            let (provider, mut session) = park_session(port, 2).await;
            let registry = provider.stateful_loans();
            let key = session_key(&session);
            let idle = provider.get_pooled_connection().await.unwrap();
            drop(idle);
            assert!(!provider.can_borrow_parked_stateful());

            let flag_waker = FlagWaker::new();
            let waker = Waker::from(Arc::clone(&flag_waker));
            let mut cx = Context::from_waker(&waker);
            let mut wait_fut = Box::pin(registry.wait_and_borrow(&provider));
            assert!(matches!(wait_fut.as_mut().poll(&mut cx), Poll::Pending));
            assert!(!flag_waker.was_woken());

            registry.cancel_reclaim(key);
            assert!(!flag_waker.was_woken());
            assert_eq!(registry.queue_len(), 1);
            registry.assert_queue_invariants();

            drop(wait_fut);
            session.reclaim().await.unwrap();
            session.finish(StatefulExitDisposition::RetireClient);
            assert_eq!(registry.queue_len(), 0);
            assert_eq!(registry.live_slot_count(), 0);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn return_borrowed_vs_release_on_owner_exit_leaves_queue_empty() {
        let port = spawn_greeting_server().await;
        let article_req = RequestContext::parse(b"ARTICLE <a@b>\r\n").unwrap();

        // Deterministic ordering: owner exits while borrowed, then borrower returns.
        {
            let (provider, session) = park_session(port, 1).await;
            let borrowed = provider
                .checkout_connection_guard_for_request(&article_req)
                .await
                .unwrap();
            session.finish(StatefulExitDisposition::RetireClient);
            assert_eq!(provider.stateful_loans().queue_len(), 0);
            assert_eq!(provider.stateful_loans().live_slot_count(), 1);
            provider.stateful_loans().assert_queue_invariants();

            borrowed.release();
            assert_eq!(provider.stateful_loans().queue_len(), 0);
            assert_eq!(provider.stateful_loans().live_slot_count(), 0);
            provider.stateful_loans().assert_queue_invariants();
        }

        // Concurrent ordering race between return_borrowed and release_on_owner_exit.
        for _ in 0..32 {
            let (provider, session) = park_session(port, 1).await;
            let borrowed = provider
                .checkout_connection_guard_for_request(&article_req)
                .await
                .unwrap();
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let b1 = Arc::clone(&barrier);
            let b2 = Arc::clone(&barrier);

            let owner_task = tokio::spawn(async move {
                b1.wait().await;
                session.finish(StatefulExitDisposition::RetireClient);
            });
            let borrower_task = tokio::spawn(async move {
                b2.wait().await;
                borrowed.release();
            });

            let (r1, r2) = tokio::join!(owner_task, borrower_task);
            r1.unwrap();
            r2.unwrap();
            assert_eq!(provider.stateful_loans().queue_len(), 0);
            assert_eq!(provider.stateful_loans().live_slot_count(), 0);
            provider.stateful_loans().assert_queue_invariants();
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

        #[test]
        fn prop_stateful_loan_registry_preserves_queue_and_slot_invariants(
            slot_count in 1usize..=4usize,
            ops in proptest::collection::vec((0u8..7u8, 0usize..8usize), 1..=40),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let port = spawn_greeting_server().await;
                let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
                    .max_connections(slot_count)
                    .build()
                    .unwrap();
                let registry = provider.stateful_loans();
                let article_req = RequestContext::parse(b"ARTICLE <prop@example>\r\n").unwrap();

                #[derive(Clone, Copy, PartialEq, Eq)]
                enum OwnerModel {
                    Active,
                    Parked,
                    Borrowed { retired: bool },
                    Closed,
                }

                let mut sessions: Vec<Option<StatefulConnectionSession>> = Vec::with_capacity(slot_count);
                let mut models = vec![OwnerModel::Parked; slot_count];
                for _ in 0..slot_count {
                    sessions.push(Some(park_in_provider(&provider).await));
                }
                let mut parked_fifo: std::collections::VecDeque<usize> = (0..slot_count).collect();
                let mut borrowed: Vec<(usize, super::IdleConnection)> = Vec::new();

                let assert_model_matches = |models: &[OwnerModel],
                                            parked_fifo: &std::collections::VecDeque<usize>| {
                    let expected_queue = parked_fifo.len();
                    let expected_live = models
                        .iter()
                        .filter(|m| !matches!(m, OwnerModel::Closed))
                        .count();
                    assert_eq!(registry.queue_len(), expected_queue);
                    assert_eq!(registry.live_slot_count(), expected_live);
                    registry.assert_queue_invariants();
                };
                assert_model_matches(&models, &parked_fifo);

                for (op, target) in ops {
                    match op {
                        // Borrow the front parked slot when the pool is full, or verify
                        // regular pool checkout is preferred whenever a pool slot is free.
                        0 => {
                            if provider.can_borrow_parked_stateful() {
                                if let Some(owner_idx) = parked_fifo.pop_front() {
                                    let guard = provider
                                        .checkout_connection_guard_for_request(&article_req)
                                        .await
                                        .expect("parked slot must be borrowable when pool is full");
                                    assert!(guard.is_borrowed_stateful());
                                    models[owner_idx] = OwnerModel::Borrowed { retired: false };
                                    borrowed.push((owner_idx, guard));
                                }
                            } else {
                                let guard = provider
                                    .checkout_connection_guard_for_request(&article_req)
                                    .await
                                    .expect("free pool slot must satisfy checkout directly");
                                assert!(
                                    !guard.is_borrowed_stateful(),
                                    "must not borrow parked stateful slot while pool has capacity"
                                );
                                guard.release();
                            }
                        }
                        // Return a borrowed guard cleanly -> owner slot returns to parked queue.
                        1 => {
                            if !borrowed.is_empty() {
                                let idx = target % borrowed.len();
                                let (owner_idx, guard) = borrowed.remove(idx);
                                guard.release();
                                match models[owner_idx] {
                                    OwnerModel::Borrowed { retired: false } => {
                                        models[owner_idx] = OwnerModel::Parked;
                                        parked_fifo.push_back(owner_idx);
                                    }
                                    OwnerModel::Closed => {}
                                    _ => unreachable!("invalid borrowed owner state"),
                                }
                            }
                        }
                        // Return a borrowed guard dirty (drop without release) -> retires owner slot.
                        2 => {
                            if !borrowed.is_empty() {
                                let idx = target % borrowed.len();
                                let (owner_idx, guard) = borrowed.remove(idx);
                                drop(guard);
                                match models[owner_idx] {
                                    OwnerModel::Borrowed { .. } => {
                                        models[owner_idx] = OwnerModel::Borrowed { retired: true };
                                    }
                                    OwnerModel::Closed => {}
                                    _ => unreachable!("invalid borrowed owner state"),
                                }
                            }
                        }
                        // Owner reclaims a parked or retired slot.
                        3 => {
                            let owner_idx = target % slot_count;
                            match models[owner_idx] {
                                OwnerModel::Parked => {
                                    parked_fifo.retain(|&i| i != owner_idx);
                                    let session = sessions[owner_idx].as_mut().unwrap();
                                    session.reclaim().await.expect("unretired parked slot must reclaim");
                                    models[owner_idx] = OwnerModel::Active;
                                }
                                OwnerModel::Borrowed { retired: true } => {
                                    let session = sessions[owner_idx].as_mut().unwrap();
                                    assert_eq!(
                                        session.reclaim().await.err(),
                                        Some(ReclaimError::Retired)
                                    );
                                    sessions[owner_idx] = None;
                                    models[owner_idx] = OwnerModel::Closed;
                                }
                                _ => {}
                            }
                        }
                        // Active owner parks again.
                        4 => {
                            let owner_idx = target % slot_count;
                            if models[owner_idx] == OwnerModel::Active {
                                sessions[owner_idx].as_mut().unwrap().park();
                                models[owner_idx] = OwnerModel::Parked;
                                parked_fifo.push_back(owner_idx);
                            }
                        }
                        // Finish an unborrowed owner (client or backend retirement).
                        5 | 6 => {
                            let owner_idx = target % slot_count;
                            match models[owner_idx] {
                                OwnerModel::Active | OwnerModel::Parked => {
                                    parked_fifo.retain(|&i| i != owner_idx);
                                    let session = sessions[owner_idx].take().unwrap();
                                    let disp = if op == 5 {
                                        StatefulExitDisposition::RetireClient
                                    } else {
                                        StatefulExitDisposition::RetireBackend
                                    };
                                    session.finish(disp);
                                    models[owner_idx] = OwnerModel::Closed;
                                }
                                _ => {}
                            }
                        }
                        _ => unreachable!(),
                    }

                    let expected_registry_live = models
                        .iter()
                        .filter(|m| !matches!(m, OwnerModel::Closed))
                        .count();
                    assert_eq!(registry.queue_len(), parked_fifo.len());
                    assert_eq!(registry.live_slot_count(), expected_registry_live);
                    registry.assert_queue_invariants();
                }

                // Tear down all remaining borrows and sessions; registry must drain to zero.
                for (owner_idx, guard) in borrowed.drain(..) {
                    guard.release();
                    if matches!(models[owner_idx], OwnerModel::Borrowed { retired: false }) {
                        models[owner_idx] = OwnerModel::Parked;
                    }
                }
                for (owner_idx, slot) in sessions.into_iter().enumerate() {
                    if let Some(session) = slot {
                        session.finish(StatefulExitDisposition::RetireClient);
                        models[owner_idx] = OwnerModel::Closed;
                    }
                }
                assert_eq!(registry.queue_len(), 0);
                assert_eq!(registry.live_slot_count(), 0);
                registry.assert_queue_invariants();
            });
        }
    }

    #[tokio::test]
    async fn dropping_stateful_session_retires_without_cooldown() {
        let port = spawn_greeting_server_with_first_close(None).await;
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(2)
            .build()
            .unwrap();
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let session = StatefulConnectionSession::new(guard);
        drop(session);

        assert_eq!(
            provider.status_counts().max_size,
            provider.max_size(),
            "dropping StatefulConnectionSession must not shrink pool max_size with cooldown"
        );
    }
}
