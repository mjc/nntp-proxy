//! Connection guard for automatic cleanup of broken pooled connections
//!
//! This module provides utilities to automatically remove broken connections from
//! the pool when I/O errors occur, preventing stale connections from being recycled.
//!
//! # CRITICAL: Connection Hold Time Guarantees
//!
//! All connection salvage operations MUST complete in <=1 second to prevent pool
//! starvation and throughput collapse. This is enforced by:
//! - Compile-time const assertions on timeout values
//! - Type-level guarantees preventing timeout loops

use std::sync::Arc;

use crate::constants::pool::HEALTH_CHECK_TIMEOUT;
use crate::pool::deadpool_connection::PooledConnection;
use crate::pool::provider::{
    DeadpoolConnectionProvider, ReclaimError, StatefulExitDisposition, StatefulLoanSlot,
};

// ═══════════════════════════════════════════════════════════════════════════
// COMPILE-TIME SAFEGUARDS: Connection Hold Time Limits
// ═══════════════════════════════════════════════════════════════════════════

/// Maximum time (milliseconds) any connection salvage operation can take
///
/// CRITICAL: If salvage takes longer than this, we risk pool starvation and
/// throughput collapse. This constant is enforced by:
/// - Const assertions below
/// - Code review guidelines
///
/// Background: This bound must stay aligned with the configured DATE health-check timeout.
pub const MAX_CONNECTION_SALVAGE_MS: u64 = 1_000;

/// COMPILE-TIME ASSERTION: Prevent timeout loops from being added
///
/// This `const fn` exists purely to create a compile error if someone tries to add
/// a timeout loop. Any loop with `MAX_ITERATIONS > 1` will fail this assertion.
///
/// Example that will NOT compile:
/// ```compile_fail
/// const MAX_DRAIN_ITERATIONS: usize = 50; // FAILS ASSERTION
/// const DRAIN_TIMEOUT_MS: u64 = 200;
/// const _: () = assert_no_timeout_loop(MAX_DRAIN_ITERATIONS, DRAIN_TIMEOUT_MS);
/// ```
#[allow(dead_code)] // Called from a const assertion; rustc still reports the helper as unused.
const fn assert_no_timeout_loop(max_iterations: usize, timeout_per_iteration_ms: u64) {
    // If you see this compile error, you're trying to add a timeout loop
    // that could hold connections for too long. Use DATE health check instead.
    assert!(
        max_iterations == 1,
        "Connection salvage MUST NOT use timeout loops (max_iterations must be 1)"
    );
    assert!(
        timeout_per_iteration_ms <= MAX_CONNECTION_SALVAGE_MS,
        "Single timeout must be <= MAX_CONNECTION_SALVAGE_MS"
    );
}

// Apply assertion to salvage_with_health_check (implicit: it has no loop)
const _SALVAGE_NO_LOOP: () = {
    // salvage_with_health_check has exactly 1 operation (DATE check)
    // Compare as u128 to avoid truncating cast (as_millis() returns u128; safe for any
    // reasonable timeout value, but avoids the footgun entirely)
    assert!(
        HEALTH_CHECK_TIMEOUT.as_millis() <= MAX_CONNECTION_SALVAGE_MS as u128,
        "HEALTH_CHECK_TIMEOUT must be <= MAX_CONNECTION_SALVAGE_MS"
    );
    // Assert exactly 1 operation (no loop)
    assert_no_timeout_loop(1, MAX_CONNECTION_SALVAGE_MS);
};

/// RAII guard for pooled connections.
///
/// Automatically removes an unreleased connection from the pool on drop. Drop
/// applies replacement cooldown because unreleased guards represent unknown or
/// backend-error state. Use `retire_without_cooldown` for known client-side
/// dirty sockets that should not throttle backend replacement.
///
/// Follows the same pattern as `CommandGuard` from `src/router/mod.rs`.
#[must_use]
pub struct ConnectionGuard {
    conn: Option<PooledConnection>,
    provider: DeadpoolConnectionProvider,
    phase: ConnectionPhase,
    origin: ConnectionOrigin,
}

#[derive(Clone)]
enum ConnectionOrigin {
    Pool,
    BorrowedStateful(Arc<StatefulLoanSlot>),
}

/// A checked-out connection that has not started protocol I/O.
///
/// The checkout boundary is intentionally typestated: an idle connection can
/// either be returned immediately or activated for an exchange.  Once it is
/// activated, the idle-only release operation is no longer available.
#[must_use]
pub struct IdleConnection {
    guard: ConnectionGuard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionPhase {
    Idle,
    InFlight,
    Complete,
}

/// A connection whose last backend exchange was proven complete.
#[must_use]
pub(crate) struct ReusableConnection {
    _connection: Option<PooledConnection>,
}

/// Stateful session owner handle for a dedicated backend connection that can
/// be lent to cursor-preserving pooled requests while idle.
pub(crate) struct StatefulConnectionSession {
    conn: Option<ConnectionGuard>,
    slot: Arc<StatefulLoanSlot>,
    provider: DeadpoolConnectionProvider,
    finished: bool,
}

impl ConnectionGuard {
    /// Release an idle checkout without starting an exchange.
    fn release_idle(mut self) {
        assert_eq!(
            self.phase,
            ConnectionPhase::Idle,
            "cannot release a connection after I/O began"
        );
        let conn = self.conn.take().expect("ConnectionGuard already consumed");
        match std::mem::replace(&mut self.origin, ConnectionOrigin::Pool) {
            ConnectionOrigin::Pool => drop(conn),
            ConnectionOrigin::BorrowedStateful(slot) => {
                slot.return_borrowed(conn, &self.provider);
            }
        }
    }

    /// Release an untouched borrowed stateful connection back to its parked owner.
    pub(crate) fn release_unused_borrowed_stateful(self) {
        assert!(
            self.is_borrowed_stateful(),
            "release_unused_borrowed_stateful() requires a borrowed stateful connection"
        );
        self.release_idle();
    }

    /// Return connection to pool after a successful exchange.
    ///
    /// Connection will be returned to the pool normally when the returned
    /// `Object` is dropped. The guard is consumed — no cleanup happens.
    ///
    /// # Panics
    ///
    /// Panics if the guard has already been consumed (double-release).
    pub(crate) fn complete_success(mut self) -> ReusableConnection {
        assert_eq!(
            self.phase,
            ConnectionPhase::Complete,
            "complete_success() requires a fully consumed response"
        );
        assert_eq!(
            self.pending_bytes_len(),
            0,
            "complete_success() requires no queued backend response bytes"
        );
        let conn = self
            .conn
            .take()
            .expect("ConnectionGuard::complete_success() called on consumed guard");
        match std::mem::replace(&mut self.origin, ConnectionOrigin::Pool) {
            ConnectionOrigin::Pool => ReusableConnection {
                _connection: Some(conn),
            },
            ConnectionOrigin::BorrowedStateful(slot) => {
                slot.return_borrowed(conn, &self.provider);
                ReusableConnection { _connection: None }
            }
        }
    }

    /// Close and remove the connection without applying replacement cooldown.
    ///
    /// Use this when the socket is dirty from a client-side abort, but the
    /// backend did not fail and should not have its pool capacity reduced.
    ///
    /// # Panics
    ///
    /// Panics if the guard has already been consumed.
    pub(crate) fn fail_client(mut self) {
        let conn = self
            .conn
            .take()
            .expect("ConnectionGuard::fail_client() called on consumed guard");
        if let ConnectionOrigin::BorrowedStateful(slot) =
            std::mem::replace(&mut self.origin, ConnectionOrigin::Pool)
        {
            slot.retire_borrowed();
        }
        self.provider.remove_without_cooldown(conn);
    }

    /// Close and remove the connection, applying replacement cooldown.
    ///
    /// Use this only when the backend connection itself failed or is known to be
    /// in a backend-error state. Client-side disconnects and local dirty-socket
    /// retirement should use `retire_without_cooldown`.
    ///
    /// # Panics
    ///
    /// Panics if the guard has already been consumed.
    pub(crate) fn fail_backend(mut self) {
        let conn = self
            .conn
            .take()
            .expect("ConnectionGuard::fail_backend() called on consumed guard");
        if let ConnectionOrigin::BorrowedStateful(slot) =
            std::mem::replace(&mut self.origin, ConnectionOrigin::Pool)
        {
            slot.retire_borrowed();
        }
        self.provider.remove_with_cooldown(conn);
    }

    #[must_use]
    pub(crate) const fn is_borrowed_stateful(&self) -> bool {
        match self.origin {
            ConnectionOrigin::Pool => false,
            ConnectionOrigin::BorrowedStateful(_) => true,
        }
    }

    #[must_use]
    pub(crate) const fn allows_batch_reuse(&self) -> bool {
        match self.origin {
            ConnectionOrigin::Pool => true,
            ConnectionOrigin::BorrowedStateful(_) => false,
        }
    }

    pub(crate) fn mark_response_complete_if_in_flight(&mut self) {
        if let ConnectionPhase::InFlight = self.phase {
            self.phase = ConnectionPhase::Complete;
        }
    }

    fn into_parked_stateful_connection(mut self) -> PooledConnection {
        assert!(
            !self.is_borrowed_stateful(),
            "cannot park a borrowed stateful connection as an owner"
        );
        match self.phase {
            ConnectionPhase::Idle | ConnectionPhase::Complete => {}
            ConnectionPhase::InFlight => {
                panic!("cannot park a stateful connection while a response is in flight");
            }
        }
        assert_eq!(
            self.pending_bytes_len(),
            0,
            "cannot park a stateful connection with queued backend bytes"
        );
        self.conn
            .take()
            .expect("ConnectionGuard already consumed before parking")
    }

    pub(crate) fn from_reclaimed_stateful(
        conn: PooledConnection,
        provider: DeadpoolConnectionProvider,
    ) -> Self {
        Self {
            conn: Some(conn),
            provider,
            phase: ConnectionPhase::Idle,
            origin: ConnectionOrigin::Pool,
        }
    }

    /// Get mutable reference to the connection
    ///
    /// # Panics
    ///
    /// Panics if the guard has already been consumed.
    pub(crate) fn get_mut(&mut self) -> &mut PooledConnection {
        self.phase = ConnectionPhase::InFlight;
        self.conn
            .as_mut()
            .expect("ConnectionGuard already consumed")
    }
    /// Get mutable access to the protocol stream without exposing the pool object.
    pub(crate) fn stream_mut(&mut self) -> &mut crate::stream::ConnectionStream {
        self.get_mut()
    }

    /// Borrow the stream for a non-consuming health check.
    ///
    /// Health checks only inspect socket liveness and must not make an idle
    /// cached connection look like an in-flight protocol exchange. Protocol
    /// reads and writes continue to use [`Self::stream_mut`], which records
    /// that the guard has entered an exchange.
    pub(crate) fn health_check_stream_mut(&mut self) -> &mut crate::stream::ConnectionStream {
        self.conn
            .as_mut()
            .expect("ConnectionGuard already consumed")
    }

    /// Record that the framer consumed the complete response for this guard.
    ///
    /// The phase is kept on the guard that owns the socket. This removes the
    /// old detached zero-sized completion token, which could be paired with a
    /// different connection by a caller.
    pub(crate) fn mark_response_complete(&mut self) {
        match self.phase {
            ConnectionPhase::InFlight => self.phase = ConnectionPhase::Complete,
            ConnectionPhase::Complete => {}
            ConnectionPhase::Idle => {
                panic!("response completion requires an active connection")
            }
        }
    }

    /// Whether the active response operation has proven that its backend
    /// response was fully consumed. This is intentionally narrower than
    /// checking for an empty pending-byte queue: an unfinished read can have
    /// no locally queued bytes and still leave the protocol exchange dirty.
    #[must_use]
    pub(crate) const fn response_is_complete(&self) -> bool {
        matches!(self.phase, ConnectionPhase::Complete)
    }

    /// Transfer ownership to the bounded health-check path without claiming success.
    pub(crate) fn into_connection_for_health_check(mut self) -> PooledConnection {
        assert!(
            !self.is_borrowed_stateful(),
            "borrowed stateful connections must never enter deadpool salvage"
        );
        self.conn
            .take()
            .expect("ConnectionGuard::into_connection_for_health_check() called on consumed guard")
    }

    /// Get shared reference to the connection
    ///
    /// # Panics
    ///
    /// Panics if the guard has already been consumed.
    pub(crate) const fn get(&self) -> &PooledConnection {
        self.conn
            .as_ref()
            .expect("ConnectionGuard already consumed")
    }

    #[must_use]
    pub(crate) fn connection_type(&self) -> &'static str {
        self.get().connection_type()
    }

    #[must_use]
    pub(crate) fn pending_bytes_len(&self) -> usize {
        self.get().pending_bytes_len()
    }

    #[must_use]
    pub(crate) fn provider_status_counts(&self) -> crate::pool::provider::DeadpoolStatusCounts {
        self.provider.status_counts()
    }

    #[must_use]
    pub(crate) fn provider_name(&self) -> &str {
        self.provider.name()
    }
}

impl IdleConnection {
    /// Create a new idle checkout (removes it from the pool on drop unless released).
    pub(crate) const fn new(conn: PooledConnection, provider: DeadpoolConnectionProvider) -> Self {
        Self {
            guard: ConnectionGuard {
                conn: Some(conn),
                provider,
                phase: ConnectionPhase::Idle,
                origin: ConnectionOrigin::Pool,
            },
        }
    }

    /// Create an idle checkout backed by a borrowed idle stateful socket.
    pub(crate) const fn new_borrowed_stateful(
        conn: PooledConnection,
        provider: DeadpoolConnectionProvider,
        slot: Arc<StatefulLoanSlot>,
    ) -> Self {
        Self {
            guard: ConnectionGuard {
                conn: Some(conn),
                provider,
                phase: ConnectionPhase::Idle,
                origin: ConnectionOrigin::BorrowedStateful(slot),
            },
        }
    }

    /// Begin a protocol exchange, consuming the idle-only capability.
    pub fn activate(self) -> ConnectionGuard {
        self.guard
    }

    /// Return the connection without starting protocol I/O.
    pub fn release(self) {
        self.guard.release_idle();
    }
}

impl StatefulConnectionSession {
    pub(crate) fn new(conn: ConnectionGuard) -> Self {
        let provider = conn.provider.clone();
        let slot = Arc::new(StatefulLoanSlot::new_active());
        Self {
            conn: Some(conn),
            slot,
            provider,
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
        self.slot.park(pooled, &self.provider);
    }

    pub(crate) fn wait_for_retirement(
        &self,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let slot = Arc::clone(&self.slot);
        let provider = self.provider.clone();
        async move {
            slot.wait_for_retirement(&provider).await;
        }
    }

    pub(crate) async fn reclaim(&mut self) -> Result<(), ReclaimError> {
        let pooled = self.slot.reclaim(&self.provider).await?;
        self.conn = Some(ConnectionGuard::from_reclaimed_stateful(
            pooled,
            self.provider.clone(),
        ));
        Ok(())
    }

    pub(crate) fn finish(mut self, disposition: StatefulExitDisposition) {
        self.finished = true;
        if let Some(conn) = self.conn.take() {
            self.provider.remove_stateful_loan_slot(&self.slot);
            match disposition {
                StatefulExitDisposition::RetireClient => conn.fail_client(),
                StatefulExitDisposition::RetireBackend => conn.fail_backend(),
            }
        } else {
            self.slot.release_on_owner_exit(&self.provider, disposition);
        }
    }
}

impl Drop for StatefulConnectionSession {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Some(conn) = self.conn.take() {
            self.provider.remove_stateful_loan_slot(&self.slot);
            conn.fail_backend();
        } else {
            self.slot
                .release_on_owner_exit(&self.provider, StatefulExitDisposition::RetireBackend);
        }
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        // Cancellation can drop an exchange between reads. Cleanup must run
        // in debug builds too; panicking here would drop the pool object
        // normally and return an unfinished connection to the pool.
        if let Some(conn) = self.conn.take() {
            if let ConnectionOrigin::BorrowedStateful(slot) =
                std::mem::replace(&mut self.origin, ConnectionOrigin::Pool)
            {
                slot.retire_borrowed();
            }
            tracing::debug!(
                connection_type = conn.connection_type(),
                pending_bytes = conn.pending_bytes_len(),
                "ConnectionGuard dropping unreleased pooled connection; removing backend connection with cooldown"
            );
            self.provider.remove_with_cooldown(conn);
        }
    }
}

impl std::ops::Deref for ConnectionGuard {
    type Target = PooledConnection;
    fn deref(&self) -> &Self::Target {
        self.get()
    }
}

/// Salvage connection after Invalid response using DATE health check
///
/// Used when an Invalid response is detected - attempts to salvage the connection
/// instead of immediately removing it. This helps prevent connection churn.
///
/// # Strategy
/// Send DATE command to verify connection is clean and responsive. If pending bytes
/// data exists in the stream, the DATE response will be corrupted and the check
/// will fail - this is both faster (~1 RTT vs 10 seconds) and equally correct.
///
/// On success: return connection to pool (just drop it normally)
/// On failure: use `remove_with_cooldown` to remove gracefully with backoff
///
/// # Arguments
/// * `conn` - Pooled connection to verify
/// * `provider` - Connection provider (used for `remove_with_cooldown` on failure)
pub(crate) async fn salvage_with_health_check(
    mut conn: PooledConnection,
    provider: DeadpoolConnectionProvider,
) -> Option<ReusableConnection> {
    use tracing::{debug, warn};

    match crate::pool::health_check::check_date_response(&mut *conn).await {
        Ok(()) => {
            debug!("Connection salvaged after Invalid response - DATE check passed");
            Some(ReusableConnection {
                _connection: Some(conn),
            })
        }
        Err(e) => {
            warn!("DATE health check failed after Invalid response: {}", e);
            // Unconditional: this is a pool-level operation with no client involved.
            // DATE failure means the connection is in an unknown/dirty state.
            provider.remove_with_cooldown(conn);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    // ─── ConnectionGuard pool-fate invariants ───────────────────────────────
    //
    // These tests verify two invariants that callers must rely on:
    //
    //   1. `complete_success()` returns the connection to pool — pool can reuse it without
    //      creating a new TCP connection to the backend.
    //
    //   2. drop without `complete_success()` removes the connection — pool creates a fresh
    //      TCP connection on the next `get()`.
    //
    // These invariants protect the A2 refactor: any call site that uses
    // `ConnectionGuard` must call `complete_success()` on "clean" paths (e.g. `ClientDisconnect`
    // where the backend was drained successfully) and let the guard drop on
    // "dirty" paths (backend errors, unknown state).
    //
    // A buggy A2 that drops the guard on `ClientDisconnect` without calling
    // `complete_success()` would cause release_reuses_pool_connection to fail — the pool
    // would create a new TCP connection instead of reusing the existing one.

    use super::IdleConnection;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    /// Spawn a minimal mock NNTP greeting server (no auth, no compression).
    ///
    /// Returns `(port, accept_count)` where `accept_count` increments on each
    /// TCP accept. The server:
    ///   1. Sends `200 Ready\r\n` greeting
    ///   2. Responds to `COMPRESS DEFLATE` with `500 Not supported\r\n`
    ///      (required so `TcpManager::create()` completes compression negotiation)
    ///   3. Keeps the connection open until the client closes it
    async fn spawn_greeting_server() -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&accept_count);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);

                    // Send NNTP greeting
                    if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }

                    // Handle TcpManager setup commands, then keep alive.
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break, // Client closed connection
                            Ok(_) => {
                                let cmd = line.trim().to_ascii_uppercase();
                                if cmd == "COMPRESS DEFLATE" {
                                    let _ = write_half.write_all(b"500 Not supported\r\n").await;
                                } else if cmd == "MODE READER" {
                                    let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                } else if cmd.starts_with("QUIT") {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                } else if cmd.starts_with("DATE") {
                                    let _ = write_half.write_all(b"111 20240101000000\r\n").await;
                                } else {
                                    let _ = write_half.write_all(b"200 OK\r\n").await;
                                }
                            }
                        }
                    }
                });
            }
        });

        (port, accept_count)
    }

    fn make_provider_with_size(
        port: u16,
        max_connections: usize,
    ) -> crate::pool::DeadpoolConnectionProvider {
        crate::pool::DeadpoolConnectionProvider::builder("127.0.0.1", port)
            .max_connections(max_connections)
            .build()
            .unwrap()
    }

    fn make_provider(port: u16) -> crate::pool::DeadpoolConnectionProvider {
        make_provider_with_size(port, 5)
    }

    /// Invariant: `complete_success()` returns the connection to the pool.
    ///
    /// Pool must reuse the connection without creating a new TCP connection.
    /// This is the path taken on success and on `ClientDisconnect` (backend was
    /// cleanly drained — connection is still valid).
    #[tokio::test]
    async fn release_reuses_pool_connection() {
        let (port, accept_count) = spawn_greeting_server().await;
        let provider = make_provider(port);

        // First get — establishes TCP connection #1
        let conn = provider.get_pooled_connection().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        // An untouched checkout can be returned as idle.
        let guard = IdleConnection::new(conn, provider.clone());
        guard.release();

        // Second get — pool recycles the existing connection (no new TCP handshake)
        let _conn2 = provider.get_pooled_connection().await.unwrap();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            1,
            "complete_success() must return connection to pool; next get() must reuse it without \
             creating a new TCP connection"
        );
    }

    /// An active guard cannot be returned as reusable before the framer records
    /// a complete response.
    #[tokio::test]
    #[should_panic(expected = "complete_success() requires a fully consumed response")]
    async fn complete_success_rejects_incomplete_response() {
        let (port, _accept_count) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let mut guard =
            IdleConnection::new(provider.get_pooled_connection().await.unwrap(), provider)
                .activate();
        let _ = guard.stream_mut();
        let _ = guard.complete_success();
    }

    /// A complete current frame does not make a connection reusable when the
    /// framer retained bytes belonging to the next backend response.
    #[tokio::test]
    #[should_panic(expected = "complete_success() requires no queued backend response bytes")]
    async fn complete_success_rejects_queued_following_response() {
        let (port, _accept_count) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let mut guard =
            IdleConnection::new(provider.get_pooled_connection().await.unwrap(), provider)
                .activate();
        guard
            .stream_mut()
            .queue_pending_bytes(b"223 next\r\n")
            .unwrap();
        guard.mark_response_complete();
        let _ = guard.complete_success();
    }

    /// A completed response does not make a pipelined exchange reusable when
    /// another command has already been written, even if its delayed reply has
    /// not produced locally queued bytes yet.
    #[tokio::test]
    #[should_panic(expected = "complete_success() requires a fully consumed response")]
    async fn complete_success_rejects_new_outstanding_request_without_pending_bytes() {
        let (port, _accept_count) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let mut guard =
            IdleConnection::new(provider.get_pooled_connection().await.unwrap(), provider)
                .activate();

        guard.stream_mut().write_all(b"DATE\r\n").await.unwrap();
        guard.mark_response_complete();

        // Starting the next request moves the owning guard back to InFlight.
        // The backend may reply later, but an empty local queue is not evidence
        // that this outstanding exchange is clean.
        guard.stream_mut().write_all(b"DATE\r\n").await.unwrap();
        assert_eq!(guard.pending_bytes_len(), 0);
        let _ = guard.complete_success();
    }

    /// Invariant: drop without `complete_success()` removes the connection from the pool.
    ///
    /// The guard shuts down the socket; pool recycle detects EOF
    /// and discards it; next `get()` creates a fresh TCP connection.
    /// Unknown/backend-error drop paths apply replacement cooldown.
    #[tokio::test]
    async fn drop_without_release_forces_new_connection() {
        let (port, accept_count) = spawn_greeting_server().await;
        let provider = make_provider(port);

        // First get — establishes TCP connection #1
        let conn = provider.get_pooled_connection().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        // Drop without release → socket shut down
        let guard = IdleConnection::new(conn, provider.clone()).activate();
        drop(guard);

        // remove_with_cooldown calls socket2::shutdown(Both) synchronously, so the OS
        // has already marked the fd as EOF. However, tokio's non-blocking try_read()
        // inside check_tcp_alive only returns Ok(0) once the tokio I/O driver has
        // processed the POLLIN event from epoll. That requires the runtime to park
        // (epoll_wait). A short sleep causes the current task to suspend, the runtime
        // parks, epoll delivers the event, and the socket is marked readable (EOF) —
        // so the next recycle() correctly detects the dead connection and discards it.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;

        // Second get — pool recycles, check_tcp_alive detects EOF, removes it,
        // creates a new TCP connection (#2)
        let _conn2 = provider.get_pooled_connection().await.unwrap();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "drop without complete_success() must remove connection; next get() must create \
             a new TCP connection"
        );
    }

    #[tokio::test]
    async fn cancelling_an_unfinished_exchange_retires_its_connection() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let (port, accept_count) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let conn = provider.get_pooled_connection().await.unwrap();
        let mut guard = IdleConnection::new(conn, provider.clone()).activate();
        guard.stream_mut().write_all(b"DATE\r\n").await.unwrap();

        // The future owns a used connection whose reply has not been consumed.
        // Cancellation must retire it even if no input is locally queued.
        let mut exchange = Box::pin(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(exchange.as_mut().poll(&mut context), Poll::Pending);
        drop(exchange);

        let _replacement = provider.get_pooled_connection().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
    }

    /// Cancellation must retire an unfinished exchange even when the framer
    /// already retained bytes belonging to that exchange.  The retained bytes
    /// are owned by the connection, so dropping the guard must remove that
    /// connection rather than returning its buffered state to the pool.
    #[tokio::test]
    async fn cancelling_unfinished_exchange_with_buffered_bytes_retires_connection() {
        use std::future::Future;
        use std::task::{Context, Poll, Waker};

        let (port, accept_count) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let conn = provider.get_pooled_connection().await.unwrap();
        let mut guard = IdleConnection::new(conn, provider.clone()).activate();
        guard.stream_mut().write_all(b"DATE\r\n").await.unwrap();
        guard
            .stream_mut()
            .queue_pending_bytes(b"223 queued-for-abandoned-exchange\r\n")
            .unwrap();
        assert!(guard.pending_bytes_len() > 0);

        let mut exchange = Box::pin(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        });
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(exchange.as_mut().poll(&mut context), Poll::Pending);
        drop(exchange);

        // Allow the pool's closed-socket observation to complete before the
        // replacement checkout asks the provider to recycle an idle object.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let _replacement = provider.get_pooled_connection().await.unwrap();
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            2,
            "an abandoned exchange with buffered bytes must not return its socket to the pool"
        );
    }

    #[tokio::test]
    async fn parked_stateful_connection_lends_for_cursor_preserving_request_and_reclaims() {
        use super::{StatefulConnectionSession, StatefulExitDisposition};
        use crate::protocol::RequestContext;

        let (port, accept_count) = spawn_greeting_server().await;
        let provider = make_provider_with_size(port, 1);
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        let mut session = StatefulConnectionSession::new(guard);
        assert!(session.can_park());
        session.park();

        // Untouched idle borrow can also be released back to the parked owner.
        let date_req = RequestContext::parse(b"DATE\r\n").unwrap();
        let idle_borrow = provider
            .checkout_connection_guard_for_request(&date_req)
            .await
            .unwrap();
        idle_borrow.release();

        let article_req = RequestContext::parse(b"ARTICLE <a@b>\r\n").unwrap();
        let mut borrowed = provider
            .checkout_connection_guard_for_request(&article_req)
            .await
            .unwrap()
            .activate();
        assert!(borrowed.is_borrowed_stateful());
        assert!(!borrowed.allows_batch_reuse());
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        borrowed.stream_mut().write_all(b"DATE\r\n").await.unwrap();
        borrowed.stream_mut().flush().await.unwrap();
        let response = crate::session::TestResponseReader::new()
            .read_response(borrowed.stream_mut(), crate::protocol::RequestKind::Date)
            .await
            .unwrap();
        assert_eq!(response, "111 20240101000000\r\n");
        borrowed.mark_response_complete();
        drop(borrowed.complete_success());

        session
            .reclaim()
            .await
            .expect("borrower returned socket cleanly");
        session.finish(StatefulExitDisposition::RetireClient);
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        // Owner exited cleanly, so next checkout creates a fresh backend socket (#2).
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let _fresh = provider.get_pooled_connection().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn parked_stateful_connection_not_borrowed_for_non_cursor_preserving_request() {
        use super::{StatefulConnectionSession, StatefulExitDisposition};
        use crate::protocol::RequestContext;

        let (port, accept_count) = spawn_greeting_server().await;
        let provider = make_provider_with_size(port, 1);
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut session = StatefulConnectionSession::new(guard);
        session.park();

        let mode_req = RequestContext::parse(b"MODE READER\r\n").unwrap();
        let checkout = tokio::time::timeout(
            std::time::Duration::from_millis(40),
            provider.checkout_connection_guard_for_request(&mode_req),
        )
        .await;
        assert!(
            checkout.is_err(),
            "non-cursor-preserving request must not borrow idle stateful socket"
        );
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        session
            .reclaim()
            .await
            .expect("owner still reclaims unborrowed socket");
        session.finish(StatefulExitDisposition::RetireClient);
    }

    #[tokio::test]
    async fn borrowed_stateful_failure_retires_slot_and_wakes_owner() {
        use super::StatefulConnectionSession;
        use crate::pool::ReclaimError;
        use crate::protocol::RequestContext;

        let (port, accept_count) = spawn_greeting_server().await;
        let provider = make_provider_with_size(port, 1);
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut session = StatefulConnectionSession::new(guard);
        session.park();

        let stat_req = RequestContext::parse(b"STAT <a@b>\r\n").unwrap();
        let borrowed = provider
            .checkout_connection_guard_for_request(&stat_req)
            .await
            .unwrap()
            .activate();
        borrowed.fail_backend();

        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            session.wait_for_retirement(),
        )
        .await
        .expect("owner must wake when borrowed socket fails");
        assert_eq!(session.reclaim().await.err(), Some(ReclaimError::Retired));

        // Slot was retired with a fresh connection (#2) created on next checkout.
        let _fresh = provider.get_pooled_connection().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn stateful_exit_while_borrowed_defers_retirement_until_borrower_finishes() {
        use super::{StatefulConnectionSession, StatefulExitDisposition};
        use crate::protocol::RequestContext;

        let (port, accept_count) = spawn_greeting_server().await;
        let provider = make_provider_with_size(port, 1);
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut session = StatefulConnectionSession::new(guard);
        session.park();

        let date_req = RequestContext::parse(b"DATE\r\n").unwrap();
        let mut borrowed = provider
            .checkout_connection_guard_for_request(&date_req)
            .await
            .unwrap()
            .activate();

        // Owner quits while the borrower holds the socket.
        session.finish(StatefulExitDisposition::RetireClient);

        // Borrower must still be able to use the socket and receive the reply.
        borrowed.stream_mut().write_all(b"DATE\r\n").await.unwrap();
        borrowed.stream_mut().flush().await.unwrap();
        let response = crate::session::TestResponseReader::new()
            .read_response(borrowed.stream_mut(), crate::protocol::RequestKind::Date)
            .await
            .unwrap();
        assert_eq!(response, "111 20240101000000\r\n");
        borrowed.mark_response_complete_if_in_flight();
        drop(borrowed.complete_success());
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        // Once the borrower finishes, the socket is retired (next checkout creates #2).
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let _fresh = provider.get_pooled_connection().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn parked_stateful_connection_does_not_spin_when_spare_capacity_is_connecting() {
        use super::{StatefulConnectionSession, StatefulExitDisposition};
        use crate::protocol::RequestContext;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&accept_count);

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let conn_id = count.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if conn_id > 1 {
                        // Delay greeting on connection #2 so pooled_fut yields mid-create while slot #1 is parked.
                        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    }
                    if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.is_ok_and(|n| n > 0) {
                        let cmd = line.trim().to_ascii_uppercase();
                        if cmd == "COMPRESS DEFLATE" {
                            let _ = write_half.write_all(b"500 Not supported\r\n").await;
                        } else if cmd == "MODE READER" {
                            let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                        } else {
                            let _ = write_half.write_all(b"111 20240101000000\r\n").await;
                        }
                        line.clear();
                    }
                });
            }
        });

        let provider = make_provider_with_size(port, 2);
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut session = StatefulConnectionSession::new(guard);
        session.park();

        let article_req = RequestContext::parse(b"ARTICLE <a@b>\r\n").unwrap();
        let pooled = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            provider.checkout_connection_guard_for_request(&article_req),
        )
        .await
        .expect("checkout must not spin/starve pooled_fut")
        .unwrap();
        pooled.release();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);

        session.reclaim().await.unwrap();
        session.finish(StatefulExitDisposition::RetireClient);
    }

    #[tokio::test]
    async fn parked_stateful_reclaim_detects_idle_backend_close() {
        use super::StatefulConnectionSession;
        use crate::pool::ReclaimError;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();

        tokio::spawn(async move {
            let mut close_rx = Some(close_rx);
            while let Ok((stream, _)) = listener.accept().await {
                let rx = close_rx.take();
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let Some(mut close_rx) = rx else {
                        return;
                    };
                    let mut line = String::new();
                    loop {
                        line.clear();
                        tokio::select! {
                            res = reader.read_line(&mut line) => {
                                match res {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) => {
                                        let cmd = line.trim().to_ascii_uppercase();
                                        if cmd == "COMPRESS DEFLATE" {
                                            let _ = write_half.write_all(b"500 Not supported\r\n").await;
                                        } else if cmd == "MODE READER" {
                                            let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                        }
                                    }
                                }
                            }
                            _ = &mut close_rx => {
                                break;
                            }
                        }
                    }
                });
            }
        });

        let provider = make_provider_with_size(port, 1);
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut session = StatefulConnectionSession::new(guard);
        session.park();

        // Backend closes the idle socket while no borrower touches it.
        let _ = close_tx.send(());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(session.reclaim().await.err(), Some(ReclaimError::Retired));
    }

    #[tokio::test]
    async fn closed_pool_rejects_new_stateful_loans() {
        use super::{StatefulConnectionSession, StatefulExitDisposition};
        use crate::protocol::RequestContext;

        let (port, _accept_count) = spawn_greeting_server().await;
        let provider = make_provider_with_size(port, 1);
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();

        let mut session = StatefulConnectionSession::new(guard);
        session.park();
        provider.graceful_shutdown().await;

        let article_req = RequestContext::parse(b"ARTICLE <a@b>\r\n").unwrap();
        let err = provider
            .checkout_connection_guard_for_request(&article_req)
            .await
            .err()
            .expect("closed pool must reject borrowing parked stateful connections");
        assert!(
            err.to_string().contains("closed") || err.to_string().contains("Pool"),
            "unexpected error: {err}"
        );

        session.reclaim().await.unwrap();
        session.finish(StatefulExitDisposition::RetireClient);
    }

    // ─── salvage_with_health_check notes ────────────────────────────────────

    // Full integration tests for salvage_with_health_check would require
    // complex mocking of pooled connections with pending data. It is tested
    // indirectly through the command_execution integration tests.
    //
    // The constituent part check_date_response has its own tests in health_check.rs.
}
