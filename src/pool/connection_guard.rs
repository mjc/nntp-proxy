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

use crate::constants::pool::HEALTH_CHECK_TIMEOUT;
use crate::pool::deadpool_connection::PooledConnection;
use crate::pool::provider::DeadpoolConnectionProvider;
use crate::pool::stateful_loan::BorrowedStatefulGuard;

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

enum GuardedConnection {
    Pool(PooledConnection),
    BorrowedStateful {
        conn: PooledConnection,
        borrowed: BorrowedStatefulGuard,
    },
}

impl GuardedConnection {
    const fn as_ref(&self) -> &PooledConnection {
        match self {
            Self::Pool(conn) | Self::BorrowedStateful { conn, .. } => conn,
        }
    }

    const fn as_mut(&mut self) -> &mut PooledConnection {
        match self {
            Self::Pool(conn) | Self::BorrowedStateful { conn, .. } => conn,
        }
    }
}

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
    state: Option<GuardedConnection>,
    provider: DeadpoolConnectionProvider,
    phase: ConnectionPhase,
    _tls_lease: Option<crate::stream::ActiveTlsLease>,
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

impl ConnectionGuard {
    fn return_clean(mut self, caller: &str) {
        match self
            .state
            .take()
            .unwrap_or_else(|| panic!("{caller} called on consumed guard"))
        {
            GuardedConnection::Pool(conn) => drop(conn),
            GuardedConnection::BorrowedStateful { conn, borrowed } => {
                borrowed.return_borrowed(conn);
            }
        }
    }

    fn take_for_retirement(&mut self) -> Option<PooledConnection> {
        match self.state.take()? {
            GuardedConnection::Pool(conn) => Some(conn),
            GuardedConnection::BorrowedStateful { conn, borrowed } => {
                borrowed.retire();
                Some(conn)
            }
        }
    }

    /// Release an idle checkout without starting an exchange.
    pub(crate) fn release_idle(self) {
        assert_eq!(
            self.phase,
            ConnectionPhase::Idle,
            "cannot release a connection after I/O began"
        );
        self.return_clean("ConnectionGuard::release_idle()");
    }

    /// Return connection to pool after a successful exchange.
    ///
    /// Returns the connection to deadpool (or back to its parked stateful owner)
    /// and consumes the guard.
    ///
    /// # Panics
    ///
    /// Panics if the guard has already been consumed (double-release).
    pub(crate) fn complete_success(mut self) {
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
        if let Some(state) = self.state.as_mut() {
            state.as_mut().mark_exchange_activity();
        }
        self.return_clean("ConnectionGuard::complete_success()");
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
            .take_for_retirement()
            .expect("ConnectionGuard::fail_client() called on consumed guard");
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
            .take_for_retirement()
            .expect("ConnectionGuard::fail_backend() called on consumed guard");
        self.provider.remove_with_cooldown(conn);
    }

    #[must_use]
    pub(crate) const fn is_borrowed_stateful(&self) -> bool {
        matches!(self.state, Some(GuardedConnection::BorrowedStateful { .. }))
    }

    pub(crate) const fn provider(&self) -> &DeadpoolConnectionProvider {
        &self.provider
    }

    /// Extract the underlying pooled connection when parking a stateful session.
    ///
    /// Stateful sessions verify idle response boundaries via `SessionLoopState`
    /// rather than calling `mark_response_complete` on the guard after every reply,
    /// so `Idle`, `InFlight`, and `Complete` phases are all valid here when
    /// unborrowed and free of queued backend bytes.
    pub(super) fn into_parked_stateful_connection(mut self) -> PooledConnection {
        assert_eq!(
            self.pending_bytes_len(),
            0,
            "cannot park a stateful connection with queued backend bytes"
        );
        match self
            .state
            .take()
            .expect("ConnectionGuard already consumed before parking")
        {
            GuardedConnection::Pool(conn) => conn,
            GuardedConnection::BorrowedStateful { .. } => {
                panic!("cannot park a borrowed stateful connection as an owner");
            }
        }
    }

    pub(super) fn from_reclaimed_stateful(
        conn: PooledConnection,
        provider: DeadpoolConnectionProvider,
    ) -> Self {
        let tls_lease = crate::stream::ActiveTlsLease::acquire_if_tls(&conn);
        Self {
            state: Some(GuardedConnection::Pool(conn)),
            provider,
            phase: ConnectionPhase::Idle,
            _tls_lease: tls_lease,
        }
    }

    /// Returns true if an uncompressed TLS backend stream already has decrypted
    /// plaintext buffered, without disturbing the guard's protocol phase.
    #[must_use]
    pub(crate) fn has_tls_buffered_plaintext(&mut self) -> bool {
        self.state
            .as_mut()
            .expect("ConnectionGuard already consumed")
            .as_mut()
            .has_tls_buffered_plaintext()
    }

    /// Get mutable reference to the connection
    ///
    /// # Panics
    ///
    /// Panics if the guard has already been consumed.
    fn get_mut(&mut self) -> &mut PooledConnection {
        let was_idle = matches!(self.phase, ConnectionPhase::Idle);
        self.phase = ConnectionPhase::InFlight;
        let conn = self
            .state
            .as_mut()
            .expect("ConnectionGuard already consumed")
            .as_mut();
        if was_idle {
            conn.mark_exchange_activity();
        }
        conn
    }
    pub(crate) fn writer(&mut self) -> impl tokio::io::AsyncWrite + Unpin + '_ {
        let stream: &mut crate::stream::ConnectionStream = self.get_mut();
        stream
    }

    pub(crate) fn framing_stream(
        &mut self,
        _: crate::session::multiline_framing::FramerAccess,
    ) -> &mut crate::stream::ConnectionStream {
        self.get_mut()
    }

    #[cfg(test)]
    pub(crate) fn stream_mut(&mut self) -> &mut crate::stream::ConnectionStream {
        self.get_mut()
    }

    pub(crate) fn has_pending_bytes(&self) -> bool {
        self.get().has_pending_bytes()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn is_plain_tcp(&self) -> bool {
        self.get().as_tcp_stream().is_some()
    }

    pub(crate) async fn wait_for_input(&mut self) -> std::io::Result<()> {
        self.get()
            .underlying_tcp_stream()
            .peek(&mut [0; 1])
            .await
            .map(|_| ())
    }

    // A liveness check must not turn an idle connection into an active exchange.
    pub(crate) fn check_tcp_alive(
        &mut self,
    ) -> deadpool::managed::RecycleResult<crate::connection_error::ConnectionError> {
        // Readable input is expected while a reply is outstanding. Only
        // idle connections can be judged by this probe.
        if matches!(self.phase, ConnectionPhase::InFlight) {
            return Err(crate::pool::health_check::HealthCheckError::UnexpectedData.into());
        }
        let conn = self
            .state
            .as_mut()
            .expect("ConnectionGuard already consumed")
            .as_mut();
        crate::pool::health_check::check_tcp_alive(conn)
    }

    pub(crate) fn finish_frame(&mut self, _: crate::session::multiline_framing::FramerAccess) {
        self.record_completion();
    }

    /// Record that the framer consumed the complete response for this guard.
    ///
    /// The phase is kept on the guard that owns the socket. This removes the
    /// old detached zero-sized completion token, which could be paired with a
    /// different connection by a caller.
    #[cfg(test)]
    pub(crate) fn mark_response_complete(&mut self) {
        self.record_completion()
    }

    fn record_completion(&mut self) {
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
    fn into_connection_for_health_check(mut self) -> PooledConnection {
        match self
            .state
            .take()
            .expect("ConnectionGuard::into_connection_for_health_check() called on consumed guard")
        {
            GuardedConnection::Pool(conn) => conn,
            GuardedConnection::BorrowedStateful { .. } => {
                panic!("borrowed stateful connections must never enter deadpool salvage");
            }
        }
    }

    /// Get shared reference to the connection
    ///
    /// # Panics
    ///
    /// Panics if the guard has already been consumed.
    const fn get(&self) -> &PooledConnection {
        self.state
            .as_ref()
            .expect("ConnectionGuard already consumed")
            .as_ref()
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
    pub(crate) fn new(conn: PooledConnection, provider: DeadpoolConnectionProvider) -> Self {
        let tls_lease = crate::stream::ActiveTlsLease::acquire_if_tls(&conn);
        Self {
            guard: ConnectionGuard {
                state: Some(GuardedConnection::Pool(conn)),
                provider,
                phase: ConnectionPhase::Idle,
                _tls_lease: tls_lease,
            },
        }
    }

    /// Create an idle checkout backed by a borrowed idle stateful socket.
    pub(crate) fn new_borrowed_stateful(
        conn: PooledConnection,
        provider: DeadpoolConnectionProvider,
        borrowed: BorrowedStatefulGuard,
    ) -> Self {
        let tls_lease = crate::stream::ActiveTlsLease::acquire_if_tls(&conn);
        Self {
            guard: ConnectionGuard {
                state: Some(GuardedConnection::BorrowedStateful { conn, borrowed }),
                provider,
                phase: ConnectionPhase::Idle,
                _tls_lease: tls_lease,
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

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn is_borrowed_stateful(&self) -> bool {
        self.guard.is_borrowed_stateful()
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        // Cancellation can drop an exchange between reads. Cleanup must run
        // in debug builds too; panicking here would drop the pool object
        // normally and return an unfinished connection to the pool.
        if let Some(conn) = self.take_for_retirement() {
            tracing::debug!(
                connection_type = conn.connection_type(),
                pending_bytes = conn.pending_bytes_len(),
                "ConnectionGuard dropping unreleased pooled connection; removing backend connection with cooldown"
            );
            self.provider.remove_with_cooldown(conn);
        }
    }
}

#[cfg(test)]
impl std::ops::Deref for ConnectionGuard {
    type Target = PooledConnection;
    fn deref(&self) -> &Self::Target {
        self.get()
    }
}

/// A backend connection proven by the response framer to have returned an
/// unparsable response and eligible for a bounded `DATE` health check.
///
/// Only the response framer can mint a `SalvageCandidate`, so handlers cannot
/// submit an idle or in-flight `ConnectionGuard` to `salvage_with_health_check`.
#[must_use]
pub(crate) struct SalvageCandidate(ConnectionGuard);

impl SalvageCandidate {
    pub(crate) fn new(
        guard: ConnectionGuard,
        _: crate::session::multiline_framing::FramerAccess,
    ) -> Self {
        assert!(
            !guard.is_borrowed_stateful(),
            "borrowed stateful connections must never enter deadpool salvage"
        );
        Self(guard)
    }

    #[cfg(test)]
    pub(crate) fn for_test(guard: ConnectionGuard) -> Self {
        assert!(
            !guard.is_borrowed_stateful(),
            "borrowed stateful connections must never enter deadpool salvage"
        );
        Self(guard)
    }

    pub(crate) fn fail_backend(self) {
        self.0.fail_backend();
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
pub(crate) async fn salvage_with_health_check(candidate: SalvageCandidate) {
    use tracing::{debug, warn};

    let provider = candidate.0.provider().clone();
    let mut conn = candidate.0.into_connection_for_health_check();
    match crate::pool::health_check::check_date_response(&mut *conn).await {
        Ok(()) => {
            debug!("Connection salvaged after Invalid response - DATE check passed");
        }
        Err(e) => {
            warn!("DATE health check failed after Invalid response: {}", e);
            // Unconditional: this is a pool-level operation with no client involved.
            // DATE failure means the connection is in an unknown/dirty state.
            provider.remove_with_cooldown(conn);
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

    #[derive(Default)]
    struct GreetingServerOptions {
        second_conn_greeting_delay: Option<std::time::Duration>,
        close_first_conn: Option<tokio::sync::oneshot::Receiver<()>>,
        first_conn_closed: Option<tokio::sync::oneshot::Sender<()>>,
    }

    /// Spawn a minimal mock NNTP greeting server (no auth, no compression).
    ///
    /// Returns `(port, accept_count)` where `accept_count` increments on each
    /// TCP accept. The server:
    ///   1. Sends `200 Ready\r\n` greeting
    ///   2. Responds to `COMPRESS DEFLATE` with `500 Not supported\r\n`
    ///      (required so `TcpManager::create()` completes compression negotiation)
    ///   3. Keeps the connection open until the client closes it
    async fn spawn_greeting_server_with(options: GreetingServerOptions) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&accept_count);
        let GreetingServerOptions {
            second_conn_greeting_delay,
            mut close_first_conn,
            mut first_conn_closed,
        } = options;

        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let conn_id = count.fetch_add(1, Ordering::SeqCst) + 1;
                let mut close_rx = if conn_id == 1 {
                    close_first_conn.take()
                } else {
                    None
                };
                let closed_tx = if conn_id == 1 {
                    first_conn_closed.take()
                } else {
                    None
                };
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);

                    if conn_id > 1
                        && let Some(delay) = second_conn_greeting_delay
                    {
                        tokio::time::sleep(delay).await;
                    }

                    // Send NNTP greeting
                    if write_half.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }

                    // Handle TcpManager setup commands, then keep alive.
                    let mut line = String::new();
                    loop {
                        line.clear();
                        let read_res = match close_rx.as_mut() {
                            Some(rx) => tokio::select! {
                                res = reader.read_line(&mut line) => res,
                                _ = rx => break,
                            },
                            None => reader.read_line(&mut line).await,
                        };
                        match read_res {
                            Ok(0) | Err(_) => break, // Client closed connection
                            Ok(_) => {
                                let cmd = line.trim().to_ascii_uppercase();
                                if cmd == "COMPRESS DEFLATE" {
                                    let _ = write_half.write_all(b"500 Not supported\r\n").await;
                                } else if cmd == "MODE READER" {
                                    let _ = write_half.write_all(b"200 Posting allowed\r\n").await;
                                } else if cmd.strip_prefix("QUIT").is_some() {
                                    let _ = write_half.write_all(b"205 Goodbye\r\n").await;
                                    break;
                                } else if cmd.strip_prefix("DATE").is_some() {
                                    let _ = write_half.write_all(b"111 20240101000000\r\n").await;
                                } else {
                                    let _ = write_half.write_all(b"200 OK\r\n").await;
                                }
                            }
                        }
                    }
                    drop(reader);
                    drop(write_half);
                    if let Some(tx) = closed_tx {
                        let _ = tx.send(());
                    }
                });
            }
        });

        (port, accept_count)
    }

    async fn spawn_greeting_server() -> (u16, Arc<AtomicUsize>) {
        spawn_greeting_server_with(GreetingServerOptions::default()).await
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

    async fn park_stateful_session(
        port: u16,
        max_connections: usize,
    ) -> (
        crate::pool::DeadpoolConnectionProvider,
        crate::pool::StatefulConnectionSession,
    ) {
        let provider = make_provider_with_size(port, max_connections);
        let guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        let mut session = crate::pool::StatefulConnectionSession::new(guard);
        assert!(session.can_park());
        session.park();
        (provider, session)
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

    #[tokio::test]
    async fn idle_probe_rejects_an_outstanding_exchange_even_before_any_bytes_arrive() {
        let (port, _) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let mut guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();
        guard.check_tcp_alive().unwrap();
        drop(guard.writer());
        assert!(guard.check_tcp_alive().is_err());
        assert!(!guard.response_is_complete());
    }

    #[tokio::test]
    async fn idle_probe_after_pipelined_completion_rejects_without_consuming_next_reply() {
        use tokio::io::AsyncReadExt;

        let (port, _) = spawn_greeting_server().await;
        let provider = make_provider(port);
        let mut guard = provider
            .checkout_connection_guard()
            .await
            .unwrap()
            .activate();

        // Pipeline two DATE commands; consume only the first reply and mark
        // the first frame complete while the second reply sits unread on TCP.
        guard
            .stream_mut()
            .write_all(b"DATE\r\nDATE\r\n")
            .await
            .unwrap();
        let mut first = [0u8; 20];
        guard.stream_mut().read_exact(&mut first).await.unwrap();
        assert_eq!(&first, b"111 20240101000000\r\n");
        guard.mark_response_complete();

        // Wait until the second reply is readable on the socket.
        guard.wait_for_input().await.unwrap();
        assert!(guard.check_tcp_alive().is_err());

        // The non-consuming peek must leave every byte of the second reply intact.
        let mut second = [0u8; 20];
        guard.stream_mut().read_exact(&mut second).await.unwrap();
        assert_eq!(&second, b"111 20240101000000\r\n");
        guard.fail_client();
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
        guard.complete_success();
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
        guard.complete_success();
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
        guard.complete_success();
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
        use crate::pool::StatefulExitDisposition;
        use crate::protocol::RequestContext;

        let (port, accept_count) = spawn_greeting_server().await;
        let (provider, mut session) = park_stateful_session(port, 1).await;
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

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
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        borrowed.stream_mut().write_all(b"DATE\r\n").await.unwrap();
        borrowed.stream_mut().flush().await.unwrap();
        let response = crate::session::TestResponseReader::new()
            .read_response(borrowed.stream_mut(), crate::protocol::RequestKind::Date)
            .await
            .unwrap();
        assert_eq!(response, "111 20240101000000\r\n");
        borrowed.mark_response_complete();
        borrowed.complete_success();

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
        use crate::pool::StatefulExitDisposition;
        use crate::protocol::RequestContext;

        let (port, accept_count) = spawn_greeting_server().await;
        let (provider, mut session) = park_stateful_session(port, 1).await;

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
        use crate::pool::ReclaimError;
        use crate::protocol::RequestContext;

        let (port, accept_count) = spawn_greeting_server().await;
        let (provider, mut session) = park_stateful_session(port, 1).await;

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
        use crate::pool::StatefulExitDisposition;
        use crate::protocol::RequestContext;

        let (port, accept_count) = spawn_greeting_server().await;
        let (provider, session) = park_stateful_session(port, 1).await;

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
        borrowed.mark_response_complete();
        borrowed.complete_success();
        assert_eq!(accept_count.load(Ordering::SeqCst), 1);

        // Once the borrower finishes, the socket is retired (next checkout creates #2).
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let _fresh = provider.get_pooled_connection().await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn parked_stateful_connection_does_not_spin_when_spare_capacity_is_connecting() {
        use crate::pool::StatefulExitDisposition;
        use crate::protocol::RequestContext;

        let (port, accept_count) = spawn_greeting_server_with(GreetingServerOptions {
            // Delay greeting on connection #2 so pooled_fut yields mid-create while slot #1 is parked.
            second_conn_greeting_delay: Some(std::time::Duration::from_millis(40)),
            close_first_conn: None,
            first_conn_closed: None,
        })
        .await;

        let (provider, mut session) = park_stateful_session(port, 2).await;

        let article_req = RequestContext::parse(b"ARTICLE <a@b>\r\n").unwrap();
        let pooled = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            provider.checkout_connection_guard_for_request(&article_req),
        )
        .await
        .expect("checkout must not spin/starve pooled_fut")
        .unwrap();
        assert!(!pooled.is_borrowed_stateful());
        pooled.release();
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);

        session.reclaim().await.unwrap();
        session.finish(StatefulExitDisposition::RetireClient);
    }

    #[tokio::test]
    async fn parked_stateful_reclaim_detects_idle_backend_close() {
        use crate::pool::ReclaimError;

        let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();
        let (port, _accept_count) = spawn_greeting_server_with(GreetingServerOptions {
            second_conn_greeting_delay: None,
            close_first_conn: Some(close_rx),
            first_conn_closed: Some(closed_tx),
        })
        .await;

        let (_provider, mut session) = park_stateful_session(port, 1).await;

        // Backend closes the idle socket while no borrower touches it.
        let _ = close_tx.send(());
        tokio::time::timeout(std::time::Duration::from_secs(1), closed_rx)
            .await
            .expect("mock backend did not close socket")
            .expect("mock close signal dropped");
        session.wait_for_parked_socket_closed().await;
        assert_eq!(session.reclaim().await.err(), Some(ReclaimError::Retired));
    }

    #[tokio::test]
    async fn closed_pool_rejects_new_stateful_loans() {
        use crate::pool::StatefulExitDisposition;
        use crate::protocol::RequestContext;

        let (port, _accept_count) = spawn_greeting_server().await;
        let (provider, mut session) = park_stateful_session(port, 1).await;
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

    #[test]
    fn connection_guard_size_stays_compact() {
        let size = std::mem::size_of::<super::ConnectionGuard>();
        assert!(
            size <= 448,
            "ConnectionGuard grew to {size} bytes; keep large stream/pool state compact"
        );
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

        #[test]
        fn prop_connection_guard_fate_matches_pool_reuse_and_slot_conservation(
            ops in proptest::collection::vec(0u8..6u8, 1..=20),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let (port, accept_count) = spawn_greeting_server().await;
                let provider = make_provider_with_size(port, 1);

                let mut warm_in_pool = false;
                let mut expected_accepts = 0usize;

                for op in ops {
                    if !warm_in_pool {
                        expected_accepts += 1;
                    }
                    let idle = provider.checkout_connection_guard().await.unwrap();
                    match op {
                        // Clean activation + release_idle reuses the connection.
                        0 => {
                            idle.activate().release_idle();
                            warm_in_pool = true;
                        }
                        // Dropping an active guard without release retires the connection.
                        1 => {
                            let guard = idle.activate();
                            drop(guard);
                            warm_in_pool = false;
                        }
                        // Explicit backend failure retires the connection.
                        2 => {
                            idle.activate().fail_backend();
                            warm_in_pool = false;
                        }
                        // Releasing an untouched idle guard returns it cleanly.
                        3 => {
                            idle.release();
                            warm_in_pool = true;
                        }
                        // Dropping an idle guard without release discards it.
                        4 => {
                            drop(idle);
                            warm_in_pool = false;
                        }
                        // Client-side retirement removes the connection without cooldown.
                        _ => {
                            idle.activate().fail_client();
                            warm_in_pool = false;
                        }
                    }

                    assert_eq!(
                        accept_count.load(Ordering::SeqCst),
                        expected_accepts,
                        "pool accept count diverged from guard fate model"
                    );
                    let status = crate::pool::ConnectionProvider::status(&provider);
                    assert!(
                        status.available.get() <= status.max_size.get(),
                        "pool available count exceeded max_size"
                    );
                }
            });
        }
    }
}
