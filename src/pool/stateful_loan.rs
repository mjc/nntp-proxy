//! Idle stateful socket lending and owner reclaim coordination.
//!
//! When a stateful 1:1 session is idle with no pending replies or buffered
//! bytes, its backend socket can be parked in [`StatefulLoanRegistry`] so
//! cursor-preserving pooled requests may borrow it at pool saturation.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::{Notify, OwnedMutexGuard};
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

/// Shared slot holding a stateful session's backend socket while parked or lent.
///
/// The active owner holds an `OwnedMutexGuard` with `None` inside while using
/// the socket directly. Parking stores `Some(conn)` and drops the guard; a
/// borrower acquires `try_lock_owned()`, moves `conn` into its `ConnectionGuard`,
/// and returns `Some(conn)` on clean completion or leaves `None` on failure.
#[derive(Debug)]
pub(crate) struct StatefulLoanSlot {
    conn: Arc<tokio::sync::Mutex<Option<PooledConnection>>>,
    provider: DeadpoolConnectionProvider,
    in_queue: AtomicBool,
    owner_waiting: AtomicBool,
    owner_exited: AtomicBool,
    retired_notify: Notify,
}

/// RAII handle carried inside `ConnectionOrigin::BorrowedStateful` for an active loan.
#[derive(Debug)]
pub(crate) struct BorrowedStatefulGuard {
    slot: Arc<StatefulLoanSlot>,
    lock_guard: Option<OwnedMutexGuard<Option<PooledConnection>>>,
}

impl BorrowedStatefulGuard {
    pub(crate) fn return_borrowed(mut self, conn: PooledConnection) {
        let mut guard = self
            .lock_guard
            .take()
            .expect("borrowed stateful guard already consumed");
        if self.slot.owner_exited.load(Ordering::Acquire) {
            drop(guard);
            self.slot.retired_notify.notify_waiters();
            self.slot.provider.remove_without_cooldown(conn);
            return;
        }

        *guard = Some(conn);
        drop(guard);
        std::sync::atomic::fence(Ordering::SeqCst);
        self.slot.retired_notify.notify_waiters();

        if self.slot.owner_exited.load(Ordering::SeqCst) {
            if let Ok(mut guard) = self.slot.conn.try_lock()
                && let Some(conn) = guard.take()
            {
                drop(guard);
                self.slot.provider.remove_without_cooldown(conn);
            }
            return;
        }

        if !self.slot.owner_waiting.load(Ordering::SeqCst) {
            self.slot.provider.stateful_loans().enqueue(&self.slot);
            self.slot.provider.stateful_loans().notify_borrower();
        }
    }

    pub(crate) fn retire(mut self) {
        drop(self.lock_guard.take());
        self.slot.retired_notify.notify_waiters();
    }

    fn retire_during_borrow_check(mut self, conn: PooledConnection) {
        let owner_exited = self.slot.owner_exited.load(Ordering::Acquire);
        drop(self.lock_guard.take());
        self.slot.retired_notify.notify_waiters();
        if owner_exited {
            self.slot.provider.remove_without_cooldown(conn);
        } else {
            self.slot.provider.remove_with_cooldown(conn);
        }
    }
}

impl Drop for BorrowedStatefulGuard {
    fn drop(&mut self) {
        if let Some(guard) = self.lock_guard.take() {
            drop(guard);
            self.slot.retired_notify.notify_waiters();
        }
    }
}

impl StatefulLoanSlot {
    fn new_active(provider: DeadpoolConnectionProvider) -> Self {
        Self {
            conn: Arc::new(tokio::sync::Mutex::new(None)),
            provider,
            in_queue: AtomicBool::new(false),
            owner_waiting: AtomicBool::new(false),
            owner_exited: AtomicBool::new(false),
            retired_notify: Notify::new(),
        }
    }

    fn lock_initial(&self) -> OwnedMutexGuard<Option<PooledConnection>> {
        Arc::clone(&self.conn)
            .try_lock_owned()
            .expect("newly created stateful slot mutex must be unlocked")
    }

    fn park(
        self: &Arc<Self>,
        conn: PooledConnection,
        mut guard: OwnedMutexGuard<Option<PooledConnection>>,
    ) {
        assert!(
            guard.is_none(),
            "active stateful slot must not hold a parked socket"
        );
        *guard = Some(conn);
        drop(guard);
        self.provider.stateful_loans().enqueue(self);
        self.provider.stateful_loans().notify_borrower();
    }

    fn try_take_for_borrow(self: &Arc<Self>) -> Option<(PooledConnection, BorrowedStatefulGuard)> {
        let mut lock_guard = Arc::clone(&self.conn).try_lock_owned().ok()?;
        let conn = lock_guard.take()?;
        Some((
            conn,
            BorrowedStatefulGuard {
                slot: Arc::clone(self),
                lock_guard: Some(lock_guard),
            },
        ))
    }

    async fn wait_for_retirement(self: &Arc<Self>) {
        loop {
            let notified = self.retired_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            match self.conn.try_lock() {
                Ok(mut guard) => {
                    if self.owner_exited.load(Ordering::Acquire) {
                        let leftover = guard.take();
                        drop(guard);
                        self.provider.stateful_loans().remove(self);
                        if let Some(conn) = leftover {
                            self.provider.remove_without_cooldown(conn);
                        }
                        return;
                    }
                    let Some(conn) = guard.as_mut() else {
                        self.provider.stateful_loans().remove(self);
                        return;
                    };
                    if let Err(err) = check_tcp_alive(conn) {
                        debug!(
                            pool = %self.provider.name(),
                            error = %err,
                            "Parked stateful connection failed idle liveness check; retiring"
                        );
                        let dead = guard.take();
                        drop(guard);
                        self.provider.stateful_loans().remove(self);
                        if let Some(conn) = dead {
                            self.provider.remove_with_cooldown(conn);
                        }
                        return;
                    }
                    drop(guard);
                    tokio::select! {
                        () = &mut notified => {}
                        () = tokio::time::sleep(IDLE_LIVENESS_POLL_INTERVAL) => {}
                    }
                }
                Err(_) => {
                    notified.await;
                }
            }
        }
    }

    async fn reclaim(
        self: &Arc<Self>,
    ) -> Result<(PooledConnection, OwnedMutexGuard<Option<PooledConnection>>), ReclaimError> {
        struct OwnerWaitingResetGuard<'a> {
            slot: &'a Arc<StatefulLoanSlot>,
            active: bool,
        }

        impl Drop for OwnerWaitingResetGuard<'_> {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                self.slot.owner_waiting.store(false, Ordering::SeqCst);
                std::sync::atomic::fence(Ordering::SeqCst);
                if let Ok(guard) = self.slot.conn.try_lock()
                    && guard.is_some()
                {
                    drop(guard);
                    self.slot.provider.stateful_loans().enqueue(self.slot);
                    self.slot.provider.stateful_loans().notify_borrower();
                }
            }
        }

        self.owner_waiting.store(true, Ordering::SeqCst);
        self.provider.stateful_loans().remove(self);
        let mut reset_guard = OwnerWaitingResetGuard {
            slot: self,
            active: true,
        };

        let mut guard = Arc::clone(&self.conn).lock_owned().await;
        reset_guard.active = false;
        self.owner_waiting.store(false, Ordering::Release);
        self.provider.stateful_loans().remove(self);

        let Some(mut conn) = guard.take() else {
            return Err(ReclaimError::Retired);
        };
        match check_tcp_alive(&mut conn) {
            Ok(()) => Ok((conn, guard)),
            Err(err) => {
                debug!(
                    pool = %self.provider.name(),
                    error = %err,
                    "Parked stateful connection failed reclaim liveness check; retiring"
                );
                drop(guard);
                self.retired_notify.notify_waiters();
                self.provider.remove_with_cooldown(conn);
                Err(ReclaimError::Retired)
            }
        }
    }

    fn release_on_owner_exit(self: &Arc<Self>, disposition: StatefulExitDisposition) {
        self.owner_exited.store(true, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        self.provider.stateful_loans().remove(self);
        if let Ok(mut guard) = self.conn.try_lock()
            && let Some(conn) = guard.take()
        {
            drop(guard);
            match disposition {
                StatefulExitDisposition::RetireClient => {
                    self.provider.remove_without_cooldown(conn);
                }
                StatefulExitDisposition::RetireBackend => {
                    self.provider.remove_with_cooldown(conn);
                }
            }
        }
    }
}

/// Queue and wakeup registry of parked idle stateful sockets.
#[derive(Debug, Default)]
pub(crate) struct StatefulLoanRegistry {
    available: std::sync::Mutex<VecDeque<Arc<StatefulLoanSlot>>>,
    borrower_notify: Notify,
}

impl StatefulLoanRegistry {
    pub(super) fn enqueue(&self, slot: &Arc<StatefulLoanSlot>) {
        let mut queue = self.available.lock().unwrap_or_else(|e| e.into_inner());
        if !slot.in_queue.swap(true, Ordering::Relaxed) {
            queue.push_back(Arc::clone(slot));
        }
    }

    pub(super) fn notify_borrower(&self) {
        self.borrower_notify.notify_one();
    }

    pub(super) fn notify_waiters(&self) {
        self.borrower_notify.notify_waiters();
    }

    pub(super) fn remove(&self, slot: &Arc<StatefulLoanSlot>) {
        let mut queue = self.available.lock().unwrap_or_else(|e| e.into_inner());
        if slot.in_queue.swap(false, Ordering::Relaxed) {
            queue.retain(|entry| !Arc::ptr_eq(entry, slot));
        }
    }

    fn pop_available(&self) -> Option<Arc<StatefulLoanSlot>> {
        let mut queue = self.available.lock().unwrap_or_else(|e| e.into_inner());
        let slot = queue.pop_front()?;
        slot.in_queue.store(false, Ordering::Relaxed);
        Some(slot)
    }

    pub(super) fn try_borrow(
        &self,
        provider: &DeadpoolConnectionProvider,
    ) -> Option<IdleConnection> {
        loop {
            let slot = self.pop_available()?;
            let Some((mut conn, borrowed_guard)) = slot.try_take_for_borrow() else {
                continue;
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
                    if !provider.can_borrow_parked_stateful() {
                        return None;
                    }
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

            if provider.can_borrow_parked_stateful()
                && let Some(conn) = self.try_borrow(provider)
            {
                return conn;
            }

            notified.await;
        }
    }
}

/// Stateful session owner handle for a dedicated backend connection that can
/// be lent to cursor-preserving pooled requests while idle.
pub(crate) struct StatefulConnectionSession {
    conn: Option<ConnectionGuard>,
    owner_guard: Option<OwnedMutexGuard<Option<PooledConnection>>>,
    slot: Arc<StatefulLoanSlot>,
    finished: bool,
}

impl StatefulConnectionSession {
    pub(crate) fn new(conn: ConnectionGuard) -> Self {
        let slot = Arc::new(StatefulLoanSlot::new_active(conn.provider().clone()));
        let owner_guard = slot.lock_initial();
        Self {
            conn: Some(conn),
            owner_guard: Some(owner_guard),
            slot,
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
        let guard = self
            .owner_guard
            .take()
            .expect("stateful session must hold mutex guard before parking");
        self.slot.park(pooled, guard);
    }

    pub(crate) fn wait_for_retirement(
        &self,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let slot = Arc::clone(&self.slot);
        async move {
            slot.wait_for_retirement().await;
        }
    }

    pub(crate) async fn reclaim(&mut self) -> Result<(), ReclaimError> {
        let (pooled, guard) = self.slot.reclaim().await?;
        self.owner_guard = Some(guard);
        self.conn = Some(ConnectionGuard::from_reclaimed_stateful(
            pooled,
            self.slot.provider.clone(),
        ));
        Ok(())
    }

    pub(crate) fn finish(mut self, disposition: StatefulExitDisposition) {
        self.finished = true;
        self.exit(disposition);
    }

    fn exit(&mut self, disposition: StatefulExitDisposition) {
        if let Some(conn) = self.conn.take() {
            self.owner_guard.take();
            self.slot.provider.stateful_loans().remove(&self.slot);
            match disposition {
                StatefulExitDisposition::RetireClient => conn.fail_client(),
                StatefulExitDisposition::RetireBackend => conn.fail_backend(),
            }
        } else {
            self.slot.release_on_owner_exit(disposition);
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
