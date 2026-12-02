//! Idle stateful socket lending and owner reclaim coordination.
//!
//! When a stateful 1:1 session is idle with no pending replies or buffered
//! bytes, its backend socket can be parked in [`StatefulLoanRegistry`] so
//! cursor-preserving pooled requests may borrow it at pool saturation.

use std::collections::VecDeque;
use std::sync::Arc;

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

#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // Avoid boxing PooledConnection on the hot park/borrow path.
enum SlotPhase {
    Active,
    Parked(PooledConnection),
    Borrowed { owner_waiting: bool },
    CheckingLiveness { owner_waiting: bool },
    OwnerExitedWhileBorrowed,
    Retired,
}

#[derive(Debug)]
struct SlotEntry {
    phase: SlotPhase,
    in_queue: bool,
    owner_notify: Arc<Notify>,
    retired_notify: Arc<Notify>,
}

#[derive(Debug, Default)]
struct SlotRecord {
    generation: u64,
    entry: Option<SlotEntry>,
}

#[derive(Debug, Default)]
struct RegistryInner {
    slots: Vec<SlotRecord>,
    free_ids: Vec<usize>,
    queue: VecDeque<usize>,
}

impl RegistryInner {
    fn allocate_active(&mut self) -> (SlotKey, Arc<Notify>, Arc<Notify>) {
        let owner_notify = Arc::new(Notify::new());
        let retired_notify = Arc::new(Notify::new());
        let entry = SlotEntry {
            phase: SlotPhase::Active,
            in_queue: false,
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

    fn push_to_queue(&mut self, index: usize) {
        if let Some(entry) = self
            .slots
            .get_mut(index)
            .and_then(|record| record.entry.as_mut())
            && !entry.in_queue
        {
            entry.in_queue = true;
            self.queue.push_back(index);
        }
    }

    fn remove_from_queue(&mut self, index: usize) {
        if let Some(entry) = self
            .slots
            .get_mut(index)
            .and_then(|record| record.entry.as_mut())
            && entry.in_queue
        {
            entry.in_queue = false;
            self.queue.retain(|&queued| queued != index);
        }
    }

    fn free_slot(&mut self, key: SlotKey) -> Option<SlotEntry> {
        let record = self.slots.get_mut(key.index)?;
        if record.generation != key.generation {
            return None;
        }
        let mut entry = record.entry.take()?;
        if entry.in_queue {
            entry.in_queue = false;
            self.queue.retain(|&queued| queued != key.index);
        }
        record.generation = record.generation.wrapping_add(1);
        self.free_ids.push(key.index);
        Some(entry)
    }

    fn pop_parked_for_borrow(&mut self) -> Option<(SlotKey, PooledConnection)> {
        while let Some(index) = self.queue.pop_front() {
            let Some(record) = self.slots.get_mut(index) else {
                continue;
            };
            let Some(entry) = record.entry.as_mut() else {
                continue;
            };
            entry.in_queue = false;
            let SlotPhase::Parked(_) = entry.phase else {
                continue;
            };
            let old = std::mem::replace(
                &mut entry.phase,
                SlotPhase::Borrowed {
                    owner_waiting: false,
                },
            );
            let SlotPhase::Parked(conn) = old else {
                unreachable!("matched Parked phase above");
            };
            return Some((
                SlotKey {
                    index,
                    generation: record.generation,
                },
                conn,
            ));
        }
        None
    }

    fn take_parked(&mut self, key: SlotKey, next_phase: SlotPhase) -> Option<PooledConnection> {
        let (phase_is_parked, in_queue) = {
            let entry = self.slot_mut(key)?;
            (matches_parked(&entry.phase), entry.in_queue)
        };
        if !phase_is_parked {
            return None;
        }
        if in_queue {
            self.remove_from_queue(key.index);
        }
        let entry = self.slot_mut(key)?;
        let old = std::mem::replace(&mut entry.phase, next_phase);
        let SlotPhase::Parked(conn) = old else {
            unreachable!("checked Parked phase above");
        };
        Some(conn)
    }
}

const fn matches_parked(phase: &SlotPhase) -> bool {
    match phase {
        SlotPhase::Parked(_) => true,
        SlotPhase::Active
        | SlotPhase::Borrowed { .. }
        | SlotPhase::CheckingLiveness { .. }
        | SlotPhase::OwnerExitedWhileBorrowed
        | SlotPhase::Retired => false,
    }
}

/// RAII handle carried inside `ConnectionOrigin::BorrowedStateful` for an active loan.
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
            let _ = self.provider.stateful_loans().retire_borrowed(key);
        }
    }

    fn retire_during_borrow_check(mut self, conn: PooledConnection) {
        let key = self
            .key
            .take()
            .expect("borrowed stateful guard already consumed");
        self.provider
            .stateful_loans()
            .retire_during_borrow_check(&self.provider, key, conn);
    }
}

impl Drop for BorrowedStatefulGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let _ = self.provider.stateful_loans().retire_borrowed(key);
        }
    }
}

/// Queue and wakeup registry of parked idle stateful sockets.
#[derive(Debug, Default)]
pub(crate) struct StatefulLoanRegistry {
    inner: std::sync::Mutex<RegistryInner>,
    borrower_notify: Notify,
}

impl StatefulLoanRegistry {
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn allocate_active(&self) -> (SlotKey, Arc<Notify>, Arc<Notify>) {
        self.lock_inner().allocate_active()
    }

    fn park(&self, key: SlotKey, conn: PooledConnection) {
        {
            let mut inner = self.lock_inner();
            let entry = inner
                .slot_mut(key)
                .expect("parking stateful session must hold a live slot");
            assert!(
                !entry.in_queue,
                "active stateful slot must not already be queued"
            );
            assert!(
                match entry.phase {
                    SlotPhase::Active => true,
                    SlotPhase::Parked(_)
                    | SlotPhase::Borrowed { .. }
                    | SlotPhase::CheckingLiveness { .. }
                    | SlotPhase::OwnerExitedWhileBorrowed
                    | SlotPhase::Retired => false,
                },
                "active stateful slot must not hold a parked or borrowed socket"
            );
            entry.phase = SlotPhase::Parked(conn);
            inner.push_to_queue(key.index);
        }
        self.borrower_notify.notify_waiters();
    }

    pub(super) fn notify_waiters(&self) {
        self.borrower_notify.notify_waiters();
    }

    pub(super) fn try_borrow(
        &self,
        provider: &DeadpoolConnectionProvider,
    ) -> Option<IdleConnection> {
        loop {
            if !provider.can_borrow_parked_stateful() {
                return None;
            }
            let (key, mut conn) = self.lock_inner().pop_parked_for_borrow()?;
            let borrowed_guard = BorrowedStatefulGuard {
                provider: provider.clone(),
                key: Some(key),
            };
            match check_tcp_alive(&mut conn) {
                Ok(()) => {
                    return Some(IdleConnection::new_borrowed_stateful(
                        conn,
                        provider.clone(),
                        borrowed_guard,
                    ));
                }
                Err(err) => {
                    debug!(
                        pool = %provider.name(),
                        error = %err,
                        "Parked stateful connection failed pre-borrow liveness check; retiring"
                    );
                    borrowed_guard.retire_during_borrow_check(conn);
                }
            }
        }
    }

    pub(super) async fn wait_and_borrow(
        &self,
        provider: &DeadpoolConnectionProvider,
    ) -> IdleConnection {
        loop {
            let notified = self.borrower_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if let Some(conn) = self.try_borrow(provider) {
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
            OwnerExited(PooledConnection),
        }

        let outcome = {
            let mut inner = self.lock_inner();
            match inner.slot_mut(key) {
                None => ReturnOutcome::OwnerExited(conn),
                Some(entry) => match entry.phase {
                    SlotPhase::Borrowed {
                        owner_waiting: true,
                    } => {
                        entry.phase = SlotPhase::Parked(conn);
                        ReturnOutcome::ReturnedToOwner {
                            owner_notify: Arc::clone(&entry.owner_notify),
                            retired_notify: Arc::clone(&entry.retired_notify),
                        }
                    }
                    SlotPhase::Borrowed {
                        owner_waiting: false,
                    } => {
                        entry.phase = SlotPhase::Parked(conn);
                        let retired_notify = Arc::clone(&entry.retired_notify);
                        inner.push_to_queue(key.index);
                        ReturnOutcome::ReEnqueued { retired_notify }
                    }
                    SlotPhase::OwnerExitedWhileBorrowed => {
                        inner.free_slot(key);
                        ReturnOutcome::OwnerExited(conn)
                    }
                    SlotPhase::Active
                    | SlotPhase::Parked(_)
                    | SlotPhase::CheckingLiveness { .. }
                    | SlotPhase::Retired => {
                        unreachable!("return_borrowed called on non-borrowed stateful slot")
                    }
                },
            }
        };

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
                self.borrower_notify.notify_waiters();
            }
            ReturnOutcome::OwnerExited(conn) => {
                provider.remove_without_cooldown(conn);
            }
        }
    }

    fn retire_borrowed(&self, key: SlotKey) -> BorrowRetireDisposition {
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

        let action = {
            let mut inner = self.lock_inner();
            match inner.slot_mut(key) {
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
                    SlotPhase::Borrowed { .. } => {
                        let owner_notify = Arc::clone(&entry.owner_notify);
                        let retired_notify = Arc::clone(&entry.retired_notify);
                        entry.phase = SlotPhase::Retired;
                        RetireAction::OwnerAlive {
                            owner_notify,
                            retired_notify,
                        }
                    }
                    SlotPhase::Active
                    | SlotPhase::Parked(_)
                    | SlotPhase::CheckingLiveness { .. }
                    | SlotPhase::Retired => RetireAction::AlreadyGone,
                },
            }
        };

        match action {
            RetireAction::OwnerExited { retired_notify } => {
                retired_notify.notify_waiters();
                BorrowRetireDisposition::OwnerExited
            }
            RetireAction::OwnerAlive {
                owner_notify,
                retired_notify,
            } => {
                owner_notify.notify_one();
                retired_notify.notify_waiters();
                BorrowRetireDisposition::OwnerAlive
            }
            RetireAction::AlreadyGone => BorrowRetireDisposition::OwnerExited,
        }
    }

    fn retire_during_borrow_check(
        &self,
        provider: &DeadpoolConnectionProvider,
        key: SlotKey,
        conn: PooledConnection,
    ) {
        match self.retire_borrowed(key) {
            BorrowRetireDisposition::OwnerExited => provider.remove_without_cooldown(conn),
            BorrowRetireDisposition::OwnerAlive => provider.remove_with_cooldown(conn),
        }
    }

    fn finish_liveness_check(
        &self,
        key: SlotKey,
        provider: &DeadpoolConnectionProvider,
        conn: PooledConnection,
        liveness_result: deadpool::managed::RecycleResult<crate::connection_error::ConnectionError>,
        retired_notify: &Arc<Notify>,
    ) -> LivenessLoop {
        enum PostCheck {
            ContinueSleep {
                owner_notify: Option<Arc<Notify>>,
                notify_borrowers: bool,
            },
            RetireWithCooldown {
                conn: PooledConnection,
                owner_notify: Option<Arc<Notify>>,
            },
            RetireWithoutCooldown {
                conn: PooledConnection,
                notify_retired: bool,
            },
        }

        let post = {
            let mut inner = self.lock_inner();
            match liveness_result {
                Ok(()) => match inner.slot_mut(key) {
                    None => PostCheck::RetireWithoutCooldown {
                        conn,
                        notify_retired: false,
                    },
                    Some(entry) => match entry.phase {
                        SlotPhase::CheckingLiveness { owner_waiting } => {
                            entry.phase = SlotPhase::Parked(conn);
                            if owner_waiting {
                                PostCheck::ContinueSleep {
                                    owner_notify: Some(Arc::clone(&entry.owner_notify)),
                                    notify_borrowers: false,
                                }
                            } else {
                                inner.push_to_queue(key.index);
                                PostCheck::ContinueSleep {
                                    owner_notify: None,
                                    notify_borrowers: true,
                                }
                            }
                        }
                        SlotPhase::OwnerExitedWhileBorrowed => {
                            inner.free_slot(key);
                            PostCheck::RetireWithoutCooldown {
                                conn,
                                notify_retired: false,
                            }
                        }
                        SlotPhase::Active
                        | SlotPhase::Parked(_)
                        | SlotPhase::Borrowed { .. }
                        | SlotPhase::Retired => {
                            unreachable!("CheckingLiveness exclusively owns conn")
                        }
                    },
                },
                Err(err) => {
                    debug!(
                        pool = %provider.name(),
                        error = %err,
                        "Parked stateful connection failed idle liveness check; retiring"
                    );
                    match inner.slot_mut(key) {
                        None => PostCheck::RetireWithoutCooldown {
                            conn,
                            notify_retired: false,
                        },
                        Some(entry) => match entry.phase {
                            SlotPhase::CheckingLiveness { .. } => {
                                let owner_notify = Arc::clone(&entry.owner_notify);
                                entry.phase = SlotPhase::Retired;
                                PostCheck::RetireWithCooldown {
                                    conn,
                                    owner_notify: Some(owner_notify),
                                }
                            }
                            SlotPhase::OwnerExitedWhileBorrowed => {
                                inner.free_slot(key);
                                PostCheck::RetireWithoutCooldown {
                                    conn,
                                    notify_retired: true,
                                }
                            }
                            SlotPhase::Active
                            | SlotPhase::Parked(_)
                            | SlotPhase::Borrowed { .. }
                            | SlotPhase::Retired => {
                                unreachable!("CheckingLiveness exclusively owns conn")
                            }
                        },
                    }
                }
            }
        };

        match post {
            PostCheck::ContinueSleep {
                owner_notify,
                notify_borrowers,
            } => {
                if let Some(owner_notify) = owner_notify {
                    owner_notify.notify_one();
                }
                if notify_borrowers {
                    self.borrower_notify.notify_waiters();
                }
                LivenessLoop::Continue
            }
            PostCheck::RetireWithCooldown { conn, owner_notify } => {
                if let Some(owner_notify) = owner_notify {
                    owner_notify.notify_one();
                }
                retired_notify.notify_waiters();
                provider.remove_with_cooldown(conn);
                LivenessLoop::Stop
            }
            PostCheck::RetireWithoutCooldown {
                conn,
                notify_retired,
            } => {
                if notify_retired {
                    retired_notify.notify_waiters();
                }
                provider.remove_without_cooldown(conn);
                LivenessLoop::Stop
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

            #[allow(clippy::large_enum_variant)]
            enum RetirementStep {
                Return,
                CheckLiveness(PooledConnection),
                Wait,
            }

            let step = {
                let mut inner = self.lock_inner();
                match inner.slot_mut(key) {
                    None => RetirementStep::Return,
                    Some(entry) => match entry.phase {
                        SlotPhase::Retired | SlotPhase::OwnerExitedWhileBorrowed => {
                            RetirementStep::Return
                        }
                        SlotPhase::Parked(_) => {
                            let conn = inner
                                .take_parked(
                                    key,
                                    SlotPhase::CheckingLiveness {
                                        owner_waiting: false,
                                    },
                                )
                                .expect("matched Parked phase");
                            RetirementStep::CheckLiveness(conn)
                        }
                        SlotPhase::Active
                        | SlotPhase::Borrowed { .. }
                        | SlotPhase::CheckingLiveness { .. } => RetirementStep::Wait,
                    },
                }
            };

            match step {
                RetirementStep::Return => return,
                RetirementStep::Wait => notified.await,
                RetirementStep::CheckLiveness(mut conn) => {
                    let check_result = check_tcp_alive(&mut conn);
                    match self.finish_liveness_check(
                        key,
                        provider,
                        conn,
                        check_result,
                        retired_notify,
                    ) {
                        LivenessLoop::Continue => {}
                        LivenessLoop::Stop => return,
                    }
                    tokio::select! {
                        () = &mut notified => {}
                        () = tokio::time::sleep(IDLE_LIVENESS_POLL_INTERVAL) => {}
                    }
                }
            }
        }
    }

    fn cancel_reclaim(&self, key: SlotKey) {
        let should_notify_borrowers = {
            let mut inner = self.lock_inner();
            let Some(entry) = inner.slot_mut(key) else {
                return;
            };
            match &mut entry.phase {
                SlotPhase::Borrowed { owner_waiting }
                | SlotPhase::CheckingLiveness { owner_waiting } => {
                    *owner_waiting = false;
                    false
                }
                SlotPhase::Parked(_) => {
                    inner.push_to_queue(key.index);
                    true
                }
                SlotPhase::Active | SlotPhase::OwnerExitedWhileBorrowed | SlotPhase::Retired => {
                    false
                }
            }
        };

        if should_notify_borrowers {
            self.borrower_notify.notify_waiters();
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
            key: SlotKey,
            active: bool,
        }

        impl Drop for ReclaimCancelGuard<'_> {
            fn drop(&mut self) {
                if self.active {
                    self.registry.cancel_reclaim(self.key);
                }
            }
        }

        let mut cancel_guard = ReclaimCancelGuard {
            registry: self,
            key,
            active: true,
        };

        loop {
            let notified = owner_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            #[allow(clippy::large_enum_variant)]
            enum ReclaimStep {
                Take(PooledConnection),
                Wait,
                Retired,
            }

            let step = {
                let mut inner = self.lock_inner();
                match inner.slot_mut(key) {
                    None => ReclaimStep::Retired,
                    Some(entry) => match &mut entry.phase {
                        SlotPhase::Parked(_) => {
                            let conn = inner
                                .take_parked(key, SlotPhase::Active)
                                .expect("matched Parked phase");
                            ReclaimStep::Take(conn)
                        }
                        SlotPhase::Retired => {
                            inner.free_slot(key);
                            ReclaimStep::Retired
                        }
                        SlotPhase::Borrowed { owner_waiting }
                        | SlotPhase::CheckingLiveness { owner_waiting } => {
                            *owner_waiting = true;
                            ReclaimStep::Wait
                        }
                        SlotPhase::Active | SlotPhase::OwnerExitedWhileBorrowed => {
                            unreachable!("reclaim called on non-parked stateful slot")
                        }
                    },
                }
            };

            match step {
                ReclaimStep::Take(mut conn) => {
                    cancel_guard.active = false;
                    match check_tcp_alive(&mut conn) {
                        Ok(()) => return Ok(conn),
                        Err(err) => {
                            debug!(
                                pool = %provider.name(),
                                error = %err,
                                "Parked stateful connection failed reclaim liveness check; retiring"
                            );
                            let retired_notify = self
                                .lock_inner()
                                .free_slot(key)
                                .map(|entry| entry.retired_notify);
                            if let Some(retired_notify) = retired_notify {
                                retired_notify.notify_waiters();
                            }
                            provider.remove_with_cooldown(conn);
                            return Err(ReclaimError::Retired);
                        }
                    }
                }
                ReclaimStep::Retired => {
                    cancel_guard.active = false;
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
        let parked_conn = {
            let mut inner = self.lock_inner();
            let Some(entry) = inner.slot_mut(key) else {
                return;
            };
            match entry.phase {
                SlotPhase::Borrowed { .. } | SlotPhase::CheckingLiveness { .. } => {
                    entry.phase = SlotPhase::OwnerExitedWhileBorrowed;
                    None
                }
                SlotPhase::Active | SlotPhase::Parked(_) | SlotPhase::Retired => {
                    let entry = inner
                        .free_slot(key)
                        .expect("slot_mut just matched live slot");
                    match entry.phase {
                        SlotPhase::Parked(conn) => Some(conn),
                        SlotPhase::Active
                        | SlotPhase::Retired
                        | SlotPhase::Borrowed { .. }
                        | SlotPhase::CheckingLiveness { .. }
                        | SlotPhase::OwnerExitedWhileBorrowed => None,
                    }
                }
                SlotPhase::OwnerExitedWhileBorrowed => None,
            }
        };

        if let Some(conn) = parked_conn {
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
    #[cfg(test)]
    pub(super) fn queue_len(&self) -> usize {
        self.lock_inner().queue.len()
    }

    #[cfg(test)]
    pub(super) fn live_slot_count(&self) -> usize {
        self.lock_inner()
            .slots
            .iter()
            .filter(|record| record.entry.is_some())
            .count()
    }
}

enum BorrowRetireDisposition {
    OwnerExited,
    OwnerAlive,
}

enum LivenessLoop {
    Continue,
    Stop,
}

/// Stateful session owner handle for a dedicated backend connection that can
/// be lent to cursor-preserving pooled requests while idle.
pub(crate) struct StatefulConnectionSession {
    conn: Option<ConnectionGuard>,
    provider: DeadpoolConnectionProvider,
    key: Option<SlotKey>,
    owner_notify: Arc<Notify>,
    retired_notify: Arc<Notify>,
    finished: bool,
}

impl StatefulConnectionSession {
    pub(crate) fn new(conn: ConnectionGuard) -> Self {
        let provider = conn.provider().clone();
        let (key, owner_notify, retired_notify) = provider.stateful_loans().allocate_active();
        Self {
            conn: Some(conn),
            provider,
            key: Some(key),
            owner_notify,
            retired_notify,
            finished: false,
        }
    }

    pub(crate) fn stream_mut(&mut self) -> &mut crate::stream::ConnectionStream {
        self.conn
            .as_mut()
            .expect("stateful session must hold active connection when accessing stream")
            .stream_mut()
    }

    pub(crate) fn can_park(&self) -> bool {
        self.conn
            .as_ref()
            .is_some_and(|conn| conn.pending_bytes_len() == 0)
    }

    pub(crate) fn park(&mut self) {
        let mut conn = self
            .conn
            .take()
            .expect("stateful session must hold active connection before parking");
        conn.mark_response_complete_if_in_flight();
        let pooled = conn.into_parked_stateful_connection();
        let key = self
            .key
            .expect("stateful session must hold slot key before parking");
        self.provider.stateful_loans().park(key, pooled);
    }

    pub(crate) fn wait_for_retirement(
        &self,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let provider = self.provider.clone();
        let key = self.key;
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
        let Some(key) = self.key else {
            return Err(ReclaimError::Retired);
        };
        match self
            .provider
            .stateful_loans()
            .reclaim(key, &self.provider, &self.owner_notify)
            .await
        {
            Ok(pooled) => {
                self.conn = Some(ConnectionGuard::from_reclaimed_stateful(
                    pooled,
                    self.provider.clone(),
                ));
                Ok(())
            }
            Err(ReclaimError::Retired) => {
                self.key = None;
                Err(ReclaimError::Retired)
            }
        }
    }

    pub(crate) fn finish(mut self, disposition: StatefulExitDisposition) {
        self.finished = true;
        self.exit(disposition);
    }

    fn exit(&mut self, disposition: StatefulExitDisposition) {
        let key = self.key.take();
        if let Some(conn) = self.conn.take() {
            if let Some(key) = key {
                self.provider.stateful_loans().release_on_owner_exit(
                    key,
                    &self.provider,
                    disposition,
                );
            }
            match disposition {
                StatefulExitDisposition::RetireClient => conn.fail_client(),
                StatefulExitDisposition::RetireBackend => conn.fail_backend(),
            }
        } else if let Some(key) = key {
            self.provider
                .stateful_loans()
                .release_on_owner_exit(key, &self.provider, disposition);
        }
    }
}

impl Drop for StatefulConnectionSession {
    fn drop(&mut self) {
        if !self.finished {
            self.exit(StatefulExitDisposition::RetireBackend);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::RequestContext;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    async fn spawn_greeting_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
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

    async fn park_session(
        port: u16,
        max_connections: usize,
    ) -> (DeadpoolConnectionProvider, StatefulConnectionSession) {
        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(max_connections)
            .build()
            .unwrap();
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut session = StatefulConnectionSession::new(guard);
        session.park();
        (provider, session)
    }

    #[tokio::test]
    async fn try_borrow_concurrency_with_liveness_check_does_not_strand_parked_slot() {
        let port = spawn_greeting_server().await;
        let (provider, mut session) = park_session(port, 1).await;
        let registry = provider.stateful_loans();
        let key = session.key.expect("parked session must hold key");

        assert_eq!(registry.queue_len(), 1);
        assert_eq!(registry.live_slot_count(), 1);

        // Simulate wait_for_retirement removing the parked slot for check_tcp_alive.
        let mut conn = registry
            .lock_inner()
            .take_parked(
                key,
                SlotPhase::CheckingLiveness {
                    owner_waiting: false,
                },
            )
            .expect("parked slot must enter CheckingLiveness");
        assert_eq!(registry.queue_len(), 0);

        // Racing try_borrow must not corrupt or discard the live slot.
        assert!(registry.try_borrow(&provider).is_none());

        let provider_clone = provider.clone();
        let waiter = tokio::spawn(async move {
            provider_clone
                .stateful_loans()
                .wait_and_borrow(&provider_clone)
                .await
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        let liveness_ok = check_tcp_alive(&mut conn);
        assert!(liveness_ok.is_ok());
        assert!(matches!(
            registry.finish_liveness_check(
                key,
                &provider,
                conn,
                liveness_ok,
                &session.retired_notify,
            ),
            LivenessLoop::Continue
        ));

        let borrowed = tokio::time::timeout(std::time::Duration::from_millis(200), waiter)
            .await
            .expect("waiting borrower must wake after liveness check restores parked slot")
            .unwrap();
        assert_eq!(registry.queue_len(), 0);
        borrowed.release();
        assert_eq!(registry.queue_len(), 1);

        // Now race reclaim() with CheckingLiveness: socket must go directly to owner without enqueuing.
        let mut conn = registry
            .lock_inner()
            .take_parked(
                key,
                SlotPhase::CheckingLiveness {
                    owner_waiting: false,
                },
            )
            .expect("parked slot must enter CheckingLiveness");
        let reclaim_task = tokio::spawn({
            let provider = provider.clone();
            let owner_notify = Arc::clone(&session.owner_notify);
            async move {
                provider
                    .stateful_loans()
                    .reclaim(key, &provider, &owner_notify)
                    .await
            }
        });
        tokio::task::yield_now().await;

        let liveness_ok = check_tcp_alive(&mut conn);
        assert!(liveness_ok.is_ok());
        let _ = registry.finish_liveness_check(
            key,
            &provider,
            conn,
            liveness_ok,
            &session.retired_notify,
        );

        let reclaimed = tokio::time::timeout(std::time::Duration::from_millis(200), reclaim_task)
            .await
            .expect("reclaim must wake when CheckingLiveness restores parked slot")
            .unwrap()
            .expect("reclaim must succeed");
        assert_eq!(registry.queue_len(), 0);
        session.conn = Some(ConnectionGuard::from_reclaimed_stateful(
            reclaimed,
            provider.clone(),
        ));
        session.park();
        assert_eq!(registry.queue_len(), 1);

        // Verify reclaim cancellation while Borrowed resets owner_waiting and re-enqueues on return.
        let article_req = RequestContext::parse(b"ARTICLE <a@b>\r\n").unwrap();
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

        // Verify reclaim cancellation after return_borrowed already parked without enqueuing re-enqueues.
        let borrowed = provider
            .checkout_connection_guard_for_request(&article_req)
            .await
            .unwrap();
        {
            let mut reclaim_fut = Box::pin(session.reclaim());
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(reclaim_fut.as_mut().poll(&mut cx), Poll::Pending));
            borrowed.release();
            assert_eq!(registry.queue_len(), 0);
            drop(reclaim_fut);
        }
        assert_eq!(registry.queue_len(), 1);

        session.reclaim().await.unwrap();
        session.finish(StatefulExitDisposition::RetireClient);
        assert_eq!(registry.queue_len(), 0);
        assert_eq!(registry.live_slot_count(), 0);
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

            borrowed.release();
            assert_eq!(provider.stateful_loans().queue_len(), 0);
            assert_eq!(provider.stateful_loans().live_slot_count(), 0);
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
        }
    }
}
