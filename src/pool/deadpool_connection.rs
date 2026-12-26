//! Core TCP connection manager for deadpool
//!
//! This module provides the `TcpManager` struct which handles the low-level
//! creation of optimized TCP/TLS connections to NNTP servers.

use deadpool::managed;
use hickory_resolver::TokioResolver;
use hickory_resolver::config::{ResolveHosts, ResolverConfig};
use hickory_resolver::net::NetError;
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::rr::RecordType;
use smallvec::SmallVec;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::OnceCell;

use crate::connection_error::ConnectionError;
use crate::protocol::{RequestContext, authinfo_pass, authinfo_user};
use crate::stream::ConnectionStream;
use crate::tls::{TlsConfig, TlsManager, TlsPolicy};

/// Shared slot ledger coordinating `live`, `in_setup`, `cooling`, and `target_max_size`.
#[derive(Debug)]
struct SlotTrackerState {
    target_max_size: usize,
    active_cooldowns: usize,
    checked_out_leases: usize,
    in_setup: usize,
    live: usize,
    retiring: usize,
    notify_revision: u64,
}

impl SlotTrackerState {
    const fn effective_max_size(&self) -> usize {
        if self.target_max_size == 0 {
            0
        } else {
            let reduced = self.target_max_size.saturating_sub(self.active_cooldowns);
            if reduced == 0 { 1 } else { reduced }
        }
    }

    const fn can_acquire_lease(&self) -> bool {
        let effective = self.effective_max_size();
        self.checked_out_leases < effective && self.live + self.in_setup <= effective
    }
}

/// Live, setup, cooldown, and target-capacity accounting shared between
/// `TcpManager` and `DeadpoolConnectionProvider`.
pub(crate) struct PoolSlotTracker {
    state: std::sync::Mutex<SlotTrackerState>,
    /// Serializes return/retirement decisions with deadpool's internal queue so a
    /// concurrent normal return cannot be discarded before a claimed retirement calls `Object::take`.
    return_lock: std::sync::Mutex<()>,
    pub(crate) idle: tokio::sync::Notify,
    notify: tokio::sync::Notify,
    epoch: tokio::time::Instant,
    #[cfg(test)]
    after_claim_hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl std::fmt::Debug for PoolSlotTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PoolSlotTracker")
            .field("state", &self.state)
            .field("epoch", &self.epoch)
            .finish()
    }
}

impl PoolSlotTracker {
    pub(crate) fn new(target_max_size: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(SlotTrackerState {
                target_max_size,
                active_cooldowns: 0,
                checked_out_leases: 0,
                in_setup: 0,
                live: 0,
                retiring: 0,
                notify_revision: 0,
            }),
            return_lock: std::sync::Mutex::new(()),
            idle: tokio::sync::Notify::new(),
            notify: tokio::sync::Notify::new(),
            epoch: tokio::time::Instant::now(),
            #[cfg(test)]
            after_claim_hook: std::sync::Mutex::new(None),
        }
    }

    fn lock_return(&self) -> std::sync::MutexGuard<'_, ()> {
        self.return_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn set_after_claim_hook(&self, hook: impl FnOnce() + Send + 'static) {
        *self
            .after_claim_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Box::new(hook));
    }

    #[cfg(test)]
    fn take_after_claim_hook(&self) -> Option<Box<dyn FnOnce() + Send>> {
        self.after_claim_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SlotTrackerState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn notify_one(&self) {
        self.notify.notify_one();
    }

    pub(crate) fn notify_waiters(&self) {
        self.notify.notify_waiters();
    }

    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    pub(crate) fn try_acquire_lease(self: &Arc<Self>) -> Option<CheckoutLease> {
        let mut state = self.lock_state();
        if state.can_acquire_lease() {
            state.checked_out_leases += 1;
            Some(CheckoutLease(Arc::clone(self)))
        } else {
            None
        }
    }

    pub(crate) fn try_acquire_spare_lease(
        self: &Arc<Self>,
        reserve: usize,
    ) -> Option<CheckoutLease> {
        let mut state = self.lock_state();
        let idle = state.live.saturating_sub(state.checked_out_leases);
        if state.can_acquire_lease() && idle > reserve {
            state.checked_out_leases += 1;
            Some(CheckoutLease(Arc::clone(self)))
        } else {
            None
        }
    }

    pub(crate) fn try_reserve_setup(self: &Arc<Self>) -> Option<InSetupGuard> {
        let mut state = self.lock_state();
        let effective = state.effective_max_size();
        if state.live + state.in_setup < effective {
            state.in_setup += 1;
            Some(InSetupGuard {
                tracker: Arc::clone(self),
                armed: true,
            })
        } else {
            None
        }
    }

    pub(crate) fn try_claim_retirement(self: &Arc<Self>) -> Option<RetirementReservation> {
        let mut state = self.lock_state();
        if state.live + state.in_setup > state.effective_max_size().saturating_add(state.retiring) {
            state.retiring += 1;
            Some(RetirementReservation {
                tracker: Arc::clone(self),
                armed: true,
            })
        } else {
            None
        }
    }

    pub(crate) fn set_target_max_size(&self, new_target: usize) -> usize {
        let mut state = self.lock_state();
        state.target_max_size = new_target;
        state.notify_revision = state.notify_revision.wrapping_add(1);
        state.effective_max_size()
    }

    pub(crate) fn excess_over_effective(&self, effective: usize) -> usize {
        let state = self.lock_state();
        (state.live + state.in_setup).saturating_sub(effective.saturating_add(state.retiring))
    }

    pub(crate) fn revision(&self) -> u64 {
        self.lock_state().notify_revision
    }

    pub(crate) fn try_begin_cooldown(&self) -> Option<(usize, usize, usize)> {
        let mut state = self.lock_state();
        let max_reduction = state.target_max_size / 2;
        if state.active_cooldowns >= max_reduction {
            return None;
        }
        state.active_cooldowns += 1;
        let new_max = state.effective_max_size();
        Some((new_max, state.active_cooldowns, state.target_max_size))
    }

    pub(crate) fn finish_cooldown(&self) -> (usize, usize) {
        let mut state = self.lock_state();
        state.active_cooldowns = state.active_cooldowns.saturating_sub(1);
        state.notify_revision = state.notify_revision.wrapping_add(1);
        (state.effective_max_size(), state.active_cooldowns)
    }

    pub(crate) fn snapshot(&self) -> (usize, usize, usize, usize, usize) {
        let state = self.lock_state();
        (
            state.live,
            state.in_setup,
            state.active_cooldowns,
            state.target_max_size,
            state.effective_max_size(),
        )
    }

    pub(crate) fn effective_max_size(&self) -> usize {
        self.lock_state().effective_max_size()
    }
}

#[derive(Debug)]
pub(crate) struct CheckoutLease(Arc<PoolSlotTracker>);

impl Drop for CheckoutLease {
    fn drop(&mut self) {
        {
            let mut state = self.0.lock_state();
            state.checked_out_leases = state.checked_out_leases.saturating_sub(1);
            state.notify_revision = state.notify_revision.wrapping_add(1);
        }
        self.0.notify_one();
        self.0.idle.notify_one();
    }
}

/// Coordinates concurrent excess-connection retirement so at most `excess` droppers retire sockets.
#[derive(Debug)]
pub(crate) struct RetirementReservation {
    tracker: Arc<PoolSlotTracker>,
    armed: bool,
}

impl RetirementReservation {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for RetirementReservation {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self.tracker.lock_state();
            state.retiring = state.retiring.saturating_sub(1);
        }
    }
}

#[derive(Debug)]
struct LiveConnectionRelease {
    _addr: Option<AddrLiveGuard>,
    tracker: Arc<PoolSlotTracker>,
    last_exchange_nanos: AtomicU64,
    retired: AtomicBool,
}

impl Drop for LiveConnectionRelease {
    fn drop(&mut self) {
        {
            let mut state = self.tracker.lock_state();
            state.live = state.live.saturating_sub(1);
            if self.retired.load(Ordering::Acquire) {
                state.retiring = state.retiring.saturating_sub(1);
            }
            state.notify_revision = state.notify_revision.wrapping_add(1);
        }
        self.tracker.notify_one();
    }
}

#[derive(Debug)]
struct LiveConnectionGuard(Arc<LiveConnectionRelease>);

const DEFAULT_ADDR_COOLDOWN: Duration = Duration::from_secs(30);
/// Default cooldown window between canary reconnect probes after a backend `482`
/// capacity refusal. Keeps excess concurrent dials coalesced without starving
/// existing healthy pooled connections.
pub(crate) const DEFAULT_CAPACITY_LIMIT_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub(crate) struct CapacityGateSnapshot {
    pub(crate) active: bool,
    pub(crate) blocked_until: Option<tokio::time::Instant>,
    pub(crate) canary_in_flight: bool,
}

#[derive(Debug)]
struct CapacityLimitState {
    blocked_until: Option<tokio::time::Instant>,
    canary_token: Option<u64>,
    next_canary_token: u64,
    refusal_gen: u64,
    last_response: String,
}

/// Coalesces excess dial attempts after a backend `482` connection-limit error
/// into one bounded periodic canary probe while preserving idle/healthy leases.
#[derive(Debug)]
pub(crate) struct CapacityLimitGate {
    active: AtomicBool,
    cooldown: Duration,
    state: Mutex<CapacityLimitState>,
    notify: tokio::sync::Notify,
}

impl CapacityLimitGate {
    pub(crate) fn new(cooldown: Duration) -> Self {
        Self {
            active: AtomicBool::new(false),
            cooldown,
            state: Mutex::new(CapacityLimitState {
                blocked_until: None,
                canary_token: None,
                next_canary_token: 0,
                refusal_gen: 0,
                last_response: String::new(),
            }),
            notify: tokio::sync::Notify::new(),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, CapacityLimitState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    pub(crate) fn notify_waiters(&self) {
        self.notify.notify_waiters();
    }

    pub(crate) fn snapshot(&self) -> CapacityGateSnapshot {
        if !self.active.load(Ordering::Acquire) {
            return CapacityGateSnapshot {
                active: false,
                blocked_until: None,
                canary_in_flight: false,
            };
        }
        let state = self.lock_state();
        CapacityGateSnapshot {
            active: self.active.load(Ordering::Acquire),
            blocked_until: state.blocked_until,
            canary_in_flight: state.canary_token.is_some(),
        }
    }

    pub(crate) fn begin_setup(
        self: &Arc<Self>,
        backend: &str,
    ) -> Result<Option<CapacityCanaryGuard>, ConnectionError> {
        // Fast path avoids locking when no backend 482 refusal is active.
        if !self.active.load(Ordering::Acquire) {
            return Ok(None);
        }
        let now = tokio::time::Instant::now();
        let mut state = self.lock_state();
        if !self.active.load(Ordering::Acquire) {
            return Ok(None);
        }
        if state.canary_token.is_some() || state.blocked_until.is_some_and(|until| now < until) {
            return Err(ConnectionError::ConnectionLimitExceeded {
                backend: backend.to_string(),
                response: state.last_response.clone(),
            });
        }
        let token = state.next_canary_token;
        state.next_canary_token = state.next_canary_token.wrapping_add(1);
        state.canary_token = Some(token);
        let refusal_gen = state.refusal_gen;
        Ok(Some(CapacityCanaryGuard {
            gate: Arc::clone(self),
            token,
            refusal_gen,
            armed: true,
        }))
    }

    pub(crate) fn record_limit_exceeded(&self, response: String) {
        let now = tokio::time::Instant::now();
        {
            let mut state = self.lock_state();
            state.blocked_until = Some(now + self.cooldown);
            state.refusal_gen = state.refusal_gen.wrapping_add(1);
            state.last_response = response;
            self.active.store(true, Ordering::Release);
        }
        self.notify.notify_waiters();
    }
}

#[derive(Debug)]
pub(crate) struct CapacityCanaryGuard {
    gate: Arc<CapacityLimitGate>,
    token: u64,
    refusal_gen: u64,
    armed: bool,
}

impl CapacityCanaryGuard {
    fn succeed(mut self) {
        self.armed = false;
        let changed = {
            let mut state = self.gate.lock_state();
            let cleared_canary = if state.canary_token == Some(self.token) {
                state.canary_token = None;
                true
            } else {
                false
            };
            let cleared_refusal = if state.refusal_gen == self.refusal_gen {
                state.blocked_until = None;
                state.last_response.clear();
                self.gate.active.store(false, Ordering::Release);
                true
            } else {
                false
            };
            cleared_canary || cleared_refusal
        };
        if changed {
            self.gate.notify.notify_waiters();
        }
    }

    fn fail_limit_exceeded(mut self, response: String) {
        self.armed = false;
        let now = tokio::time::Instant::now();
        {
            let mut state = self.gate.lock_state();
            if state.canary_token == Some(self.token) {
                state.canary_token = None;
            }
            state.blocked_until = Some(now + self.gate.cooldown);
            state.refusal_gen = state.refusal_gen.wrapping_add(1);
            state.last_response = response;
            self.gate.active.store(true, Ordering::Release);
        }
        self.gate.notify.notify_waiters();
    }
}

impl Drop for CapacityCanaryGuard {
    fn drop(&mut self) {
        if self.armed {
            let cleared = {
                let mut state = self.gate.lock_state();
                if state.canary_token == Some(self.token) {
                    state.canary_token = None;
                    true
                } else {
                    false
                }
            };
            if cleared {
                self.gate.notify.notify_waiters();
            }
        }
    }
}

/// Default initial backoff after an auth, greeting, or non-capacity setup refusal.
const DEFAULT_SETUP_REFUSAL_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
/// Upper bound on exponential backoff for repeated setup refusals.
const DEFAULT_SETUP_REFUSAL_MAX_BACKOFF: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
enum SetupRefusalSummary {
    AuthenticationFailed {
        response: String,
    },
    PasswordRequired,
    UnexpectedAuthResponse {
        response: String,
    },
    InvalidGreeting {
        greeting: String,
    },
    ServiceUnavailable {
        stage: crate::connection_error::SetupRefusalStage,
        response: String,
    },
    SetupRejected {
        stage: crate::connection_error::SetupRefusalStage,
        response: String,
    },
    CompressionRequired {
        response: String,
    },
}

impl SetupRefusalSummary {
    fn from_error(err: &ConnectionError) -> Option<Self> {
        match err {
            ConnectionError::AuthenticationFailed { response, .. } => {
                Some(Self::AuthenticationFailed {
                    response: response.clone(),
                })
            }
            ConnectionError::PasswordRequired { .. } => Some(Self::PasswordRequired),
            ConnectionError::UnexpectedAuthResponse { response, .. } => {
                Some(Self::UnexpectedAuthResponse {
                    response: response.clone(),
                })
            }
            ConnectionError::InvalidGreeting { greeting, .. } => Some(Self::InvalidGreeting {
                greeting: greeting.clone(),
            }),
            ConnectionError::ServiceUnavailable {
                stage, response, ..
            } => Some(Self::ServiceUnavailable {
                stage: *stage,
                response: response.clone(),
            }),
            ConnectionError::SetupRejected {
                stage, response, ..
            } => Some(Self::SetupRejected {
                stage: *stage,
                response: response.clone(),
            }),
            ConnectionError::CompressionRequired { response, .. } => {
                Some(Self::CompressionRequired {
                    response: response.clone(),
                })
            }
            _ => None,
        }
    }

    fn to_error(&self, backend: &str) -> ConnectionError {
        match self {
            Self::AuthenticationFailed { response } => ConnectionError::AuthenticationFailed {
                backend: backend.to_string(),
                response: response.clone(),
            },
            Self::PasswordRequired => ConnectionError::PasswordRequired {
                backend: backend.to_string(),
            },
            Self::UnexpectedAuthResponse { response } => ConnectionError::UnexpectedAuthResponse {
                backend: backend.to_string(),
                response: response.clone(),
            },
            Self::InvalidGreeting { greeting } => ConnectionError::InvalidGreeting {
                backend: backend.to_string(),
                greeting: greeting.clone(),
            },
            Self::ServiceUnavailable { stage, response } => ConnectionError::ServiceUnavailable {
                backend: backend.to_string(),
                stage: *stage,
                response: response.clone(),
            },
            Self::SetupRejected { stage, response } => ConnectionError::SetupRejected {
                backend: backend.to_string(),
                stage: *stage,
                response: response.clone(),
            },
            Self::CompressionRequired { response } => ConnectionError::CompressionRequired {
                backend: backend.to_string(),
                response: response.clone(),
            },
        }
    }
}

#[derive(Debug)]
struct SetupRefusalState {
    blocked_until: Option<tokio::time::Instant>,
    consecutive_failures: u32,
    canary_token: Option<u64>,
    next_canary_token: u64,
    refusal_gen: u64,
    last_summary: Option<SetupRefusalSummary>,
}

/// Applies bounded exponential backoff after auth, greeting, or non-capacity
/// setup refusals so misconfigured credentials or refusing backends do not
/// trigger per-request redial storms.
#[derive(Debug)]
pub(crate) struct SetupRefusalGate {
    active: AtomicBool,
    initial_backoff: Duration,
    max_backoff: Duration,
    state: Mutex<SetupRefusalState>,
}

impl SetupRefusalGate {
    pub(crate) fn new(initial_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            active: AtomicBool::new(false),
            initial_backoff,
            max_backoff,
            state: Mutex::new(SetupRefusalState {
                blocked_until: None,
                consecutive_failures: 0,
                canary_token: None,
                next_canary_token: 0,
                refusal_gen: 0,
                last_summary: None,
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SetupRefusalState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn backoff_window_for_failures(&self, consecutive_failures: u32) -> (Duration, Duration) {
        let shift = consecutive_failures.saturating_sub(1).min(16);
        let multiplier = 1u32 << shift;
        let ceiling = self
            .initial_backoff
            .saturating_mul(multiplier)
            .min(self.max_backoff);
        (ceiling / 2, ceiling)
    }

    fn backoff_for_failures(&self, consecutive_failures: u32) -> Duration {
        let (min_delay, max_delay) = self.backoff_window_for_failures(consecutive_failures);
        let min_ms = u64::try_from(min_delay.as_millis()).unwrap_or(u64::MAX);
        let max_ms = u64::try_from(max_delay.as_millis()).unwrap_or(u64::MAX);
        if max_ms <= min_ms {
            return max_delay;
        }
        // Equal jitter ([ceiling/2, ceiling]) avoids thundering-herd retries
        // across workers while keeping a minimum quiet period on refusing backends.
        use rand::RngExt as _;
        let mut rng = rand::rng();
        Duration::from_millis(rng.random_range(min_ms..=max_ms))
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> CapacityGateSnapshot {
        if !self.active.load(Ordering::Acquire) {
            return CapacityGateSnapshot {
                active: false,
                blocked_until: None,
                canary_in_flight: false,
            };
        }
        let state = self.lock_state();
        CapacityGateSnapshot {
            active: self.active.load(Ordering::Acquire),
            blocked_until: state.blocked_until,
            canary_in_flight: state.canary_token.is_some(),
        }
    }

    fn begin_setup(
        self: &Arc<Self>,
        backend: &str,
    ) -> Result<Option<SetupRefusalCanaryGuard>, ConnectionError> {
        if !self.active.load(Ordering::Acquire) {
            return Ok(None);
        }
        let now = tokio::time::Instant::now();
        let mut state = self.lock_state();
        if !self.active.load(Ordering::Acquire) {
            return Ok(None);
        }
        if state.canary_token.is_some() || state.blocked_until.is_some_and(|until| now < until) {
            let err = state.last_summary.as_ref().map_or_else(
                || ConnectionError::ServiceUnavailable {
                    backend: backend.to_string(),
                    stage: crate::connection_error::SetupRefusalStage::Greeting,
                    response: "setup refusal backoff active".to_string(),
                },
                |summary| summary.to_error(backend),
            );
            return Err(err);
        }
        let token = state.next_canary_token;
        state.next_canary_token = state.next_canary_token.wrapping_add(1);
        state.canary_token = Some(token);
        let refusal_gen = state.refusal_gen;
        Ok(Some(SetupRefusalCanaryGuard {
            gate: Arc::clone(self),
            token,
            refusal_gen,
            armed: true,
        }))
    }

    fn record_refusal(&self, summary: SetupRefusalSummary) {
        let now = tokio::time::Instant::now();
        let mut state = self.lock_state();
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        let delay = self.backoff_for_failures(state.consecutive_failures);
        state.blocked_until = Some(now + delay);
        state.refusal_gen = state.refusal_gen.wrapping_add(1);
        state.last_summary = Some(summary);
        self.active.store(true, Ordering::Release);
    }
}

#[derive(Debug)]
struct SetupRefusalCanaryGuard {
    gate: Arc<SetupRefusalGate>,
    token: u64,
    refusal_gen: u64,
    armed: bool,
}

impl SetupRefusalCanaryGuard {
    fn succeed(mut self) {
        self.armed = false;
        let mut state = self.gate.lock_state();
        if state.canary_token == Some(self.token) {
            state.canary_token = None;
        }
        if state.refusal_gen == self.refusal_gen {
            state.blocked_until = None;
            state.consecutive_failures = 0;
            state.last_summary = None;
            self.gate.active.store(false, Ordering::Release);
        }
    }

    fn fail_refusal(mut self, summary: SetupRefusalSummary) {
        self.armed = false;
        let now = tokio::time::Instant::now();
        let mut state = self.gate.lock_state();
        if state.canary_token == Some(self.token) {
            state.canary_token = None;
        }
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        let delay = self.gate.backoff_for_failures(state.consecutive_failures);
        state.blocked_until = Some(now + delay);
        state.refusal_gen = state.refusal_gen.wrapping_add(1);
        state.last_summary = Some(summary);
        self.gate.active.store(true, Ordering::Release);
    }
}

impl Drop for SetupRefusalCanaryGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self.gate.lock_state();
            if state.canary_token == Some(self.token) {
                state.canary_token = None;
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AddrLoad {
    pub(crate) live: usize,
    pub(crate) in_flight: usize,
    pub(crate) cooldown_until: Option<tokio::time::Instant>,
}

impl AddrLoad {
    #[cfg(test)]
    fn is_cooling_at(self, now: tokio::time::Instant) -> bool {
        self.cooldown_until.is_some_and(|until| until > now)
    }

    const fn total_load(self) -> usize {
        self.live + self.in_flight
    }
}

#[derive(Debug)]
struct AddressBalancerInner {
    active_dns: Vec<SocketAddr>,
    entries: std::collections::HashMap<SocketAddr, AddrLoad>,
}

#[derive(Debug)]
pub(crate) struct AddressBalancer {
    cooldown: Duration,
    inner: Mutex<AddressBalancerInner>,
}

impl AddressBalancer {
    pub(crate) fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            inner: Mutex::new(AddressBalancerInner {
                active_dns: Vec::new(),
                entries: std::collections::HashMap::new(),
            }),
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, AddressBalancerInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn dns_update(&self, addrs: &[SocketAddr]) {
        let now = tokio::time::Instant::now();
        let mut inner = self.lock_inner();
        inner.active_dns = addrs.to_vec();
        // Retain retired addresses while they still have live/in-flight
        // connections or an unexpired cooldown.
        inner.entries.retain(|addr, entry| {
            addrs.contains(addr)
                || entry.live > 0
                || entry.in_flight > 0
                || entry.cooldown_until.is_some_and(|until| until > now)
        });
        for &addr in addrs {
            inner.entries.entry(addr).or_default();
        }
    }

    #[cfg(test)]
    pub(crate) fn select_and_begin_setup(
        self: &Arc<Self>,
        candidates: &[SocketAddr],
        now: tokio::time::Instant,
    ) -> Option<AddrSetupGuard> {
        let excluded: [SocketAddr; 0] = [];
        self.select_and_begin_setup_excluding(candidates, &excluded, now)
    }

    pub(crate) fn select_and_begin_setup_excluding(
        self: &Arc<Self>,
        candidates: &[SocketAddr],
        excluded: &[SocketAddr],
        now: tokio::time::Instant,
    ) -> Option<AddrSetupGuard> {
        let mut available: Vec<SocketAddr> = Vec::with_capacity(candidates.len());
        for &addr in candidates {
            if !excluded.contains(&addr) && !available.contains(&addr) {
                available.push(addr);
            }
        }
        if available.is_empty() {
            return None;
        }

        let mut inner = self.lock_inner();
        let mut healthy: Vec<(SocketAddr, usize)> = Vec::new();
        let mut cooling: Vec<(SocketAddr, tokio::time::Instant, usize)> = Vec::new();

        for &addr in &available {
            let entry = inner.entries.entry(addr).or_default();
            if entry.cooldown_until.is_some_and(|until| until <= now) {
                entry.cooldown_until = None;
            }
            let load = entry.total_load();
            match entry.cooldown_until {
                Some(until) => cooling.push((addr, until, load)),
                None => healthy.push((addr, load)),
            }
        }

        let chosen = if !healthy.is_empty() {
            let min_load = healthy
                .iter()
                .map(|&(_, load)| load)
                .min()
                .expect("healthy is non-empty");
            let tied: Vec<SocketAddr> = healthy
                .into_iter()
                .filter_map(|(addr, load)| (load == min_load).then_some(addr))
                .collect();
            let pick = NEXT_ADDR_START.fetch_add(1, Ordering::Relaxed) % tied.len();
            tied[pick]
        } else {
            let earliest = cooling
                .iter()
                .map(|&(_, until, _)| until)
                .min()
                .expect("available is non-empty");
            let mut min_load = usize::MAX;
            for &(_, until, load) in &cooling {
                if until == earliest && load < min_load {
                    min_load = load;
                }
            }
            let tied: Vec<SocketAddr> = cooling
                .into_iter()
                .filter_map(|(addr, until, load)| {
                    (until == earliest && load == min_load).then_some(addr)
                })
                .collect();
            let pick = NEXT_ADDR_START.fetch_add(1, Ordering::Relaxed) % tied.len();
            tied[pick]
        };

        inner.entries.entry(chosen).or_default().in_flight += 1;
        Some(AddrSetupGuard {
            balancer: Arc::clone(self),
            addr: chosen,
            armed: true,
        })
    }

    fn cool_addr(&self, addr: SocketAddr, now: tokio::time::Instant) {
        let mut inner = self.lock_inner();
        let entry = inner.entries.entry(addr).or_default();
        entry.cooldown_until = Some(now + self.cooldown);
    }

    #[cfg(test)]
    pub(crate) fn addr_load(&self, addr: SocketAddr) -> AddrLoad {
        self.lock_inner()
            .entries
            .get(&addr)
            .copied()
            .unwrap_or_default()
    }
}

#[derive(Debug)]
pub(crate) struct AddrLiveGuard {
    balancer: Arc<AddressBalancer>,
    addr: SocketAddr,
}

impl Drop for AddrLiveGuard {
    fn drop(&mut self) {
        let now = tokio::time::Instant::now();
        let mut inner = self.balancer.lock_inner();
        if let Some(entry) = inner.entries.get_mut(&self.addr) {
            entry.live = entry.live.saturating_sub(1);
        }
        let still_active = inner.active_dns.contains(&self.addr);
        if !still_active
            && inner.entries.get(&self.addr).is_some_and(|e| {
                e.live == 0 && e.in_flight == 0 && e.cooldown_until.is_none_or(|until| until <= now)
            })
        {
            inner.entries.remove(&self.addr);
        }
    }
}

#[derive(Debug)]
pub(crate) struct AddrSetupGuard {
    balancer: Arc<AddressBalancer>,
    addr: SocketAddr,
    armed: bool,
}

impl AddrSetupGuard {
    pub(crate) const fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub(crate) fn into_live(mut self) -> AddrLiveGuard {
        self.armed = false;
        let mut inner = self.balancer.lock_inner();
        let entry = inner.entries.entry(self.addr).or_default();
        entry.in_flight = entry.in_flight.saturating_sub(1);
        entry.live += 1;
        entry.cooldown_until = None;
        AddrLiveGuard {
            balancer: Arc::clone(&self.balancer),
            addr: self.addr,
        }
    }

    fn finish_failed_at(&mut self, now: tokio::time::Instant) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let mut inner = self.balancer.lock_inner();
        let entry = inner.entries.entry(self.addr).or_default();
        entry.in_flight = entry.in_flight.saturating_sub(1);
        entry.cooldown_until = Some(now + self.balancer.cooldown);
    }

    pub(crate) fn fail(mut self) {
        self.finish_failed_at(tokio::time::Instant::now());
    }

    fn finish_cancelled(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let now = tokio::time::Instant::now();
        let mut inner = self.balancer.lock_inner();
        if let Some(entry) = inner.entries.get_mut(&self.addr) {
            entry.in_flight = entry.in_flight.saturating_sub(1);
        }
        let still_active = inner.active_dns.contains(&self.addr);
        if !still_active
            && inner.entries.get(&self.addr).is_some_and(|e| {
                e.live == 0 && e.in_flight == 0 && e.cooldown_until.is_none_or(|until| until <= now)
            })
        {
            inner.entries.remove(&self.addr);
        }
    }
}

impl Drop for AddrSetupGuard {
    fn drop(&mut self) {
        self.finish_cancelled();
    }
}

pub(crate) struct InSetupGuard {
    tracker: Arc<PoolSlotTracker>,
    armed: bool,
}

impl InSetupGuard {
    fn try_into_live(mut self, addr: Option<AddrLiveGuard>) -> Option<LiveConnectionGuard> {
        {
            let mut state = self.tracker.lock_state();
            if state.live + state.in_setup
                > state.effective_max_size().saturating_add(state.retiring)
            {
                return None;
            }
            self.armed = false;
            state.live += 1;
            state.in_setup = state.in_setup.saturating_sub(1);
        }
        let now_nanos = ReadyBackendConnection::offset_nanos_at(
            tokio::time::Instant::now(),
            self.tracker.epoch,
        );
        Some(LiveConnectionGuard(Arc::new(LiveConnectionRelease {
            _addr: addr,
            tracker: Arc::clone(&self.tracker),
            last_exchange_nanos: AtomicU64::new(now_nanos),
            retired: AtomicBool::new(false),
        })))
    }
}

impl Drop for InSetupGuard {
    fn drop(&mut self) {
        if self.armed {
            {
                let mut state = self.tracker.lock_state();
                state.in_setup = state.in_setup.saturating_sub(1);
                state.notify_revision = state.notify_revision.wrapping_add(1);
            }
            self.tracker.notify_one();
        }
    }
}

/// A backend connection that has completed all setup negotiations.
#[derive(Debug)]
pub struct ReadyBackendConnection {
    stream: ConnectionStream,
    live_guard: LiveConnectionGuard,
}

impl ReadyBackendConnection {
    fn offset_nanos_at(now: tokio::time::Instant, epoch: tokio::time::Instant) -> u64 {
        let nanos = now.saturating_duration_since(epoch).as_nanos();
        u64::try_from(nanos).unwrap_or(u64::MAX)
    }

    fn new(stream: ConnectionStream, live_guard: LiveConnectionGuard) -> Self {
        Self { stream, live_guard }
    }

    pub(crate) fn mark_retired_on_drop(&self) {
        self.live_guard.0.retired.store(true, Ordering::Release);
    }

    pub(crate) fn mark_exchange_activity(&mut self) {
        let now_nanos =
            Self::offset_nanos_at(tokio::time::Instant::now(), self.live_guard.0.tracker.epoch);
        self.live_guard
            .0
            .last_exchange_nanos
            .store(now_nanos, Ordering::Relaxed);
    }

    #[must_use]
    pub(crate) fn idle_elapsed_at(&self, now: tokio::time::Instant) -> std::time::Duration {
        let now_nanos = Self::offset_nanos_at(now, self.live_guard.0.tracker.epoch);
        let prev_nanos = self
            .live_guard
            .0
            .last_exchange_nanos
            .load(Ordering::Relaxed);
        std::time::Duration::from_nanos(now_nanos.saturating_sub(prev_nanos))
    }
}

impl std::ops::Deref for ReadyBackendConnection {
    type Target = ConnectionStream;

    fn deref(&self) -> &Self::Target {
        &self.stream
    }
}

impl std::ops::DerefMut for ReadyBackendConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.stream
    }
}

impl tokio::io::AsyncRead for ReadyBackendConnection {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for ReadyBackendConnection {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

/// Type alias for the deadpool connection pool
pub type Pool = managed::Pool<TcpManager>;

/// Guarded pooled connection holding a slot lease and retiring excess sockets on shrink.
#[derive(Debug)]
pub struct PooledConnection {
    inner: Option<managed::Object<TcpManager>>,
    lease: Option<CheckoutLease>,
}

impl PooledConnection {
    pub(crate) fn new(inner: managed::Object<TcpManager>, lease: CheckoutLease) -> Self {
        Self {
            inner: Some(inner),
            lease: Some(lease),
        }
    }

    pub(crate) fn retire(mut self) {
        if let Some(inner) = self.inner.take() {
            let _ = socket2::SockRef::from(inner.underlying_tcp_stream())
                .shutdown(std::net::Shutdown::Both);
            drop(managed::Object::take(inner));
        }
        drop(self.lease.take());
    }
}

impl std::ops::Deref for PooledConnection {
    type Target = ReadyBackendConnection;

    fn deref(&self) -> &Self::Target {
        self.inner
            .as_ref()
            .expect("PooledConnection accessed after retirement")
    }
}

impl std::ops::DerefMut for PooledConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.inner
            .as_mut()
            .expect("PooledConnection accessed after retirement")
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        let mut detached_to_retire = None;
        if let Some(inner) = self.inner.take() {
            let _return_guard = self.lease.as_ref().map(|lease| lease.0.lock_return());
            let retirement = self
                .lease
                .as_ref()
                .and_then(|lease| lease.0.try_claim_retirement());
            if let Some(retirement) = retirement {
                #[cfg(test)]
                if let Some(hook) = self
                    .lease
                    .as_ref()
                    .and_then(|lease| lease.0.take_after_claim_hook())
                {
                    hook();
                }
                let detached = managed::Object::take(inner);
                detached.mark_retired_on_drop();
                retirement.disarm();
                detached_to_retire = Some(detached);
            } else {
                drop(inner);
            }
        }
        if let Some(detached) = detached_to_retire {
            let _ = socket2::SockRef::from(detached.underlying_tcp_stream())
                .shutdown(std::net::Shutdown::Both);
            drop(detached);
        }
        drop(self.lease.take());
    }
}

/// Build a pool whose wait, create, and recycle deadlines match connection setup.
///
/// Deadpool reports those deadlines as distinct timeout kinds. Callers can tell
/// a full pool from a setup timeout instead of treating every failure as an
/// empty pool.
pub(crate) fn try_configured_pool(
    mut manager: TcpManager,
    max_size: usize,
) -> anyhow::Result<Pool> {
    let max_limit = crate::constants::pool::max_pool_connections_limit();
    if max_size > max_limit {
        anyhow::bail!("pool max_size {max_size} exceeds maximum supported pool size ({max_limit})");
    }
    manager.slot_tracker = Arc::new(PoolSlotTracker::new(max_size));
    let limit = crate::constants::timeout::CONNECTION;
    Pool::builder(manager)
        .max_size(max_size)
        .timeouts(managed::Timeouts {
            wait: Some(limit),
            create: Some(limit),
            recycle: Some(limit),
        })
        .runtime(deadpool::Runtime::Tokio1)
        .build()
        .map_err(|e| anyhow::anyhow!("Failed to create connection pool: {e}"))
}

pub(crate) fn configured_pool(manager: TcpManager, max_size: usize) -> Pool {
    try_configured_pool(manager, max_size).expect("Failed to create connection pool")
}

/// Shared DNS resolver. The hosts-file fallback is tried against
/// `/etc/resolv.conf` once more, then left in place.
struct CachedResolver {
    resolver: Arc<TokioResolver>,
    kind: CacheKind,
}

#[derive(Clone, Copy)]
enum CacheKind {
    System,
    HostsPending(Instant),
    HostsFinal,
}

static DNS_RESOLVER: Mutex<Option<CachedResolver>> = Mutex::new(None);
static NEXT_ADDR_START: AtomicUsize = AtomicUsize::new(0);

const RESOLV_CONF_RETRY: Duration = Duration::from_secs(5 * 60);

/// Return the DNS resolver for this lookup.
///
/// Hickory reads `/etc/resolv.conf` for upstream nameservers. When that file
/// is missing, the lookup uses the system hosts file. Five minutes later one
/// lookup tries the system file again. If it is still missing, later lookups
/// stay on the hosts file. A resolver built from `resolv.conf` stays for the
/// process.
fn dns_resolver() -> Result<Arc<TokioResolver>, ConnectionError> {
    if let Some(resolver) = cached_resolver() {
        return Ok(resolver);
    }

    match TokioResolver::builder_tokio() {
        Ok(builder) => {
            let resolver = Arc::new(
                builder
                    .build()
                    .map_err(|error| ConnectionError::dns_resolver_build("global", error))?,
            );
            Ok(store_system_resolver(resolver))
        }
        Err(error) if system_resolv_conf_missing(&error) => {
            let resolver = Arc::new(hosts_file_resolver()?);
            Ok(store_hosts_resolver(resolver))
        }
        Err(error) => Err(ConnectionError::dns_resolver_init("global", error)),
    }
}

fn cached_resolver() -> Option<Arc<TokioResolver>> {
    let cache = resolver_cache();
    let cached = cache.as_ref()?;
    if matches!(cached.kind, CacheKind::HostsPending(retry_at) if Instant::now() >= retry_at) {
        return None;
    }
    Some(Arc::clone(&cached.resolver))
}

fn store_system_resolver(resolver: Arc<TokioResolver>) -> Arc<TokioResolver> {
    let mut cache = resolver_cache();
    if let Some(existing) = cache
        .as_ref()
        .filter(|cached| matches!(cached.kind, CacheKind::System))
    {
        return Arc::clone(&existing.resolver);
    }
    *cache = Some(CachedResolver {
        resolver: Arc::clone(&resolver),
        kind: CacheKind::System,
    });
    resolver
}

fn store_hosts_resolver(resolver: Arc<TokioResolver>) -> Arc<TokioResolver> {
    let mut cache = resolver_cache();
    let now = Instant::now();
    let existing = cache.as_ref().map(|cached| cached.kind);
    let keep_existing = match existing {
        Some(CacheKind::System | CacheKind::HostsFinal) => true,
        Some(CacheKind::HostsPending(retry_at)) => now < retry_at,
        None => false,
    };
    if keep_existing {
        return Arc::clone(
            &cache
                .as_ref()
                .expect("cache entry was just matched")
                .resolver,
        );
    }
    *cache = Some(CachedResolver {
        resolver: Arc::clone(&resolver),
        kind: hosts_cache_after_miss(existing, now, RESOLV_CONF_RETRY),
    });
    resolver
}

fn hosts_cache_after_miss(existing: Option<CacheKind>, now: Instant, delay: Duration) -> CacheKind {
    match existing {
        Some(CacheKind::HostsPending(retry_at)) if now >= retry_at => CacheKind::HostsFinal,
        Some(CacheKind::HostsPending(retry_at)) => CacheKind::HostsPending(retry_at),
        Some(CacheKind::HostsFinal) => CacheKind::HostsFinal,
        Some(CacheKind::System) | None => CacheKind::HostsPending(now + delay),
    }
}

fn resolver_cache() -> std::sync::MutexGuard<'static, Option<CachedResolver>> {
    DNS_RESOLVER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn system_resolv_conf_missing(error: &NetError) -> bool {
    matches!(
        error,
        NetError::Io(io_error) if io_error.kind() == io::ErrorKind::NotFound
    )
}

fn hosts_file_resolver() -> Result<TokioResolver, ConnectionError> {
    let mut builder = TokioResolver::builder_with_config(
        ResolverConfig::from_name_servers(Vec::new()),
        TokioRuntimeProvider::default(),
    );
    builder.options_mut().use_hosts_file = ResolveHosts::Always;
    builder
        .build()
        .map_err(|error| ConnectionError::dns_resolver_build("global", error))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompressionSupport {
    Supported,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompressionProbeOutcome {
    Supported,
    PermanentlyUnsupported,
    TemporarilyUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompressionMode {
    Disabled,
    Auto,
    Required,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CompressionPolicy {
    mode: CompressionMode,
    level: u32,
}

impl CompressionPolicy {
    fn from_raw(mode: Option<bool>, level: Option<u32>) -> Result<Self, ConnectionError> {
        let level = level.unwrap_or(1);
        if level > 9 {
            return Err(ConnectionError::IoError(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("compression level {level} is outside the supported 0-9 range"),
            )));
        }

        Ok(Self {
            mode: match mode {
                Some(false) => CompressionMode::Disabled,
                Some(true) => CompressionMode::Required,
                None => CompressionMode::Auto,
            },
            level,
        })
    }
}

/// Optional settings for [`TcpManager`] construction
///
/// Groups optional parameters (credentials, TLS, compression) to keep
/// the `TcpManager::new()` signature concise.
#[derive(Clone)]
pub struct TcpManagerOptions {
    pub username: Option<String>,
    pub password: Option<String>,
    pub tls_config: Option<TlsConfig>,
    /// TCP receive buffer size for this connection.
    pub recv_buffer_size: usize,
    /// TCP send buffer size for this connection.
    pub send_buffer_size: usize,
    /// Wire compression mode: None = auto-detect, Some(true) = require, Some(false) = disable
    pub compress: Option<bool>,
    /// Compression level (0-9). None = fast (level 1).
    pub compress_level: Option<u32>,
    /// Send MODE READER to the backend before authentication.
    ///
    /// RFC 3977 §5.3: MODE READER switches a transit server to reading mode.
    /// RFC 4643 §2.2: clients MUST NOT send MODE READER after AUTHINFO.
    /// Defaults to `true` — required for reader-capable backends.
    pub send_mode_reader: bool,
    /// Cooldown duration between canary dials after a `482` capacity refusal.
    pub capacity_limit_cooldown: Duration,
}

impl std::fmt::Debug for TcpManagerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpManagerOptions")
            .field("username", &self.username.as_ref().map(|_| "[redacted]"))
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field("tls_config", &self.tls_config)
            .field("recv_buffer_size", &self.recv_buffer_size)
            .field("send_buffer_size", &self.send_buffer_size)
            .field("compress", &self.compress)
            .field("compress_level", &self.compress_level)
            .field("send_mode_reader", &self.send_mode_reader)
            .field("capacity_limit_cooldown", &self.capacity_limit_cooldown)
            .finish()
    }
}

impl Default for TcpManagerOptions {
    fn default() -> Self {
        Self {
            username: None,
            password: None,
            tls_config: None,
            recv_buffer_size: crate::constants::socket::HIGH_THROUGHPUT_RECV_BUFFER,
            send_buffer_size: crate::constants::socket::HIGH_THROUGHPUT_SEND_BUFFER,
            compress: None,
            compress_level: None,
            send_mode_reader: true,
            capacity_limit_cooldown: DEFAULT_CAPACITY_LIMIT_COOLDOWN,
        }
    }
}

/// TCP connection manager for deadpool with cached TLS config
#[derive(Clone)]
pub struct TcpManager {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) name: String,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) tls_policy: TlsPolicy,
    /// Cached TLS manager with pre-loaded certificates (avoids base64 decode overhead)
    pub(crate) tls_manager: Option<Arc<TlsManager>>,
    pub(crate) recv_buffer_size: usize,
    pub(crate) send_buffer_size: usize,
    compression: CompressionPolicy,
    compression_support: Arc<OnceCell<CompressionSupport>>,
    /// Whether to send MODE READER before authentication (RFC 3977 §5.3, RFC 4643 §2.2)
    pub(crate) send_mode_reader: bool,
    pub(crate) slot_tracker: Arc<PoolSlotTracker>,
    pub(crate) address_balancer: Arc<AddressBalancer>,
    pub(crate) capacity_gate: Arc<CapacityLimitGate>,
    pub(crate) refusal_gate: Arc<SetupRefusalGate>,
}

impl std::fmt::Debug for TcpManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpManager")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("name", &self.name)
            .field("username", &self.username.as_ref().map(|_| "[redacted]"))
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field("tls_policy", &self.tls_policy)
            .field("tls_manager", &self.tls_manager.is_some())
            .field("recv_buffer_size", &self.recv_buffer_size)
            .field("send_buffer_size", &self.send_buffer_size)
            .field("compression", &self.compression)
            .field("compression_support", &self.compression_support)
            .field("send_mode_reader", &self.send_mode_reader)
            .field("slot_tracker", &self.slot_tracker)
            .field("address_balancer", &self.address_balancer)
            .field("capacity_gate", &self.capacity_gate)
            .field("refusal_gate", &self.refusal_gate)
            .finish()
    }
}

impl TcpManager {
    fn socket_buffer_size_u32(size: usize, label: &str) -> Result<u32, ConnectionError> {
        u32::try_from(size).map_err(|_| {
            ConnectionError::IoError(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{label} socket buffer size {size} exceeds u32::MAX"),
            ))
        })
    }

    async fn lookup_socket_addrs(&self) -> Result<SmallVec<[SocketAddr; 4]>, ConnectionError> {
        if let Ok(ip_addr) = self.host.parse::<IpAddr>() {
            let mut addrs = SmallVec::new();
            addrs.push(SocketAddr::new(ip_addr, self.port));
            return Ok(addrs);
        }
        let resolver = dns_resolver()?;
        let lookup = resolver
            .lookup_ip(self.host.as_str())
            .await
            .map_err(|error| {
                ConnectionError::dns_lookup(
                    &self.name,
                    format!("{}:{}", self.host, self.port),
                    error,
                )
            })?;
        let mut addrs: SmallVec<[SocketAddr; 4]> = SmallVec::new();
        addrs.extend(
            lookup
                .iter()
                .map(|ip_addr| SocketAddr::new(ip_addr, self.port)),
        );
        if addrs.is_empty() {
            return Err(ConnectionError::DnsNoAddresses {
                address: format!("{}:{}", self.host, self.port),
            });
        }

        Ok(addrs)
    }

    fn is_ipv6_network_unreachable(socket_addr: SocketAddr, error: &ConnectionError) -> bool {
        socket_addr.is_ipv6()
            && matches!(
                error,
                ConnectionError::IoError(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NetworkUnreachable | io::ErrorKind::HostUnreachable
                    )
            )
    }

    /// Create a new `TcpManager` with optional TLS configuration
    ///
    /// If `options.tls_config` is `Some` with `use_tls = true`, the TLS manager is
    /// pre-initialized (certificates loaded). If `None` or `use_tls = false`,
    /// plain TCP connections are used.
    ///
    /// # Errors
    /// Returns any TLS initialization error when TLS is enabled for the manager.
    pub fn new(
        host: String,
        port: u16,
        name: String,
        options: TcpManagerOptions,
    ) -> Result<Self, ConnectionError> {
        let tls_policy = options
            .tls_config
            .as_ref()
            .map_or(TlsPolicy::Plain, TlsConfig::policy);
        let tls_manager = match options.tls_config {
            Some(cfg) if tls_policy.is_enabled() => {
                let mgr =
                    Arc::new(
                        TlsManager::new(cfg).map_err(|e| ConnectionError::TlsHandshake {
                            backend: name.clone(),
                            source: e.into(),
                        })?,
                    );
                Some(mgr)
            }
            Some(_) | None => None,
        };
        let compression = CompressionPolicy::from_raw(options.compress, options.compress_level)?;

        Ok(Self {
            host,
            port,
            name,
            username: options.username,
            password: options.password,
            tls_policy,
            tls_manager,
            recv_buffer_size: options.recv_buffer_size,
            send_buffer_size: options.send_buffer_size,
            compression,
            compression_support: Arc::new(OnceCell::new()),
            send_mode_reader: options.send_mode_reader,
            slot_tracker: Arc::new(PoolSlotTracker::new(usize::MAX)),
            address_balancer: Arc::new(AddressBalancer::new(DEFAULT_ADDR_COOLDOWN)),
            capacity_gate: Arc::new(CapacityLimitGate::new(options.capacity_limit_cooldown)),
            refusal_gate: Arc::new(SetupRefusalGate::new(
                DEFAULT_SETUP_REFUSAL_INITIAL_BACKOFF,
                DEFAULT_SETUP_REFUSAL_MAX_BACKOFF,
            )),
        })
    }

    async fn connect_socket_addr(
        &self,
        socket_addr: SocketAddr,
    ) -> Result<TcpStream, ConnectionError> {
        // Create tokio TcpSocket (non-blocking from the start)
        let connect_socket = if socket_addr.is_ipv4() {
            tokio::net::TcpSocket::new_v4()?
        } else {
            tokio::net::TcpSocket::new_v6()?
        };

        // Pre-connect options (buffer sizes, reuse)
        if self.recv_buffer_size > 0 {
            connect_socket.set_recv_buffer_size(Self::socket_buffer_size_u32(
                self.recv_buffer_size,
                "receive",
            )?)?;
        }
        if self.send_buffer_size > 0 {
            connect_socket.set_send_buffer_size(Self::socket_buffer_size_u32(
                self.send_buffer_size,
                "send",
            )?)?;
        }
        connect_socket.set_reuseaddr(true)?;

        // Async connect — does NOT block the tokio worker thread
        let tcp_stream = connect_socket.connect(socket_addr).await?;

        // Post-connect options via socket2::SockRef (keepalive with params, nodelay)
        let stream_socket = socket2::SockRef::from(&tcp_stream);
        stream_socket.set_keepalive(true)?;
        let keepalive = socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(60))
            .with_interval(std::time::Duration::from_secs(10));
        stream_socket.set_tcp_keepalive(&keepalive)?;
        stream_socket.set_tcp_nodelay(true)?;

        Ok(tcp_stream)
    }

    #[cfg(test)]
    async fn create_connected_tcp_stream(&self) -> Result<TcpStream, ConnectionError> {
        let mut active_addr = None;
        let (stream, addr_guard) = self
            .create_connected_tcp_stream_tracked(&mut active_addr)
            .await?;
        drop(addr_guard.into_live());
        Ok(stream)
    }

    async fn create_connected_tcp_stream_tracked(
        &self,
        active_addr: &mut Option<SocketAddr>,
    ) -> Result<(TcpStream, AddrSetupGuard), ConnectionError> {
        let addrs = self.lookup_socket_addrs().await?;
        if let Ok(connected) = self
            .try_resolved_socket_addrs_inner(&addrs, Some(active_addr))
            .await
        {
            return Ok(connected);
        }

        tracing::debug!(
            backend = %self.name,
            host = %self.host,
            "All resolved backend socket addresses failed; refreshing DNS before final connect pass"
        );

        let resolver = dns_resolver()?;
        resolver.clear_lookup_cache(self.host.as_str(), RecordType::A);
        resolver.clear_lookup_cache(self.host.as_str(), RecordType::AAAA);
        let addrs = self.lookup_socket_addrs().await?;
        self.try_resolved_socket_addrs_inner(&addrs, Some(active_addr))
            .await
            .map_err(|last_error| {
                last_error.unwrap_or_else(|| ConnectionError::DnsNoAddresses {
                    address: format!("{}:{}", self.host, self.port),
                })
            })
    }

    #[cfg(test)]
    async fn try_resolved_socket_addrs(
        &self,
        addrs: &[SocketAddr],
    ) -> Result<TcpStream, Option<ConnectionError>> {
        let (stream, addr_guard) = self.try_resolved_socket_addrs_tracked(addrs).await?;
        drop(addr_guard.into_live());
        Ok(stream)
    }

    #[cfg(test)]
    async fn try_resolved_socket_addrs_tracked(
        &self,
        addrs: &[SocketAddr],
    ) -> Result<(TcpStream, AddrSetupGuard), Option<ConnectionError>> {
        self.try_resolved_socket_addrs_inner(addrs, None).await
    }

    async fn try_resolved_socket_addrs_inner(
        &self,
        addrs: &[SocketAddr],
        mut active_addr: Option<&mut Option<SocketAddr>>,
    ) -> Result<(TcpStream, AddrSetupGuard), Option<ConnectionError>> {
        if addrs.is_empty() {
            return Err(None);
        }

        self.address_balancer.dns_update(addrs);
        let mut last_error = None;
        let mut skip_ipv6 = false;
        let mut tried: Vec<SocketAddr> = Vec::with_capacity(addrs.len());

        loop {
            let candidates: SmallVec<[SocketAddr; 4]> = addrs
                .iter()
                .copied()
                .filter(|addr| !(skip_ipv6 && addr.is_ipv6()))
                .collect();
            let now = tokio::time::Instant::now();
            let Some(addr_guard) =
                self.address_balancer
                    .select_and_begin_setup_excluding(&candidates, &tried, now)
            else {
                break;
            };
            let socket_addr = addr_guard.addr();
            if let Some(target) = active_addr.as_deref_mut() {
                *target = Some(socket_addr);
            }
            tried.push(socket_addr);

            match self.connect_socket_addr(socket_addr).await {
                Ok(tcp_stream) => return Ok((tcp_stream, addr_guard)),
                Err(error) => {
                    addr_guard.fail();
                    if let Some(target) = active_addr.as_deref_mut() {
                        *target = None;
                    }
                    if Self::is_ipv6_network_unreachable(socket_addr, &error) {
                        let resolver = match dns_resolver() {
                            Ok(r) => r,
                            Err(e) => return Err(Some(e)),
                        };
                        resolver.clear_lookup_cache(self.host.as_str(), RecordType::AAAA);
                        skip_ipv6 = true;
                    }

                    tracing::debug!(
                        backend = %self.name,
                        host = %self.host,
                        socket_addr = %socket_addr,
                        error = %error,
                        "Backend socket address connect failed; trying next resolved address"
                    );
                    last_error = Some(error);
                }
            }
        }

        Err(last_error)
    }

    async fn create_optimized_stream(
        &self,
        active_addr: &mut Option<SocketAddr>,
    ) -> Result<(ConnectionStream, AddrSetupGuard), ConnectionError> {
        let (tcp_stream, addr_guard) = self
            .create_connected_tcp_stream_tracked(active_addr)
            .await?;

        // Explicitly cool on TLS errors; dropping `addr_guard` on cancellation only
        // decrements `in_flight` so healthy addresses are not penalized.
        if self.tls_policy.is_enabled() {
            let Some(tls_manager) = self.tls_manager.as_ref() else {
                addr_guard.fail();
                return Err(ConnectionError::TlsHandshake {
                    backend: self.name.clone(),
                    source: "TLS enabled but TLS manager not initialized".into(),
                });
            };

            let tls_stream = match tls_manager
                .handshake(tcp_stream, &self.host, &self.name)
                .await
            {
                Ok(tls_stream) => tls_stream,
                Err(e) => {
                    addr_guard.fail();
                    return Err(match e.downcast::<ConnectionError>() {
                        Ok(conn_err) => conn_err,
                        Err(other) => ConnectionError::TlsHandshake {
                            backend: self.name.clone(),
                            source: other.into(),
                        },
                    });
                }
            };
            Ok((ConnectionStream::tls(tls_stream), addr_guard))
        } else {
            Ok((ConnectionStream::plain(tcp_stream), addr_guard))
        }
    }
}

// ============================================================================
// Connection setup: greeting, auth, and future negotiation hooks
// ============================================================================

impl TcpManager {
    fn redacted_status_summary(
        status: Option<crate::protocol::StatusCode>,
        fallback: &str,
    ) -> String {
        status.map_or_else(
            || fallback.to_string(),
            |code| format!("status {}", code.as_u16()),
        )
    }

    fn is_capacity_limit_reply_text(reply: &str) -> bool {
        let lower = reply.to_ascii_lowercase();
        if lower.contains("out of sequence") {
            return false;
        }
        const CAPACITY_PHRASES: &[&str] = &[
            "too many connections",
            "connection limit",
            "connections limit",
            "max connections",
            "maximum connections",
            "maximum number of connections",
            "simultaneous connections",
            "connections exceeded",
            "limit exceeded",
            "too many clients",
            "max users",
            "too many users",
            "connection cap",
            "sessions exceeded",
            "too many sessions",
        ];
        CAPACITY_PHRASES.iter().any(|phrase| lower.contains(phrase))
    }

    fn classify_setup_refusal(
        &self,
        stage: crate::connection_error::SetupRefusalStage,
        status: Option<crate::protocol::StatusCode>,
        reply: &str,
        fallback: &str,
    ) -> ConnectionError {
        let code = status.map(crate::protocol::StatusCode::into_inner);
        let summary = Self::redacted_status_summary(status, fallback);
        if matches!(
            code,
            Some(
                crate::protocol::codes::SERVICE_UNAVAILABLE
                    | crate::protocol::codes::ACCESS_DENIED
                    | crate::protocol::codes::AUTH_OUT_OF_SEQUENCE
            )
        ) && Self::is_capacity_limit_reply_text(reply)
        {
            return ConnectionError::ConnectionLimitExceeded {
                backend: self.name.clone(),
                response: summary,
            };
        }
        if code == Some(crate::protocol::codes::ACCESS_DENIED) {
            return ConnectionError::ServiceUnavailable {
                backend: self.name.clone(),
                stage,
                response: summary,
            };
        }
        match stage {
            crate::connection_error::SetupRefusalStage::Greeting => {
                ConnectionError::InvalidGreeting {
                    backend: self.name.clone(),
                    greeting: summary,
                }
            }
            crate::connection_error::SetupRefusalStage::ModeReader
            | crate::connection_error::SetupRefusalStage::Compression => {
                ConnectionError::SetupRejected {
                    backend: self.name.clone(),
                    stage,
                    response: summary,
                }
            }
            crate::connection_error::SetupRefusalStage::AuthUser => match code {
                Some(crate::protocol::codes::AUTH_REJECTED) => {
                    ConnectionError::AuthenticationFailed {
                        backend: self.name.clone(),
                        response: summary,
                    }
                }
                Some(
                    crate::protocol::codes::AUTH_REQUIRED
                    | crate::protocol::codes::AUTH_OUT_OF_SEQUENCE,
                ) => ConnectionError::SetupRejected {
                    backend: self.name.clone(),
                    stage,
                    response: summary,
                },
                _ => ConnectionError::UnexpectedAuthResponse {
                    backend: self.name.clone(),
                    response: summary,
                },
            },
            crate::connection_error::SetupRefusalStage::AuthPass => match code {
                Some(crate::protocol::codes::AUTH_OUT_OF_SEQUENCE) => {
                    ConnectionError::SetupRejected {
                        backend: self.name.clone(),
                        stage,
                        response: summary,
                    }
                }
                _ => ConnectionError::AuthenticationFailed {
                    backend: self.name.clone(),
                    response: summary,
                },
            },
        }
    }

    /// Read one single-line setup reply using the same backend reply framing
    /// facade as normal commands.
    ///
    /// The facade enforces the RFC 3977 §3.2 status-line shape: at most 512
    /// octets including CRLF, with no NUL or bare CR/LF bytes. Connection setup
    /// commands are not on the hot article path, but they must still tolerate
    /// split TCP reads and must not open another place that reasons about
    /// response line boundaries. Raw reply bytes are omitted from error strings
    /// so echoed credentials cannot leak through setup errors.
    async fn read_backend_setup_reply(
        &self,
        stream: &mut ConnectionStream,
        request: &RequestContext,
        buffer: &mut [u8],
        stage: crate::connection_error::SetupRefusalStage,
    ) -> Result<String, ConnectionError> {
        let reply =
            match crate::session::backend::read_single_line_reply(stream, request, buffer).await {
                Ok(reply) => reply,
                Err(
                    crate::session::backend::SingleLineReplyReadError::Full { .. }
                    | crate::session::backend::SingleLineReplyReadError::Invalid { .. },
                ) => {
                    return Err(ConnectionError::IoError(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "invalid or truncated backend setup reply",
                    )));
                }
                Err(crate::session::backend::SingleLineReplyReadError::Io(err)) => {
                    return Err(err.into());
                }
                Err(crate::session::backend::SingleLineReplyReadError::Closed) => {
                    return Err(ConnectionError::IoError(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "backend closed while reading setup reply",
                    )));
                }
            };

        // RFC 3977 §3.2.1: the server closes the connection after a 400. A
        // backend that is going away must never be handed to the pool, even
        // when a negotiation step such as COMPRESS could otherwise continue
        // uncompressed.
        if crate::protocol::StatusCode::parse(reply.as_bytes())
            .is_some_and(|status| status.as_u16() == crate::protocol::codes::SERVICE_UNAVAILABLE)
        {
            if Self::is_capacity_limit_reply_text(&reply) {
                return Err(ConnectionError::ConnectionLimitExceeded {
                    backend: self.name.clone(),
                    response: "status 400".to_string(),
                });
            }
            return Err(ConnectionError::ServiceUnavailable {
                backend: self.name.clone(),
                stage,
                response: "status 400".to_string(),
            });
        }

        Ok(reply)
    }

    /// Read and validate the NNTP server greeting.
    async fn consume_greeting(
        &self,
        stream: &mut ConnectionStream,
        buffer: &mut [u8],
    ) -> Result<(), ConnectionError> {
        let request = RequestContext::from_verb_args(b"MODE", b"READER");
        let greeting = self
            .read_backend_setup_reply(
                stream,
                &request,
                buffer,
                crate::connection_error::SetupRefusalStage::Greeting,
            )
            .await?;
        let status = crate::protocol::StatusCode::parse(greeting.as_bytes());

        if !status.as_ref().is_some_and(|code| code.is_greeting()) {
            return Err(self.classify_setup_refusal(
                crate::connection_error::SetupRefusalStage::Greeting,
                status,
                &greeting,
                "unrecognized backend setup reply",
            ));
        }

        Ok(())
    }

    /// Send MODE READER to the backend before authentication.
    ///
    /// RFC 3977 §5.3: MODE READER switches the server into reader mode.
    /// RFC 4643 §2.2: MODE READER must be sent before AUTHINFO.
    /// 200/201 switch reader mode. A backend may also reject the command as
    /// unsupported (500) or require authentication first (480); both continue
    /// setup because authentication follows and MODE READER is never repeated.
    async fn negotiate_mode_reader(
        &self,
        stream: &mut ConnectionStream,
        buffer: &mut [u8],
    ) -> Result<(), ConnectionError> {
        stream.write_all(b"MODE READER\r\n").await?;
        stream.flush().await?;

        let request = RequestContext::from_verb_args(b"MODE", b"READER");
        let response = self
            .read_backend_setup_reply(
                stream,
                &request,
                buffer,
                crate::connection_error::SetupRefusalStage::ModeReader,
            )
            .await?;
        let status = crate::protocol::StatusCode::parse(response.as_bytes());

        // RFC 3977 §5.3: 200 = reader mode + posting allowed, 201 = reader mode + posting not permitted
        if status
            .as_ref()
            .is_some_and(|code| matches!(code.as_u16(), 200 | 201))
        {
            tracing::debug!(
                backend = %self.name,
                host = %self.host,
                port = self.port,
                status = status.as_ref().map(crate::protocol::StatusCode::as_u16),
                "MODE READER accepted"
            );
            return Ok(());
        }

        // MODE READER is optional on reader-only servers. If challenged,
        // continue to AUTHINFO without issuing MODE again after authentication.
        if status.is_some_and(|code| {
            code.as_u16() == crate::protocol::codes::COMMAND_NOT_RECOGNIZED
                || (self.username.is_some()
                    && code.as_u16() == crate::protocol::codes::AUTH_REQUIRED)
        }) {
            return Ok(());
        }

        Err(self.classify_setup_refusal(
            crate::connection_error::SetupRefusalStage::ModeReader,
            status,
            &response,
            "unrecognized backend setup reply",
        ))
    }

    /// Negotiate COMPRESS DEFLATE (RFC 8054) with the backend server.
    ///
    /// Returns `Ok(true)` if compression was successfully negotiated,
    /// `Ok(false)` if compression was skipped or not supported.
    async fn negotiate_compression(
        &self,
        stream: &mut ConnectionStream,
        buffer: &mut [u8],
    ) -> Result<bool, ConnectionError> {
        enum InitAbort {
            Error(ConnectionError),
            RetryLater,
        }

        if matches!(self.compression.mode, CompressionMode::Disabled) {
            return Ok(false);
        }

        if matches!(self.compression.mode, CompressionMode::Required) {
            return self
                .probe_compression_with_timeout(stream, buffer)
                .await
                .map(|outcome| outcome == CompressionProbeOutcome::Supported);
        }

        let mut negotiated = None;
        let support = match self
            .compression_support
            .get_or_try_init(|| async {
                let outcome = self
                    .probe_compression_with_timeout(stream, buffer)
                    .await
                    .map_err(InitAbort::Error)?;
                negotiated = Some(outcome);
                match outcome {
                    CompressionProbeOutcome::Supported => Ok(CompressionSupport::Supported),
                    CompressionProbeOutcome::PermanentlyUnsupported => {
                        Ok(CompressionSupport::Unsupported)
                    }
                    CompressionProbeOutcome::TemporarilyUnavailable => Err(InitAbort::RetryLater),
                }
            })
            .await
        {
            Ok(support) => *support,
            Err(InitAbort::RetryLater) => return Ok(false),
            Err(InitAbort::Error(err)) => return Err(err),
        };

        if let Some(outcome) = negotiated {
            return Ok(outcome == CompressionProbeOutcome::Supported);
        }
        match support {
            CompressionSupport::Unsupported => Ok(false),
            CompressionSupport::Supported => self
                .probe_compression_with_timeout(stream, buffer)
                .await
                .map(|outcome| outcome == CompressionProbeOutcome::Supported),
        }
    }

    async fn probe_compression_with_timeout(
        &self,
        stream: &mut ConnectionStream,
        buffer: &mut [u8],
    ) -> Result<CompressionProbeOutcome, ConnectionError> {
        tokio::time::timeout(
            crate::constants::timeout::CONNECTION,
            self.probe_compression(stream, buffer),
        )
        .await
        .map_err(|_| ConnectionError::SetupTimeout {
            backend: self.name.clone(),
            stage: crate::connection_error::SetupTimeoutStage::CompressionProbe,
        })?
    }

    async fn probe_compression(
        &self,
        stream: &mut ConnectionStream,
        buffer: &mut [u8],
    ) -> Result<CompressionProbeOutcome, ConnectionError> {
        stream.write_all(crate::protocol::COMPRESS_DEFLATE).await?;
        stream.flush().await?;

        let request = RequestContext::from_verb_args(b"COMPRESS", b"DEFLATE");
        let response = self
            .read_backend_setup_reply(
                stream,
                &request,
                buffer,
                crate::connection_error::SetupRefusalStage::Compression,
            )
            .await?;
        let status = crate::protocol::StatusCode::parse(response.as_bytes());

        // 206 = Compression active
        if status.as_ref().is_some_and(|code| code.as_u16() == 206) {
            tracing::debug!(
                backend = %self.name,
                host = %self.host,
                port = self.port,
                status = 206_u16,
                "COMPRESS DEFLATE negotiated successfully"
            );
            return Ok(CompressionProbeOutcome::Supported);
        }

        if matches!(self.compression.mode, CompressionMode::Required) {
            return Err(ConnectionError::CompressionRequired {
                backend: self.name.clone(),
                response: Self::redacted_status_summary(status, "unrecognized backend setup reply"),
            });
        }

        // Only cache permanent rejection codes (500-503); temporary 4xx (such as
        // 403) or unrecognized replies keep this connection uncompressed without
        // poisoning OnceCell so future connections can retry.
        if status
            .as_ref()
            .is_some_and(|code| matches!(code.as_u16(), 500..=503))
        {
            tracing::debug!(
                backend = %self.name,
                host = %self.host,
                port = self.port,
                status = status.as_ref().map(crate::protocol::StatusCode::as_u16),
                "COMPRESS DEFLATE not supported, continuing without compression"
            );
            return Ok(CompressionProbeOutcome::PermanentlyUnsupported);
        }

        tracing::debug!(
            backend = %self.name,
            host = %self.host,
            port = self.port,
            status = status.as_ref().map(crate::protocol::StatusCode::as_u16),
            "COMPRESS DEFLATE temporarily unavailable, continuing without compression"
        );
        Ok(CompressionProbeOutcome::TemporarilyUnavailable)
    }

    /// Perform AUTHINFO USER/PASS handshake if credentials are configured.
    async fn negotiate_auth(
        &self,
        stream: &mut ConnectionStream,
        buffer: &mut [u8],
    ) -> Result<(), ConnectionError> {
        let Some(username) = &self.username else {
            return Ok(());
        };

        let user_request = authinfo_user(username);
        user_request.send_to(stream).await?;
        let response = self
            .read_backend_setup_reply(
                stream,
                &user_request,
                buffer,
                crate::connection_error::SetupRefusalStage::AuthUser,
            )
            .await?;

        let user_status = crate::protocol::StatusCode::parse(response.as_bytes());
        // Only 381 is a password challenge. A 480 reply means the command
        // needed authentication and must never trigger AUTHINFO PASS.
        if user_status.is_some_and(|code| code.is_auth_password_required()) {
            // Password required
            let Some(password) = self.password.as_ref() else {
                tracing::error!(
                    backend = %self.name,
                    host = %self.host,
                    port = self.port,
                    status = user_status.as_ref().map(crate::protocol::StatusCode::as_u16),
                    "Backend requested password but none is configured"
                );
                return Err(ConnectionError::PasswordRequired {
                    backend: self.name.clone(),
                });
            };

            let pass_request = authinfo_pass(password);
            pass_request.send_to(stream).await?;
            let response = self
                .read_backend_setup_reply(
                    stream,
                    &pass_request,
                    buffer,
                    crate::connection_error::SetupRefusalStage::AuthPass,
                )
                .await?;

            let pass_status = crate::protocol::StatusCode::parse(response.as_bytes());
            if !pass_status.is_some_and(|code| code.is_auth_accepted()) {
                let err = self.classify_setup_refusal(
                    crate::connection_error::SetupRefusalStage::AuthPass,
                    pass_status,
                    &response,
                    "unrecognized backend auth reply",
                );
                if matches!(err, ConnectionError::ConnectionLimitExceeded { .. }) {
                    tracing::error!(
                        backend = %self.name,
                        host = %self.host,
                        port = self.port,
                        status = pass_status.as_ref().map(crate::protocol::StatusCode::as_u16),
                        "Backend connection limit exceeded"
                    );
                } else {
                    tracing::error!(
                        backend = %self.name,
                        host = %self.host,
                        port = self.port,
                        status = pass_status.as_ref().map(crate::protocol::StatusCode::as_u16),
                        "Authentication failed for backend"
                    );
                }
                return Err(err);
            }
            tracing::debug!(
                backend = %self.name,
                host = %self.host,
                port = self.port,
                status = pass_status.as_ref().map(crate::protocol::StatusCode::as_u16),
                "Successfully authenticated to backend"
            );
        } else if !user_status.is_some_and(|code| code.is_auth_accepted()) {
            let err = self.classify_setup_refusal(
                crate::connection_error::SetupRefusalStage::AuthUser,
                user_status,
                &response,
                "unrecognized backend auth reply",
            );
            if matches!(err, ConnectionError::ConnectionLimitExceeded { .. }) {
                tracing::error!(
                    backend = %self.name,
                    host = %self.host,
                    port = self.port,
                    status = user_status.as_ref().map(crate::protocol::StatusCode::as_u16),
                    "Backend connection limit exceeded"
                );
            } else {
                tracing::error!(
                    backend = %self.name,
                    host = %self.host,
                    port = self.port,
                    status = user_status.as_ref().map(crate::protocol::StatusCode::as_u16),
                    "Unexpected authentication response from backend"
                );
            }
            return Err(err);
        }

        Ok(())
    }
}

// ============================================================================
// Manager trait implementation
// ============================================================================

impl managed::Manager for TcpManager {
    type Type = ReadyBackendConnection;
    type Error = ConnectionError;

    async fn create(&self) -> Result<ReadyBackendConnection, ConnectionError> {
        let Some(setup_guard) = self.slot_tracker.try_reserve_setup() else {
            return Err(ConnectionError::PoolExhausted {
                backend: self.name.clone(),
                max_size: self.slot_tracker.effective_max_size(),
            });
        };
        let canary_guard = self.capacity_gate.begin_setup(&self.name)?;
        let refusal_canary_guard = self.refusal_gate.begin_setup(&self.name)?;
        let mut active_addr: Option<SocketAddr> = None;
        let setup_fut = async {
            let (mut stream, addr_guard) = self.create_optimized_stream(&mut active_addr).await?;
            // TCP+TLS succeeded, so this IP is reachable; disarm setup cooldown
            // before protocol/auth/capacity negotiation so refusals never cool a healthy IP.
            let addr_live = addr_guard.into_live();
            active_addr = None;
            let mut buffer = [0u8; 4096];

            self.consume_greeting(&mut stream, &mut buffer).await?;

            // RFC 4643 §2.2: clients MUST NOT send MODE READER after AUTHINFO.
            if self.send_mode_reader {
                self.negotiate_mode_reader(&mut stream, &mut buffer).await?;
            }

            self.negotiate_auth(&mut stream, &mut buffer).await?;

            if self.negotiate_compression(&mut stream, &mut buffer).await? {
                let level = self.compression.level;
                stream = stream.into_compressed(level)?;
            }

            let Some(live_guard) = setup_guard.try_into_live(Some(addr_live)) else {
                return Err(ConnectionError::PoolExhausted {
                    backend: self.name.clone(),
                    max_size: self.slot_tracker.effective_max_size(),
                });
            };
            Ok(ReadyBackendConnection::new(stream, live_guard))
        };
        let setup_result = tokio::select! {
            biased;
            res = setup_fut => res,
            () = tokio::time::sleep(crate::constants::timeout::CONNECTION) => {
                if let Some(addr) = active_addr {
                    self.address_balancer.cool_addr(addr, tokio::time::Instant::now());
                }
                Err(ConnectionError::SetupTimeout {
                    backend: self.name.clone(),
                    stage: crate::connection_error::SetupTimeoutStage::Create,
                })
            }
        };

        match &setup_result {
            Ok(_) => {
                if let Some(canary) = canary_guard {
                    canary.succeed();
                }
                if let Some(refusal_canary) = refusal_canary_guard {
                    refusal_canary.succeed();
                }
            }
            Err(ConnectionError::ConnectionLimitExceeded { response, .. }) => {
                if let Some(canary) = canary_guard {
                    canary.fail_limit_exceeded(response.clone());
                } else {
                    self.capacity_gate.record_limit_exceeded(response.clone());
                }
            }
            Err(err) => {
                if let Some(summary) = SetupRefusalSummary::from_error(err) {
                    if let Some(refusal_canary) = refusal_canary_guard {
                        refusal_canary.fail_refusal(summary);
                    } else {
                        self.refusal_gate.record_refusal(summary);
                    }
                }
            }
        }

        setup_result
    }

    async fn recycle(
        &self,
        conn: &mut ReadyBackendConnection,
        _metrics: &managed::Metrics,
    ) -> managed::RecycleResult<ConnectionError> {
        use super::health_check::check_tcp_alive;
        match check_tcp_alive(&mut conn.stream) {
            Ok(()) => Ok(()),
            Err(e) => {
                // Shut down TCP immediately so backend releases the slot
                // before deadpool drops this and creates a replacement.
                let _ = socket2::SockRef::from(conn.underlying_tcp_stream())
                    .shutdown(std::net::Shutdown::Both);
                Err(e)
            }
        }
    }

    fn detach(&self, _conn: &mut ReadyBackendConnection) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn cancelled_compression_probe_allows_the_next_connection_to_probe() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "cancelled-probe".into(),
            TcpManagerOptions::default(),
        )
        .unwrap();
        let tcp = TcpStream::connect(addr).await.unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        let mut stream = ConnectionStream::plain(tcp);
        let mut buffer = [0; 128];
        let mut probe = Box::pin(manager.negotiate_compression(&mut stream, &mut buffer));
        let mut command = [0; 18];
        tokio::select! {
            result = peer.read_exact(&mut command) => { result.unwrap(); },
            result = &mut probe => panic!("probe completed without reply: {result:?}"),
        }
        assert_eq!(&command, crate::protocol::COMPRESS_DEFLATE);
        // Dropping the scope containing the pinned future cancels its ownership.
        drop(probe);
        drop(stream);
        drop(peer);
        let tcp = TcpStream::connect(addr).await.unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        let reply = tokio::spawn(async move {
            let mut command = [0; 18];
            peer.read_exact(&mut command).await.unwrap();
            peer.write_all(b"500 unsupported\r\n").await.unwrap();
        });
        let mut stream = ConnectionStream::plain(tcp);
        let mut buffer = [0; 128];
        assert!(
            !tokio::time::timeout(
                std::time::Duration::from_secs(1),
                manager.negotiate_compression(&mut stream, &mut buffer)
            )
            .await
            .expect("cancelled probe stranded shared initialization")
            .unwrap()
        );
        reply.await.unwrap();
    }

    #[tokio::test]
    async fn backend_setup_has_a_deadline_when_greeting_stalls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "stalled".into(),
            TcpManagerOptions {
                compress: Some(false),
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();
        let create = managed::Manager::create(&manager);
        tokio::pin!(create);
        let (socket, _) = tokio::select! {
            accepted = listener.accept() => accepted.unwrap(),
            result = &mut create => panic!("setup completed before greeting: {result:?}"),
        };
        tokio::time::pause();
        let result = tokio::time::timeout(crate::constants::timeout::CONNECTION * 2, &mut create)
            .await
            .expect("backend setup did not enforce its deadline");
        assert!(matches!(
            result,
            Err(ConnectionError::SetupTimeout {
                stage: crate::connection_error::SetupTimeoutStage::Create,
                ..
            })
        ));
        drop(socket);
    }

    #[test]
    fn test_socket_buffer_size_u32_rejects_oversized_values() {
        let result = TcpManager::socket_buffer_size_u32(u32::MAX as usize + 1, "receive");

        assert!(matches!(
            result,
            Err(ConnectionError::IoError(ref error))
                if error.kind() == io::ErrorKind::InvalidInput
                    && error.to_string().contains("receive socket buffer size")
        ));
    }

    #[test]
    fn test_tcp_manager_new_rejects_invalid_compression_level() {
        let result = TcpManager::new(
            "news.example.com".to_string(),
            119,
            "TestServer".to_string(),
            TcpManagerOptions {
                compress_level: Some(10),
                ..TcpManagerOptions::default()
            },
        );

        assert!(matches!(
            result,
            Err(ConnectionError::IoError(ref error))
                if error.kind() == io::ErrorKind::InvalidInput
                    && error.to_string().contains("compression level")
        ));
    }

    #[test]
    fn test_tcp_manager_new_plain() {
        let manager = TcpManager::new(
            "news.example.com".to_string(),
            119,
            "TestServer".to_string(),
            TcpManagerOptions {
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        assert_eq!(manager.host, "news.example.com");
        assert_eq!(manager.port, 119);
        assert_eq!(manager.name, "TestServer");
        assert_eq!(manager.username, Some("user".to_string()));
        assert_eq!(manager.password, Some("pass".to_string()));
        assert!(!manager.tls_policy.is_enabled());
        assert!(manager.tls_manager.is_none());
    }

    #[test]
    fn test_tcp_manager_new_without_auth() {
        let manager = TcpManager::new(
            "news.example.com".to_string(),
            563,
            "SecureServer".to_string(),
            TcpManagerOptions::default(),
        )
        .unwrap();

        assert_eq!(manager.host, "news.example.com");
        assert_eq!(manager.port, 563);
        assert_eq!(manager.name, "SecureServer");
        assert!(manager.username.is_none());
        assert!(manager.password.is_none());
    }

    #[test]
    fn ipv6_network_unreachable_matches_error_kind_only_for_ipv6() {
        let ipv6_addr = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 563));
        let ipv4_addr = SocketAddr::from(([127, 0, 0, 1], 563));
        let error = ConnectionError::IoError(io::Error::new(
            io::ErrorKind::NetworkUnreachable,
            "network unreachable",
        ));

        assert!(TcpManager::is_ipv6_network_unreachable(ipv6_addr, &error));
        assert!(!TcpManager::is_ipv6_network_unreachable(ipv4_addr, &error));
    }

    #[tokio::test]
    async fn create_connected_tcp_stream_resolves_hostname() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = listener.local_addr().unwrap();

        let manager = TcpManager::new(
            "localhost".to_string(),
            live_addr.port(),
            "DnsBackend".to_string(),
            TcpManagerOptions::default(),
        )
        .unwrap();

        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let stream = manager.create_connected_tcp_stream().await.unwrap();
        let _accepted = accept.await.unwrap();

        assert_eq!(stream.peer_addr().unwrap(), live_addr);
    }

    #[test]
    fn missing_resolv_conf_is_a_not_found_io_error() {
        let missing = hickory_resolver::net::NetError::Io(std::sync::Arc::new(io::Error::new(
            io::ErrorKind::NotFound,
            "missing",
        )));
        let denied = hickory_resolver::net::NetError::Io(std::sync::Arc::new(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "denied",
        )));

        assert!(super::system_resolv_conf_missing(&missing));
        assert!(!super::system_resolv_conf_missing(&denied));
    }

    #[test]
    fn missing_resolv_conf_is_retried_once_after_five_minutes() {
        let now = Instant::now();
        let delay = super::RESOLV_CONF_RETRY;
        assert_eq!(delay, Duration::from_secs(5 * 60));

        let first = super::hosts_cache_after_miss(None, now, delay);
        let super::CacheKind::HostsPending(retry_at) = first else {
            panic!("first miss should schedule one retry");
        };
        assert_eq!(retry_at, now + delay);

        let waiting =
            super::hosts_cache_after_miss(Some(first), now + Duration::from_secs(30), delay);
        assert!(matches!(waiting, super::CacheKind::HostsPending(at) if at == retry_at));

        let second = super::hosts_cache_after_miss(Some(first), retry_at, delay);
        assert!(matches!(second, super::CacheKind::HostsFinal));

        let later = super::hosts_cache_after_miss(Some(second), retry_at + delay, delay);
        assert!(matches!(later, super::CacheKind::HostsFinal));
    }

    #[tokio::test]
    async fn hosts_file_resolver_maps_localhost_without_a_nameserver() {
        let resolver = super::hosts_file_resolver().unwrap();
        let lookup = resolver.lookup_ip("localhost").await.unwrap();
        let addresses: Vec<_> = lookup.iter().collect();

        assert!(
            addresses.iter().any(IpAddr::is_loopback),
            "localhost should come from the hosts file, got {addresses:?}"
        );
    }

    #[tokio::test]
    async fn create_connected_tcp_stream_ip_literal_skips_dns() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = listener.local_addr().unwrap();

        let manager = TcpManager::new(
            live_addr.ip().to_string(),
            live_addr.port(),
            "IpBackend".to_string(),
            TcpManagerOptions::default(),
        )
        .unwrap();

        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let stream = manager.create_connected_tcp_stream().await.unwrap();
        let _accepted = accept.await.unwrap();

        assert_eq!(stream.peer_addr().unwrap(), live_addr);
    }

    #[test]
    fn test_tcp_manager_new_with_tls_disabled() {
        let tls_config = TlsConfig::default(); // use_tls = false
        let manager = TcpManager::new(
            "news.example.com".to_string(),
            119,
            "PlainServer".to_string(),
            TcpManagerOptions {
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
                tls_config: Some(tls_config),
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        assert_eq!(manager.host, "news.example.com");
        assert_eq!(manager.port, 119);
        assert!(!manager.tls_policy.is_enabled());
        assert!(manager.tls_manager.is_none());
    }

    #[test]
    fn test_tcp_manager_new_with_tls_enabled() {
        let tls_config = TlsConfig {
            use_tls: true,
            tls_verify_cert: true,
            tls_cert_path: None,
        };
        let manager = TcpManager::new(
            "secure.example.com".to_string(),
            563,
            "SecureServer".to_string(),
            TcpManagerOptions {
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
                tls_config: Some(tls_config),
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        assert_eq!(manager.host, "secure.example.com");
        assert_eq!(manager.port, 563);
        assert!(manager.tls_policy.is_enabled());
        assert!(manager.tls_manager.is_some());
    }

    #[test]
    fn test_tcp_manager_clone() {
        let manager = TcpManager::new(
            "news.example.com".to_string(),
            119,
            "TestServer".to_string(),
            TcpManagerOptions {
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        let cloned = manager.clone();
        assert_eq!(cloned.host, manager.host);
        assert_eq!(cloned.port, manager.port);
        assert_eq!(cloned.name, manager.name);
        assert_eq!(cloned.username, manager.username);
        assert_eq!(cloned.password, manager.password);
    }

    #[test]
    fn test_tcp_manager_debug_format() {
        let manager = TcpManager::new(
            "news.example.com".to_string(),
            119,
            "TestServer".to_string(),
            TcpManagerOptions {
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        let debug_output = format!("{manager:?}");
        assert!(debug_output.contains("TcpManager"));
        assert!(debug_output.contains("news.example.com"));
        assert!(debug_output.contains("119"));
        assert!(debug_output.contains("username: Some(\"[redacted]\")"));
        assert!(debug_output.contains("password: Some(\"[redacted]\")"));
        assert!(!debug_output.contains("\"user\""));
        assert!(!debug_output.contains("\"pass\""));
    }

    #[test]
    fn tcp_manager_and_options_debug_redact_hostile_credentials() {
        let hostile_user = "hostile-pool-user!@#=$%";
        let hostile_pass = "hostile-pool-pass!@#=$%";
        let opts = TcpManagerOptions {
            username: Some(hostile_user.to_string()),
            password: Some(hostile_pass.to_string()),
            ..TcpManagerOptions::default()
        };
        for rendered in [format!("{opts:?}"), format!("{opts:#?}")] {
            assert!(!rendered.contains(hostile_user));
            assert!(!rendered.contains(hostile_pass));
            assert!(rendered.contains("[redacted]"));
        }

        let manager = TcpManager::new(
            "news.example.com".to_string(),
            563,
            "PoolBackend".to_string(),
            opts,
        )
        .unwrap();
        for rendered in [format!("{manager:?}"), format!("{manager:#?}")] {
            assert!(!rendered.contains(hostile_user));
            assert!(!rendered.contains(hostile_pass));
            assert!(rendered.contains("[redacted]"));
            assert!(rendered.contains("news.example.com"));
            assert!(rendered.contains("563"));
            assert!(rendered.contains("PoolBackend"));
        }
    }

    #[tokio::test]
    async fn try_resolved_socket_addrs_tries_next_address_after_connect_error() {
        let unavailable_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unavailable_addr = unavailable_listener.local_addr().unwrap();
        drop(unavailable_listener);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let available_addr = listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
        });

        let manager = TcpManager::new(
            "test.example.com".to_string(),
            available_addr.port(),
            "FallbackBackend".to_string(),
            TcpManagerOptions::default(),
        )
        .unwrap();

        let stream = manager
            .try_resolved_socket_addrs(&[unavailable_addr, available_addr])
            .await
            .expect("second resolved address should be tried after first connect error");

        assert_eq!(stream.peer_addr().unwrap(), available_addr);
        accept_task.await.unwrap();
    }

    #[test]
    fn test_tcp_manager_with_tls_manager_is_some() {
        let tls_config = TlsConfig {
            use_tls: true,
            tls_verify_cert: false,
            tls_cert_path: None,
        };
        let manager = TcpManager::new(
            "secure.example.com".to_string(),
            563,
            "SecureServer".to_string(),
            TcpManagerOptions {
                tls_config: Some(tls_config),
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        assert!(manager.tls_manager.is_some());

        // Verify TLS manager is an Arc (cheap clone)
        let cloned_tls_manager = manager.tls_manager.as_ref().unwrap().clone();
        assert!(Arc::ptr_eq(
            manager.tls_manager.as_ref().unwrap(),
            &cloned_tls_manager
        ));
    }

    #[test]
    fn test_tcp_manager_with_tls_cert_path() {
        let tls_config = TlsConfig {
            use_tls: true,
            tls_verify_cert: true,
            tls_cert_path: Some("/path/to/ca.pem".to_string()),
        };

        // This will fail due to missing file, but tests the construction path
        let result = TcpManager::new(
            "secure.example.com".to_string(),
            563,
            "SecureServer".to_string(),
            TcpManagerOptions {
                tls_config: Some(tls_config),
                ..TcpManagerOptions::default()
            },
        );

        // Should fail because cert file doesn't exist
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn mode_reader_negotiation_reads_split_setup_reply() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut command = [0u8; 13];
            stream.read_exact(&mut command).await.unwrap();
            assert_eq!(&command, b"MODE READER\r\n");
            stream.write_all(b"20").await.unwrap();
            stream.write_all(b"0 Posting allowed\r\n").await.unwrap();
        });

        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "SplitSetup".to_string(),
            TcpManagerOptions::default(),
        )
        .unwrap();
        let tcp_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut stream = ConnectionStream::plain(tcp_stream);
        let mut buffer = [0u8; 64];

        manager
            .negotiate_mode_reader(&mut stream, &mut buffer)
            .await
            .expect("split MODE READER setup reply should be accepted");
    }

    async fn read_setup_reply_from_peer(
        reply: &str,
        buffer_len: usize,
    ) -> Result<String, ConnectionError> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let reply = reply.to_string();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(reply.as_bytes()).await.unwrap();
            // Wait for the client side to drop before ending the task.
            let mut closed = [0u8; 1];
            let _ = socket.read(&mut closed).await;
        });

        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "setup-shape".to_string(),
            TcpManagerOptions::default(),
        )
        .unwrap();
        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut stream = ConnectionStream::plain(tcp);
        let mut buffer = vec![0u8; buffer_len];
        let request = RequestContext::from_verb_args(b"MODE", b"READER");
        let result = manager
            .read_backend_setup_reply(
                &mut stream,
                &request,
                &mut buffer,
                crate::connection_error::SetupRefusalStage::Greeting,
            )
            .await;
        drop(stream);
        server.await.unwrap();
        result
    }

    #[tokio::test]
    async fn read_backend_setup_reply_enforces_status_line_shape() {
        let exact = format!("200 {}\r\n", "x".repeat(506));
        assert_eq!(
            read_setup_reply_from_peer(&exact, 1024).await.unwrap(),
            exact
        );

        let overlong = format!("200 {}\r\n", "x".repeat(507));
        assert!(matches!(
            read_setup_reply_from_peer(&overlong, 1024).await,
            Err(ConnectionError::IoError(error)) if error.kind() == io::ErrorKind::InvalidData
        ));

        for malformed in ["200 Ready\0\r\n", "200 Ready\rX\r\n", "200 Ready\nX\r\n"] {
            assert!(
                matches!(
                    read_setup_reply_from_peer(malformed, 1024).await,
                    Err(ConnectionError::IoError(error)) if error.kind() == io::ErrorKind::InvalidData
                ),
                "malformed setup reply must be rejected: {malformed:?}"
            );
        }
    }

    async fn run_setup_command_sequence(
        mode_reader_reply: &str,
        with_auth: bool,
    ) -> (Result<(), ConnectionError>, Vec<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mode_reader_reply = mode_reader_reply.to_string();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(socket);
            reader.get_mut().write_all(b"200 Ready\r\n").await.unwrap();
            let mut commands = Vec::new();
            loop {
                let mut line = String::new();
                let read = tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                    .await
                    .unwrap();
                if read == 0 {
                    break;
                }
                let reply = if line == "MODE READER\r\n" {
                    mode_reader_reply.clone()
                } else if line == "AUTHINFO USER user\r\n" {
                    "381 Password required\r\n".to_string()
                } else if line == "AUTHINFO PASS pass\r\n" {
                    "281 Authentication accepted\r\n".to_string()
                } else {
                    "200 OK\r\n".to_string()
                };
                commands.push(line);
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
            commands
        });

        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "mode-sequence".to_string(),
            TcpManagerOptions {
                username: with_auth.then(|| "user".to_string()),
                password: with_auth.then(|| "pass".to_string()),
                compress: Some(false),
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        let result = deadpool::managed::Manager::create(&manager).await;
        let outcome = match result {
            Ok(connection) => {
                // Closing the ready connection lets the server loop finish.
                drop(connection);
                Ok(())
            }
            Err(error) => Err(error),
        };
        let commands = server.await.unwrap();
        (outcome, commands)
    }

    #[tokio::test]
    async fn mode_reader_500_continues_setup_without_retrying_mode() {
        let (result, commands) =
            run_setup_command_sequence("500 MODE READER unsupported\r\n", true).await;

        result.expect("500 MODE READER must not fail setup");
        assert_eq!(
            commands,
            [
                "MODE READER\r\n",
                "AUTHINFO USER user\r\n",
                "AUTHINFO PASS pass\r\n"
            ]
        );
    }

    #[tokio::test]
    async fn mode_reader_480_with_auth_continues_setup_without_retrying_mode() {
        let (result, commands) =
            run_setup_command_sequence("480 Authentication required\r\n", true).await;

        result.expect("480 MODE READER with configured auth must not fail setup");
        assert_eq!(
            commands,
            [
                "MODE READER\r\n",
                "AUTHINFO USER user\r\n",
                "AUTHINFO PASS pass\r\n"
            ]
        );
    }

    #[tokio::test]
    async fn mode_reader_480_without_auth_fails_setup() {
        let (result, commands) =
            run_setup_command_sequence("480 Authentication required\r\n", false).await;

        assert!(matches!(
            result,
            Err(ConnectionError::SetupRejected {
                stage: crate::connection_error::SetupRefusalStage::ModeReader,
                ..
            })
        ));
        assert_eq!(commands, ["MODE READER\r\n"]);
    }

    #[tokio::test]
    async fn mode_reader_400_fails_setup() {
        let (result, _) = run_setup_command_sequence("400 Service unavailable\r\n", true).await;

        assert!(matches!(
            result,
            Err(ConnectionError::ServiceUnavailable {
                stage: crate::connection_error::SetupRefusalStage::ModeReader,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn compress_400_never_yields_a_poolable_backend() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"200 Ready\r\n").await.unwrap();
            let mut command = [0u8; crate::protocol::COMPRESS_DEFLATE.len()];
            socket.read_exact(&mut command).await.unwrap();
            assert_eq!(&command, crate::protocol::COMPRESS_DEFLATE);
            socket
                .write_all(b"400 Service unavailable\r\n")
                .await
                .unwrap();
        });

        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "compress-400".to_string(),
            TcpManagerOptions {
                send_mode_reader: false,
                compress: None,
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        let result = deadpool::managed::Manager::create(&manager).await;
        let err = result.expect_err("400 during COMPRESS must fail setup instead of pooling");
        assert!(matches!(
            err,
            ConnectionError::ServiceUnavailable {
                stage: crate::connection_error::SetupRefusalStage::Compression,
                ..
            }
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn authinfo_user_480_never_sends_password() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = tokio::io::BufReader::new(socket);
            let mut line = String::new();
            tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                .await
                .unwrap();
            assert_eq!(line, "AUTHINFO USER user\r\n");
            reader
                .get_mut()
                .write_all(b"480 Authentication required\r\n")
                .await
                .unwrap();
            let mut extra = [0u8; 64];
            let read = reader.read(&mut extra).await.unwrap();
            assert_eq!(
                read,
                0,
                "480 must not trigger AUTHINFO PASS: {:?}",
                &extra[..read]
            );
        });

        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "user-480".to_string(),
            TcpManagerOptions {
                username: Some("user".to_string()),
                password: Some("pass".to_string()),
                compress: Some(false),
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        let tcp = TcpStream::connect(addr).await.unwrap();
        let mut stream = ConnectionStream::plain(tcp);
        let mut buffer = [0u8; 512];
        let err = manager
            .negotiate_auth(&mut stream, &mut buffer)
            .await
            .expect_err("480 after AUTHINFO USER must fail, not ask for a password");
        assert!(matches!(
            err,
            ConnectionError::SetupRejected {
                stage: crate::connection_error::SetupRefusalStage::AuthUser,
                ..
            }
        ));
        drop(stream);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn compression_negotiation_reads_split_unsupported_reply() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut command = [0u8; 18];
            stream.read_exact(&mut command).await.unwrap();
            assert_eq!(&command, crate::protocol::COMPRESS_DEFLATE);
            stream.write_all(b"50").await.unwrap();
            stream.write_all(b"0 Not supported\r\n").await.unwrap();
        });

        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "SplitCompression".to_string(),
            TcpManagerOptions {
                compress: None,
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();
        let tcp_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut stream = ConnectionStream::plain(tcp_stream);
        let mut buffer = [0u8; 64];

        let enabled = manager
            .negotiate_compression(&mut stream, &mut buffer)
            .await
            .expect("split unsupported compression reply should be accepted");

        assert!(!enabled);
    }

    #[tokio::test]
    async fn auto_compression_serializes_and_remembers_unsupported_backend() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let compress_commands = Arc::new(AtomicUsize::new(0));
        let server_commands = compress_commands.clone();

        tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let server_commands = server_commands.clone();
                tokio::spawn(async move {
                    let mut command = [0u8; 18];
                    let read = tokio::time::timeout(
                        std::time::Duration::from_millis(100),
                        stream.read_exact(&mut command),
                    )
                    .await;
                    if read.is_err() {
                        return;
                    }
                    read.unwrap().unwrap();
                    if command == crate::protocol::COMPRESS_DEFLATE {
                        server_commands.fetch_add(1, Ordering::SeqCst);
                        stream.write_all(b"500 Not supported\r\n").await.unwrap();
                    }
                });
            }
        });

        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "CachedUnsupportedCompression".to_string(),
            TcpManagerOptions {
                compress: None,
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        let mut tasks = Vec::new();
        for _ in 0..2 {
            let manager = manager.clone();
            tasks.push(tokio::spawn(async move {
                let tcp_stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let mut stream = ConnectionStream::plain(tcp_stream);
                let mut buffer = [0u8; 64];

                let enabled = manager
                    .negotiate_compression(&mut stream, &mut buffer)
                    .await
                    .expect("unsupported compression should fall back in auto mode");

                assert!(!enabled);
            }));
        }

        for task in tasks {
            task.await.unwrap();
        }

        assert_eq!(
            compress_commands.load(Ordering::SeqCst),
            1,
            "auto mode should remember unsupported COMPRESS DEFLATE"
        );
    }

    #[tokio::test]
    async fn auto_compression_does_not_cache_temporary_403_rejection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let compress_commands = Arc::new(AtomicUsize::new(0));
        let server_commands = compress_commands.clone();

        tokio::spawn(async move {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut command = [0u8; 18];
                stream.read_exact(&mut command).await.unwrap();
                assert_eq!(&command, crate::protocol::COMPRESS_DEFLATE);
                server_commands.fetch_add(1, Ordering::SeqCst);
                let reply = if attempt == 0 {
                    b"403 Temporary failure\r\n".as_slice()
                } else {
                    b"206 Compression active\r\n".as_slice()
                };
                stream.write_all(reply).await.unwrap();
            }
        });

        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "RetryTemporaryCompression".to_string(),
            TcpManagerOptions {
                compress: None,
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        let tcp1 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut stream1 = ConnectionStream::plain(tcp1);
        let mut buffer = [0u8; 64];
        let enabled1 = manager
            .negotiate_compression(&mut stream1, &mut buffer)
            .await
            .expect("403 should fall back uncompressed in auto mode");
        assert!(!enabled1);
        assert!(
            manager.compression_support.get().is_none(),
            "temporary 403 must not permanently cache Unsupported"
        );

        let tcp2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut stream2 = ConnectionStream::plain(tcp2);
        let enabled2 = manager
            .negotiate_compression(&mut stream2, &mut buffer)
            .await
            .expect("subsequent connection should retry and accept 206");
        assert!(enabled2);
        assert_eq!(compress_commands.load(Ordering::SeqCst), 2);
        assert_eq!(
            manager.compression_support.get().copied(),
            Some(CompressionSupport::Supported)
        );
    }

    #[derive(Debug, Clone)]
    enum AddrBalanceOp {
        SelectAddr,
        Succeed(usize),
        Fail(usize),
        CancelSetup(usize),
        DropConn(usize),
        DnsUpdate(Vec<usize>),
        AdvanceSecs(u64),
    }

    fn addr_balance_op_strategy() -> impl proptest::strategy::Strategy<Value = AddrBalanceOp> {
        use proptest::prelude::*;
        prop_oneof![
            5 => Just(AddrBalanceOp::SelectAddr),
            3 => (0usize..8).prop_map(AddrBalanceOp::Succeed),
            3 => (0usize..8).prop_map(AddrBalanceOp::Fail),
            2 => (0usize..8).prop_map(AddrBalanceOp::CancelSetup),
            2 => (0usize..8).prop_map(AddrBalanceOp::DropConn),
            2 => proptest::collection::btree_set(0usize..4, 1..=4)
                .prop_map(|s| AddrBalanceOp::DnsUpdate(s.into_iter().collect())),
            3 => (1u64..=20).prop_map(AddrBalanceOp::AdvanceSecs),
        ]
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        #[test]
        fn prop_per_backend_addr_balancing_and_whole_setup_cooldown_transitions(
            initial_indices in proptest::collection::btree_set(0usize..4, 2..=4),
            ops in proptest::collection::vec(addr_balance_op_strategy(), 8..40),
        ) {
            use proptest::prelude::*;
            use std::collections::{BTreeSet, HashMap};
            use std::net::{IpAddr, Ipv4Addr};

            let all_addrs: [SocketAddr; 4] = [
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 119),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 119),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 3)), 119),
                SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 4)), 119),
            ];

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();

            rt.block_on(async move {
                tokio::time::pause();
                let cooldown = Duration::from_secs(10);
                let balancer = Arc::new(AddressBalancer::new(cooldown));

                let mut active_dns: Vec<SocketAddr> =
                    initial_indices.into_iter().map(|i| all_addrs[i]).collect();
                balancer.dns_update(&active_dns);

                #[derive(Clone, Copy, Default)]
                struct ModelEntry {
                    live: usize,
                    in_flight: usize,
                    cooldown_until: Option<tokio::time::Instant>,
                }

                let mut model: HashMap<SocketAddr, ModelEntry> = HashMap::new();
                for &addr in &active_dns {
                    model.insert(addr, ModelEntry::default());
                }

                let mut pending_setups: Vec<(SocketAddr, AddrSetupGuard)> = Vec::new();
                let mut live_conns: Vec<(SocketAddr, AddrLiveGuard)> = Vec::new();

                for (step, op) in ops.into_iter().enumerate() {
                    let now = tokio::time::Instant::now();
                    match op {
                        AddrBalanceOp::SelectAddr => {
                            let guard = balancer
                                .select_and_begin_setup(&active_dns, now)
                                .expect("non-empty active_dns must yield an address");
                            let chosen = guard.addr();

                            prop_assert!(
                                active_dns.contains(&chosen),
                                "selected retired/unknown address {} at step {}",
                                chosen,
                                step
                            );

                            let healthy: Vec<(SocketAddr, usize)> = active_dns
                                .iter()
                                .copied()
                                .filter_map(|a| {
                                    let e = model.get(&a).copied().unwrap_or_default();
                                    let is_cooling =
                                        e.cooldown_until.is_some_and(|until| until > now);
                                    (!is_cooling).then_some((a, e.live + e.in_flight))
                                })
                                .collect();

                            let chosen_before = model.get(&chosen).copied().unwrap_or_default();
                            let chosen_load = chosen_before.live + chosen_before.in_flight;

                            if !healthy.is_empty() {
                                prop_assert!(
                                    chosen_before
                                        .cooldown_until
                                        .is_none_or(|until| until <= now),
                                    "cooling address {} selected while healthy addresses {:?} existed at step {}",
                                    chosen,
                                    healthy,
                                    step
                                );
                                let min_load = healthy.iter().map(|(_, l)| *l).min().unwrap();
                                prop_assert_eq!(
                                    chosen_load,
                                    min_load,
                                    "must select healthy address with fewest live+in_flight at step {}",
                                    step
                                );
                            } else {
                                let chosen_cooldown = chosen_before
                                    .cooldown_until
                                    .expect("all active addresses must be cooling");
                                let best_key = active_dns
                                    .iter()
                                    .map(|a| {
                                        let e = model.get(a).copied().unwrap_or_default();
                                        (
                                            e.cooldown_until.expect("cooling"),
                                            e.live + e.in_flight,
                                        )
                                    })
                                    .min()
                                    .unwrap();
                                prop_assert_eq!(
                                    (chosen_cooldown, chosen_load),
                                    best_key,
                                    "all-cooling fallback must pick earliest expiry then lowest load at step {}",
                                    step
                                );
                            }

                            model.entry(chosen).or_default().in_flight += 1;
                            pending_setups.push((chosen, guard));
                        }
                        AddrBalanceOp::Succeed(idx) => {
                            if !pending_setups.is_empty() {
                                let i = idx % pending_setups.len();
                                let (addr, guard) = pending_setups.swap_remove(i);
                                let live_guard = guard.into_live();
                                let entry = model.entry(addr).or_default();
                                entry.in_flight -= 1;
                                entry.live += 1;
                                entry.cooldown_until = None;
                                live_conns.push((addr, live_guard));
                            }
                        }
                        AddrBalanceOp::Fail(idx) => {
                            if !pending_setups.is_empty() {
                                let i = idx % pending_setups.len();
                                let (addr, guard) = pending_setups.swap_remove(i);
                                guard.fail();
                                let entry = model.entry(addr).or_default();
                                entry.in_flight -= 1;
                                entry.cooldown_until = Some(now + cooldown);
                            }
                        }
                        AddrBalanceOp::CancelSetup(idx) => {
                            if !pending_setups.is_empty() {
                                let i = idx % pending_setups.len();
                                let (addr, guard) = pending_setups.swap_remove(i);
                                drop(guard);
                                let entry = model.entry(addr).or_default();
                                entry.in_flight -= 1;
                            }
                        }
                        AddrBalanceOp::DropConn(idx) => {
                            if !live_conns.is_empty() {
                                let i = idx % live_conns.len();
                                let (addr, live_guard) = live_conns.swap_remove(i);
                                drop(live_guard);
                                let entry = model.entry(addr).or_default();
                                entry.live -= 1;
                            }
                        }
                        AddrBalanceOp::DnsUpdate(indices) => {
                            active_dns = indices.into_iter().map(|i| all_addrs[i]).collect();
                            balancer.dns_update(&active_dns);
                            for &addr in &active_dns {
                                model.entry(addr).or_default();
                            }
                            let active_set: BTreeSet<SocketAddr> =
                                active_dns.iter().copied().collect();
                            model.retain(|addr, e| {
                                active_set.contains(addr)
                                    || e.live > 0
                                    || e.in_flight > 0
                                    || e.cooldown_until.is_some_and(|until| until > now)
                            });
                        }
                        AddrBalanceOp::AdvanceSecs(secs) => {
                            tokio::time::advance(Duration::from_secs(secs)).await;
                        }
                    }

                    let check_now = tokio::time::Instant::now();
                    for &addr in &all_addrs {
                        let actual = balancer.addr_load(addr);
                        let expected = model.get(&addr).copied().unwrap_or_default();
                        prop_assert_eq!(
                            actual.live,
                            expected.live,
                            "live count mismatch for {} at step {}",
                            addr,
                            step
                        );
                        prop_assert_eq!(
                            actual.in_flight,
                            expected.in_flight,
                            "in_flight count mismatch for {} at step {}",
                            addr,
                            step
                        );
                        prop_assert_eq!(
                            actual.is_cooling_at(check_now),
                            expected
                                .cooldown_until
                                .is_some_and(|until| until > check_now),
                            "cooldown state mismatch for {} at step {}",
                            addr,
                            step
                        );
                    }
                }

                // Cleanup remaining setups and live conns and verify zero leaks.
                for (_, guard) in pending_setups {
                    drop(guard);
                }
                drop(live_conns);
                for &addr in &all_addrs {
                    let load = balancer.addr_load(addr);
                    prop_assert_eq!(load.live, 0, "live leaked on {}", addr);
                    prop_assert_eq!(load.in_flight, 0, "in_flight leaked on {}", addr);
                }
                Ok(())
            })?;
        }
    }

    #[tokio::test]
    async fn whole_setup_auth_failure_and_cancel_cool_addr_without_leaking_inflight() {
        let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let addr_b = listener_b.local_addr().unwrap();

        let (auth_seen_tx, auth_seen_rx) = tokio::sync::oneshot::channel();
        let server_a = tokio::spawn(async move {
            // Connection 1: sends greeting then rejects AUTHINFO USER with 481.
            let (mut s1, _) = listener_a.accept().await.unwrap();
            s1.write_all(b"200 ready\r\n").await.unwrap();
            let mut buf = [0u8; 64];
            let _ = s1.read(&mut buf).await;
            s1.write_all(b"481 auth rejected\r\n").await.unwrap();

            // Connection 2: sends greeting, accepts MODE READER, waits for AUTHINFO USER, signals caller, then stalls.
            if let Ok((mut s2, _)) = listener_a.accept().await {
                let _ = s2.write_all(b"200 ready\r\n").await;
                let mut req = [0u8; 64];
                if s2.read(&mut req).await.is_ok_and(|n| n > 0) {
                    let _ = s2.write_all(b"200 mode reader\r\n").await;
                    if s2.read(&mut req).await.is_ok_and(|n| n > 0) {
                        let _ = auth_seen_tx.send(());
                    }
                }
                std::future::pending::<()>().await;
            }
        });

        let server_b = tokio::spawn(async move {
            let (mut s, _) = listener_b.accept().await.unwrap();
            s.write_all(b"200 ready\r\n").await.unwrap();
            let mut buf = [0u8; 64];
            let _ = s.read(&mut buf).await;
            s.write_all(b"381 pass required\r\n").await.unwrap();
            let _ = s.read(&mut buf).await;
            s.write_all(b"281 ok\r\n").await.unwrap();
            let _ = s.read(&mut buf).await;
            s.write_all(b"200 mode reader\r\n").await.unwrap();
        });

        let opts = TcpManagerOptions {
            username: Some("u".into()),
            password: Some("super-secret-pass".into()),
            compress: Some(false),
            ..TcpManagerOptions::default()
        };
        let opts_dbg = format!("{opts:?}");
        assert!(!opts_dbg.contains("super-secret-pass"));
        assert!(opts_dbg.contains("[redacted]"));
        let manager = TcpManager::new(
            addr_a.ip().to_string(),
            addr_a.port(),
            "whole-setup-test".into(),
            opts,
        )
        .unwrap();
        let mgr_dbg = format!("{manager:?}");
        assert!(!mgr_dbg.contains("super-secret-pass"));
        assert!(mgr_dbg.contains("[redacted]"));

        // Phase 1: Auth failure keeps in_flight == 0 and cools addr_a.
        let (_tcp1, guard1) = manager
            .try_resolved_socket_addrs_tracked(&[addr_a])
            .await
            .unwrap();
        let mut stream1 = ConnectionStream::plain(_tcp1);
        let mut buf = [0u8; 512];
        manager
            .consume_greeting(&mut stream1, &mut buf)
            .await
            .unwrap();
        let auth_err = manager.negotiate_auth(&mut stream1, &mut buf).await;
        assert!(auth_err.is_err());
        guard1.fail();

        let load_a = manager.address_balancer.addr_load(addr_a);
        assert_eq!(load_a.in_flight, 0);
        assert_eq!(load_a.live, 0);
        assert!(load_a.cooldown_until.is_some());

        // Phase 2: When addr_b is healthy and addr_a is cooling, balancer skips addr_a for addr_b.
        let (tcp_b, guard_b) = manager
            .try_resolved_socket_addrs_tracked(&[addr_a, addr_b])
            .await
            .unwrap();
        assert_eq!(tcp_b.peer_addr().unwrap(), addr_b);
        let mut stream_b = ConnectionStream::plain(tcp_b);
        manager
            .consume_greeting(&mut stream_b, &mut buf)
            .await
            .unwrap();
        manager
            .negotiate_auth(&mut stream_b, &mut buf)
            .await
            .unwrap();
        manager
            .negotiate_mode_reader(&mut stream_b, &mut buf)
            .await
            .unwrap();
        let live_b = guard_b.into_live();
        assert_eq!(manager.address_balancer.addr_load(addr_b).live, 1);
        assert_eq!(manager.address_balancer.addr_load(addr_b).in_flight, 0);

        // Phase 3: Advance past Phase 1 cooldown, cancel real Manager::create() after AUTHINFO USER,
        // and confirm cancellation drops live/in_flight cleanly without cooling a reachable IP.
        tokio::time::pause();
        tokio::time::advance(DEFAULT_ADDR_COOLDOWN + Duration::from_secs(1)).await;
        // Let the loopback server observe AUTHINFO before the setup timer can expire.
        tokio::time::resume();
        let phase3_start = tokio::time::Instant::now();
        assert!(
            !manager
                .address_balancer
                .addr_load(addr_a)
                .is_cooling_at(phase3_start)
        );
        {
            let create_fut = <TcpManager as managed::Manager>::create(&manager);
            tokio::pin!(create_fut);
            tokio::select! {
                _ = &mut create_fut => panic!("stalled auth must not complete before cancellation"),
                seen = auth_seen_rx => {
                    seen.expect("server_a should observe AUTHINFO USER before cancellation");
                }
            }
        }
        assert_eq!(manager.address_balancer.addr_load(addr_a).in_flight, 0);
        assert_eq!(manager.address_balancer.addr_load(addr_a).live, 0);
        assert!(
            !manager
                .address_balancer
                .addr_load(addr_a)
                .is_cooling_at(phase3_start),
            "cancelling Manager::create after TCP succeeded must not cool a reachable IP"
        );

        drop(live_b);
        assert_eq!(manager.address_balancer.addr_load(addr_b).live, 0);

        server_a.abort();
        server_b.abort();
    }

    #[derive(Clone)]
    struct TestLogBuffer(Arc<Mutex<Vec<u8>>>);

    struct TestLogWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for TestLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestLogBuffer {
        type Writer = TestLogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            TestLogWriter(Arc::clone(&self.0))
        }
    }

    fn assert_logs_redact_credentials(
        logs: &str,
        hostile_user: &str,
        hostile_pass: &str,
        backend_name: &str,
        addr: SocketAddr,
        expected_status_field: Option<&str>,
    ) {
        assert!(
            !logs.contains(hostile_user),
            "auth log leaked username: {logs}"
        );
        assert!(
            !logs.contains(hostile_pass),
            "auth log leaked password: {logs}"
        );
        if let Some(status_field) = expected_status_field {
            assert!(
                logs.contains(backend_name),
                "auth log omitted backend name: {logs}"
            );
            assert!(
                logs.contains(&addr.ip().to_string()),
                "auth log omitted host: {logs}"
            );
            assert!(
                logs.contains(&addr.port().to_string()),
                "auth log omitted port: {logs}"
            );
            assert!(
                logs.contains(status_field),
                "auth log omitted {status_field}: {logs}"
            );
        }
    }

    async fn read_crlf_line(reader: &mut tokio::io::BufReader<tokio::net::TcpStream>) -> String {
        use tokio::io::AsyncBufReadExt;

        let mut line = String::new();
        let n = reader.read_line(&mut line).await.unwrap();
        assert!(n > 0, "expected command line before EOF");
        line
    }

    #[tokio::test]
    async fn negotiate_auth_logs_and_errors_redact_hostile_credentials_while_keeping_backend_context()
     {
        use tracing::instrument::WithSubscriber;

        let hostile_user = "hostile-user-token=481-secret";
        let hostile_pass = "hostile-pass-token=s3cr3t!";

        async fn run_auth_exchange(
            user: Option<&str>,
            pass: Option<&str>,
            backend_name: &str,
            expected_status_field: Option<&str>,
            on_connect: impl FnOnce(tokio::net::TcpStream) -> tokio::task::JoinHandle<()>
            + Send
            + 'static,
        ) -> Result<(), ConnectionError> {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server_handle = tokio::spawn(async move {
                let (s, _) = listener.accept().await.unwrap();
                on_connect(s).await.unwrap();
            });

            let manager = TcpManager::new(
                addr.ip().to_string(),
                addr.port(),
                backend_name.to_string(),
                TcpManagerOptions {
                    username: user.map(str::to_string),
                    password: pass.map(str::to_string),
                    compress: Some(false),
                    ..TcpManagerOptions::default()
                },
            )
            .unwrap();

            let tcp = TcpStream::connect(addr).await.unwrap();
            let mut stream = ConnectionStream::plain(tcp);
            let mut buf = [0u8; 512];

            let logs = Arc::new(Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::TRACE)
                .with_writer(TestLogBuffer(Arc::clone(&logs)))
                .finish();

            let result = manager
                .negotiate_auth(&mut stream, &mut buf)
                .with_subscriber(subscriber)
                .await;

            server_handle.await.unwrap();
            let captured = String::from_utf8(
                logs.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            )
            .unwrap();
            assert_logs_redact_credentials(
                &captured,
                user.unwrap_or("hostile-user-token=481-secret"),
                pass.unwrap_or("hostile-pass-token=s3cr3t!"),
                backend_name,
                addr,
                expected_status_field,
            );
            result
        }

        // 1. 481 auth failure after password, including backend echoing credentials back
        let err = run_auth_exchange(
            Some(hostile_user),
            Some(hostile_pass),
            "auth-diag-481",
            Some("status=481"),
            move |s| {
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(s);
                    let _ = read_crlf_line(&mut reader).await;
                    reader
                        .get_mut()
                        .write_all(b"381 Password required\r\n")
                        .await
                        .unwrap();
                    let _ = read_crlf_line(&mut reader).await;
                    let echoed = format!(
                        "481 Authentication failed for {hostile_user} with {hostile_pass}\r\n"
                    );
                    reader.get_mut().write_all(echoed.as_bytes()).await.unwrap();
                })
            },
        )
        .await
        .expect_err("481 must fail authentication");
        assert!(matches!(err, ConnectionError::AuthenticationFailed { .. }));
        assert!(!format!("{err} | {err:?}").contains(hostile_user));
        assert!(!format!("{err} | {err:?}").contains(hostile_pass));
        assert!(err.to_string().contains("481"));

        // 2. 482 connection limit exceeded during auth (even with echoed username)
        let err = run_auth_exchange(
            Some(hostile_user),
            Some(hostile_pass),
            "auth-diag-482",
            Some("status=482"),
            move |s| {
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(s);
                    let _ = read_crlf_line(&mut reader).await;
                    reader
                        .get_mut()
                        .write_all(b"381 Password required\r\n")
                        .await
                        .unwrap();
                    let _ = read_crlf_line(&mut reader).await;
                    let echoed = format!("482 Too many connections for {hostile_user}\r\n");
                    reader.get_mut().write_all(echoed.as_bytes()).await.unwrap();
                })
            },
        )
        .await
        .expect_err("482 must fail with connection limit exceeded");
        assert!(matches!(
            err,
            ConnectionError::ConnectionLimitExceeded { .. }
        ));
        assert!(!format!("{err} | {err:?}").contains(hostile_user));
        assert!(!format!("{err} | {err:?}").contains(hostile_pass));
        assert!(err.to_string().contains("482"));

        // 3. Unexpected response to AUTHINFO USER (even with echoed username)
        let err = run_auth_exchange(
            Some(hostile_user),
            Some(hostile_pass),
            "auth-diag-user-reject",
            Some("status=481"),
            move |s| {
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(s);
                    let _ = read_crlf_line(&mut reader).await;
                    let echoed = format!("481 User rejected: {hostile_user}\r\n");
                    reader.get_mut().write_all(echoed.as_bytes()).await.unwrap();
                })
            },
        )
        .await
        .expect_err("481 on USER must fail");
        assert!(matches!(err, ConnectionError::AuthenticationFailed { .. }));
        assert!(!format!("{err} | {err:?}").contains(hostile_user));
        assert!(!format!("{err} | {err:?}").contains(hostile_pass));
        assert!(err.to_string().contains("481"));

        // 4. 381 Password required when password is None
        let err = run_auth_exchange(
            Some(hostile_user),
            None,
            "auth-diag-missing-pass",
            Some("status=381"),
            |s| {
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(s);
                    let _ = read_crlf_line(&mut reader).await;
                    reader
                        .get_mut()
                        .write_all(b"381 Password required\r\n")
                        .await
                        .unwrap();
                })
            },
        )
        .await
        .expect_err("missing password must fail");
        assert!(matches!(err, ConnectionError::PasswordRequired { .. }));
        assert!(!format!("{err} | {err:?}").contains(hostile_user));

        // 5. Overlong/truncated auth reply must not leak echoed credential bytes
        let err = run_auth_exchange(
            Some(hostile_user),
            Some(hostile_pass),
            "auth-diag-oversized",
            None,
            move |s| {
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(s);
                    let _ = read_crlf_line(&mut reader).await;
                    let echoed =
                        format!("481 {hostile_user} {hostile_pass} {}\r\n", "x".repeat(600));
                    reader.get_mut().write_all(echoed.as_bytes()).await.unwrap();
                })
            },
        )
        .await
        .expect_err("oversized auth reply must fail");
        assert!(!format!("{err} | {err:?}").contains(hostile_user));
        assert!(!format!("{err} | {err:?}").contains(hostile_pass));

        // 6. 281 auth success still sends real wire credentials while redacting debug logs
        run_auth_exchange(
            Some(hostile_user),
            Some(hostile_pass),
            "auth-diag-ok",
            Some("status=281"),
            move |s| {
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(s);
                    let user_cmd = read_crlf_line(&mut reader).await;
                    assert_eq!(user_cmd, format!("AUTHINFO USER {hostile_user}\r\n"));
                    reader
                        .get_mut()
                        .write_all(b"381 Password required\r\n")
                        .await
                        .unwrap();
                    let pass_cmd = read_crlf_line(&mut reader).await;
                    assert_eq!(pass_cmd, format!("AUTHINFO PASS {hostile_pass}\r\n"));
                    reader
                        .get_mut()
                        .write_all(b"281 Authentication accepted\r\n")
                        .await
                        .unwrap();
                })
            },
        )
        .await
        .expect("valid credentials must succeed");
    }

    #[tokio::test]
    async fn tcp_manager_create_redacts_echoed_credentials_in_post_auth_setup_logs_and_errors() {
        use tracing::instrument::WithSubscriber;

        let hostile_user = "hostile-create-user!@#=$%";
        let hostile_pass = "hostile-create-pass!@#=$%";

        async fn run_create_with_backend(
            hostile_user: &str,
            hostile_pass: &str,
            compress: Option<bool>,
            mode_reader_reply: String,
            compress_reply: Option<String>,
        ) -> (Result<ReadyBackendConnection, ConnectionError>, String) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let user_owned = hostile_user.to_string();
            let pass_owned = hostile_pass.to_string();
            let server = tokio::spawn(async move {
                let (s, _) = listener.accept().await.unwrap();
                let mut reader = tokio::io::BufReader::new(s);
                reader.get_mut().write_all(b"200 Ready\r\n").await.unwrap();
                let mode_cmd = read_crlf_line(&mut reader).await;
                assert_eq!(mode_cmd, "MODE READER\r\n");
                reader
                    .get_mut()
                    .write_all(mode_reader_reply.as_bytes())
                    .await
                    .unwrap();
                if mode_reader_reply.len() >= 3
                    && matches!(
                        crate::protocol::StatusCode::parse(mode_reader_reply.as_bytes())
                            .map(|c| c.as_u16()),
                        Some(200 | 201)
                    )
                {
                    let user_cmd = read_crlf_line(&mut reader).await;
                    assert_eq!(user_cmd, format!("AUTHINFO USER {user_owned}\r\n"));
                    reader
                        .get_mut()
                        .write_all(b"381 Password required\r\n")
                        .await
                        .unwrap();
                    let pass_cmd = read_crlf_line(&mut reader).await;
                    assert_eq!(pass_cmd, format!("AUTHINFO PASS {pass_owned}\r\n"));
                    reader
                        .get_mut()
                        .write_all(b"281 Authentication accepted\r\n")
                        .await
                        .unwrap();
                    if let Some(compress_reply) = compress_reply {
                        let compress_cmd = read_crlf_line(&mut reader).await;
                        assert_eq!(compress_cmd, "COMPRESS DEFLATE\r\n");
                        reader
                            .get_mut()
                            .write_all(compress_reply.as_bytes())
                            .await
                            .unwrap();
                    }
                }
            });

            let manager = TcpManager::new(
                addr.ip().to_string(),
                addr.port(),
                "full-setup-backend".to_string(),
                TcpManagerOptions {
                    username: Some(hostile_user.to_string()),
                    password: Some(hostile_pass.to_string()),
                    compress,
                    ..TcpManagerOptions::default()
                },
            )
            .unwrap();

            let logs = Arc::new(Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_max_level(tracing::Level::TRACE)
                .with_writer(TestLogBuffer(Arc::clone(&logs)))
                .finish();

            let result = managed::Manager::create(&manager)
                .with_subscriber(subscriber)
                .await;
            server.await.unwrap();

            let captured = String::from_utf8(
                logs.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            )
            .unwrap();
            assert!(
                !captured.contains(hostile_user),
                "setup log leaked username: {captured}"
            );
            assert!(
                !captured.contains(hostile_pass),
                "setup log leaked password: {captured}"
            );
            (result, captured)
        }

        // 1. Successful MODE READER + unsupported COMPRESS DEFLATE echoing credentials
        let (res, logs) = run_create_with_backend(
            hostile_user,
            hostile_pass,
            None,
            format!("200 Welcome {hostile_user} {hostile_pass}\r\n"),
            Some(format!(
                "500 No compression for {hostile_user} {hostile_pass}\r\n"
            )),
        )
        .await;
        res.expect("full create setup should succeed");
        assert!(logs.contains("full-setup-backend"));
        assert!(logs.contains("status=200"));
        assert!(logs.contains("status=500"));

        // 2. Rejected MODE READER echoing credentials
        let (err, _) = run_create_with_backend(
            hostile_user,
            hostile_pass,
            None,
            format!("502 Reader denied for {hostile_user} {hostile_pass}\r\n"),
            None,
        )
        .await;
        let err = err.expect_err("502 MODE READER must fail");
        let rendered = format!("{err} | {err:?}");
        assert!(!rendered.contains(hostile_user));
        assert!(!rendered.contains(hostile_pass));
        assert!(err.to_string().contains("502"));

        // 3. Required compression rejected while echoing credentials
        let (err, _) = run_create_with_backend(
            hostile_user,
            hostile_pass,
            Some(true),
            "200 Ready\r\n".to_string(),
            Some(format!(
                "500 Compression unavailable for {hostile_user} {hostile_pass}\r\n"
            )),
        )
        .await;
        let err = err.expect_err("required compression 500 must fail");
        let rendered = format!("{err} | {err:?}");
        assert!(!rendered.contains(hostile_user));
        assert!(!rendered.contains(hostile_pass));
        assert!(err.to_string().contains("500"));
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        #[test]
        fn prop_capacity_limit_gate_coalesces_canary_and_reopens_cleanly(
            cooldown_ms in 10u64..=5_000u64,
            ops in proptest::collection::vec((0u8..6u8, 0u64..=6_000u64), 1..=60),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .start_paused(true)
                .build()
                .expect("paused runtime");

            rt.block_on(async move {
                let cooldown = Duration::from_millis(cooldown_ms);
                let gate = Arc::new(CapacityLimitGate::new(cooldown));
                let mut active = false;
                let mut blocked_until: Option<tokio::time::Instant> = None;
                let mut refusal_gen: u64 = 0;
                let mut held_canary: Option<(CapacityCanaryGuard, u64)> = None;

                for (op, advance_ms) in ops {
                    match op {
                        // Record a fresh 482 refusal directly on the gate.
                        // An unowned late refusal must advance refusal_gen without
                        // clearing an active canary token.
                        0 => {
                            let now = tokio::time::Instant::now();
                            gate.record_limit_exceeded("482 limit".to_string());
                            active = true;
                            blocked_until = Some(now + cooldown);
                            refusal_gen = refusal_gen.wrapping_add(1);
                        }
                        // Attempt begin_setup and verify exact admission/refusal behavior.
                        1 => {
                            let now = tokio::time::Instant::now();
                            let res = gate.begin_setup("backend-a");
                            if !active {
                                let guard = res.expect("inactive gate must admit setup");
                                assert!(guard.is_none(), "inactive gate must not mint canary guard");
                            } else if held_canary.is_some()
                                || blocked_until.is_some_and(|until| now < until)
                            {
                                assert!(
                                    matches!(res, Err(ConnectionError::ConnectionLimitExceeded { .. })),
                                    "active gate during cooldown or in-flight canary must coalesce"
                                );
                            } else {
                                let guard = res
                                    .expect("expired cooldown with no in-flight canary must admit one canary")
                                    .expect("admitted canary must carry guard");
                                held_canary = Some((guard, refusal_gen));
                            }
                        }
                        // Advance paused Tokio clock.
                        2 => {
                            tokio::time::advance(Duration::from_millis(advance_ms)).await;
                        }
                        // Canary succeeds -> gate reopens only if no newer refusal landed.
                        3 => {
                            if let Some((canary, guard_gen)) = held_canary.take() {
                                canary.succeed();
                                if guard_gen == refusal_gen {
                                    active = false;
                                    blocked_until = None;
                                }
                            }
                        }
                        // Canary hits 482 again -> extends cooldown and clears in-flight flag.
                        4 => {
                            if let Some((canary, _)) = held_canary.take() {
                                let now = tokio::time::Instant::now();
                                canary.fail_limit_exceeded("482 still full".to_string());
                                active = true;
                                blocked_until = Some(now + cooldown);
                                refusal_gen = refusal_gen.wrapping_add(1);
                            }
                        }
                        // Canary aborted/dropped (e.g. non-482 transient error or cancellation).
                        _ => {
                            if let Some((canary, _)) = held_canary.take() {
                                drop(canary);
                            }
                        }
                    }

                    let snap = gate.snapshot();
                    assert_eq!(snap.active, active);
                    assert_eq!(snap.canary_in_flight, held_canary.is_some());
                    assert_eq!(snap.blocked_until, blocked_until);
                }

                drop(held_canary);
                let final_snap = gate.snapshot();
                assert!(!final_snap.canary_in_flight);
            });
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

        #[test]
        fn prop_setup_refusal_classification_and_credential_redaction(
            scenario in 0u8..6u8,
            user in "su-[a-zA-Z0-9]{6,14}",
            pass in "sp-[a-zA-Z0-9]{6,14}",
        ) {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let u_srv = user.clone();
                let p_srv = pass.clone();
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                let server = tokio::spawn(async move {
                    if let Ok((mut stream, _)) = listener.accept().await {
                        let greeting = match scenario {
                            0 => format!("502 Service full for {u_srv} {p_srv}\r\n"),
                            1 => format!("400 Temporarily down {u_srv} {p_srv}\r\n"),
                            _ => format!("200 Ready {u_srv} {p_srv}\r\n"),
                        };
                        if stream.write_all(greeting.as_bytes()).await.is_err() {
                            return;
                        }
                        if scenario <= 1 {
                            return;
                        }
                        let (r, mut w) = stream.into_split();
                        let mut reader = tokio::io::BufReader::new(r);
                        let mut line = String::new();
                        while tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                            .await
                            .unwrap_or(0)
                            > 0
                        {
                            let upper = line.trim().to_ascii_uppercase();
                            let reply = if upper.strip_prefix("AUTHINFO USER").is_some() {
                                format!("381 Password for {u_srv}\r\n")
                            } else if upper.strip_prefix("AUTHINFO PASS").is_some() {
                                match scenario {
                                    2 => format!("481 Bad credentials {u_srv} {p_srv}\r\n"),
                                    3 => format!("482 Too many connections {u_srv} {p_srv}\r\n"),
                                    _ => format!("281 Accepted {u_srv} {p_srv}\r\n"),
                                }
                            } else if upper == "MODE READER" {
                                match scenario {
                                    4 => format!("502 Reader disabled {u_srv} {p_srv}\r\n"),
                                    _ => format!("200 Reader ready {u_srv} {p_srv}\r\n"),
                                }
                            } else if upper == "COMPRESS DEFLATE" {
                                format!("500 No compress {u_srv} {p_srv}\r\n")
                            } else {
                                "200 OK\r\n".to_string()
                            };
                            if w.write_all(reply.as_bytes()).await.is_err() {
                                break;
                            }
                            line.clear();
                        }
                    }
                });

                let manager = TcpManager::new(
                    "127.0.0.1".to_string(),
                    port,
                    "setup-prop".to_string(),
                    TcpManagerOptions {
                        username: Some(user.clone()),
                        password: Some(pass.clone()),
                        ..TcpManagerOptions::default()
                    },
                )
                .unwrap();

                let res = deadpool::managed::Manager::create(&manager).await;
                match scenario {
                    0 | 1 => {
                        let err = res.expect_err("502/400 greeting must fail");
                        assert!(matches!(
                            err,
                            ConnectionError::ServiceUnavailable {
                                stage: crate::connection_error::SetupRefusalStage::Greeting,
                                ..
                            }
                        ));
                        assert!(!manager.capacity_gate.snapshot().active);
                        let rendered = format!("{err} | {err:?}");
                        assert!(!rendered.contains(&user));
                        assert!(!rendered.contains(&pass));
                    }
                    2 => {
                        let err = res.expect_err("481 must fail auth");
                        assert!(matches!(err, ConnectionError::AuthenticationFailed { .. }));
                        assert!(!manager.capacity_gate.snapshot().active);
                        let rendered = format!("{err} | {err:?}");
                        assert!(!rendered.contains(&user));
                        assert!(!rendered.contains(&pass));
                    }
                    3 => {
                        let err = res.expect_err("482 must fail with connection limit exceeded");
                        assert!(matches!(
                            err,
                            ConnectionError::ConnectionLimitExceeded { .. }
                        ));
                        assert!(manager.capacity_gate.snapshot().active);
                        let rendered = format!("{err} | {err:?}");
                        assert!(!rendered.contains(&user));
                        assert!(!rendered.contains(&pass));
                    }
                    4 => {
                        let err = res.expect_err("502 MODE READER must fail");
                        assert!(!manager.capacity_gate.snapshot().active);
                        let rendered = format!("{err} | {err:?}");
                        assert!(!rendered.contains(&user));
                        assert!(!rendered.contains(&pass));
                    }
                    _ => {
                        assert!(res.is_ok(), "clean setup must succeed");
                        assert!(!manager.capacity_gate.snapshot().active);
                    }
                }

                server.abort();
            });
        }
    }

    #[tokio::test]
    async fn setup_guard_try_into_live_rejects_after_shrink_without_cooling_addr() {
        let tracker = Arc::new(PoolSlotTracker::new(2));
        let setup_a = tracker.try_reserve_setup().unwrap();
        let setup_b = tracker.try_reserve_setup().unwrap();
        let _live_a = setup_a.try_into_live(None).unwrap();

        let addr: SocketAddr = "127.0.0.1:119".parse().unwrap();
        let balancer = Arc::new(AddressBalancer::new(DEFAULT_ADDR_COOLDOWN));
        let now = tokio::time::Instant::now();
        let addr_guard = balancer
            .select_and_begin_setup_excluding(&[addr], &[], now)
            .unwrap();

        // Target shrinks while setup_b is still in flight.
        assert_eq!(tracker.set_target_max_size(1), 1);
        assert!(
            setup_b
                .try_into_live(Some(addr_guard.into_live()))
                .is_none()
        );

        let (live, in_setup, _, _, effective) = tracker.snapshot();
        assert_eq!((live, in_setup, effective), (1, 0, 1));
        let load = balancer.addr_load(addr);
        assert_eq!(load.in_flight, 0);
        assert_eq!(load.live, 0);
        assert!(load.cooldown_until.is_none());
    }

    #[tokio::test]
    async fn auth_pass_out_of_sequence_482_is_not_capacity_limit_and_does_not_cool_ip() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_all(b"200 Ready\r\n").await.unwrap();
            let (r, mut w) = socket.into_split();
            let mut reader = tokio::io::BufReader::new(r);
            let mut line = String::new();
            while tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
                .await
                .unwrap_or(0)
                > 0
            {
                let upper = line.trim().to_ascii_uppercase();
                let reply = if upper.contains("AUTHINFO USER") {
                    b"381 Password required\r\n".as_slice()
                } else if upper.contains("AUTHINFO PASS") {
                    b"482 Authentication commands issued out of sequence\r\n".as_slice()
                } else {
                    b"200 OK\r\n".as_slice()
                };
                if w.write_all(reply).await.is_err() {
                    break;
                }
                line.clear();
            }
        });

        let manager = TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "oos-482".to_string(),
            TcpManagerOptions {
                username: Some("u".to_string()),
                password: Some("p".to_string()),
                send_mode_reader: false,
                compress: Some(false),
                ..TcpManagerOptions::default()
            },
        )
        .unwrap();

        let err = deadpool::managed::Manager::create(&manager)
            .await
            .expect_err("out-of-sequence 482 must fail setup");
        assert!(matches!(
            err,
            ConnectionError::SetupRejected {
                stage: crate::connection_error::SetupRefusalStage::AuthPass,
                ..
            }
        ));
        assert!(!manager.capacity_gate.snapshot().active);
        assert!(manager.refusal_gate.snapshot().active);
        let load = manager.address_balancer.addr_load(addr);
        assert_eq!(load.in_flight, 0);
        assert_eq!(load.live, 0);
        assert!(
            load.cooldown_until.is_none(),
            "reachable IP must not enter cooldown on auth/protocol refusal"
        );
        server.abort();
    }

    #[tokio::test]
    async fn capacity_text_on_400_and_502_classifies_as_limit_exceeded_without_leaking_credentials()
    {
        let secret = "super-secret-pass-42";
        for (reply, expected_code) in [
            (format!("400 Too many connections for {secret}\r\n"), "400"),
            (
                format!("502 Connection limit exceeded for {secret}\r\n"),
                "502",
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let reply_bytes = reply.into_bytes();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = socket.write_all(&reply_bytes).await;
            });

            let manager = TcpManager::new(
                addr.ip().to_string(),
                addr.port(),
                "cap-text".to_string(),
                TcpManagerOptions {
                    send_mode_reader: false,
                    compress: Some(false),
                    ..TcpManagerOptions::default()
                },
            )
            .unwrap();

            let err = deadpool::managed::Manager::create(&manager)
                .await
                .expect_err("capacity refusal must fail setup");
            assert!(matches!(
                err,
                ConnectionError::ConnectionLimitExceeded { .. }
            ));
            let rendered = format!("{err} | {err:?}");
            assert!(rendered.contains(expected_code));
            assert!(!rendered.contains(secret));
            assert!(manager.capacity_gate.snapshot().active);
            assert!(!manager.refusal_gate.snapshot().active);
            assert!(
                manager
                    .address_balancer
                    .addr_load(addr)
                    .cooldown_until
                    .is_none()
            );
            server.await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn setup_refusal_gate_exponential_backoff_caps_and_resets_on_success() {
        let gate = Arc::new(SetupRefusalGate::new(
            Duration::from_secs(1),
            Duration::from_secs(30),
        ));
        let expected_ceilings = [1, 2, 4, 8, 16, 30, 30];
        for (idx, secs) in expected_ceilings.into_iter().enumerate() {
            let now = tokio::time::Instant::now();
            let canary = gate.begin_setup("b").unwrap();
            let summary = SetupRefusalSummary::AuthenticationFailed {
                response: "status 481".to_string(),
            };
            if let Some(c) = canary {
                c.fail_refusal(summary);
            } else {
                gate.record_refusal(summary);
            }
            let snap = gate.snapshot();
            assert!(snap.active);
            let delay = snap
                .blocked_until
                .expect("blocked_until set")
                .duration_since(now);
            let ceiling = Duration::from_secs(secs);
            let floor = ceiling / 2;
            assert!(
                delay >= floor && delay <= ceiling,
                "attempt {}: delay {delay:?} outside jitter window [{floor:?}, {ceiling:?}]",
                idx + 1
            );
            assert!(gate.begin_setup("b").is_err());
            if !delay.is_zero() {
                tokio::time::advance(delay.saturating_sub(Duration::from_millis(1))).await;
                assert!(gate.begin_setup("b").is_err());
                tokio::time::advance(Duration::from_millis(1)).await;
            }
        }
        let canary = gate.begin_setup("b").unwrap().expect("canary admitted");
        canary.succeed();
        assert!(!gate.snapshot().active);
        assert!(gate.begin_setup("b").unwrap().is_none());

        // Verify jitter produces spread across samples in [ceiling/2, ceiling].
        let samples: std::collections::HashSet<Duration> =
            (0..32).map(|_| gate.backoff_for_failures(1)).collect();
        assert!(samples.len() > 1, "expected jittered backoff spread");
        assert!(
            samples
                .iter()
                .all(|d| *d >= Duration::from_millis(500) && *d <= Duration::from_secs(1))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn late_refusal_does_not_clear_canary_and_stale_success_preserves_new_refusal() {
        let cap_gate = Arc::new(CapacityLimitGate::new(Duration::from_secs(5)));
        cap_gate.record_limit_exceeded("482 initial".to_string());
        tokio::time::advance(Duration::from_secs(5)).await;
        let cap_canary = cap_gate
            .begin_setup("b")
            .unwrap()
            .expect("capacity canary admitted");
        cap_gate.record_limit_exceeded("482 late".to_string());
        assert!(cap_gate.snapshot().canary_in_flight);
        assert!(cap_gate.begin_setup("b").is_err());
        cap_canary.succeed();
        let cap_snap = cap_gate.snapshot();
        assert!(!cap_snap.canary_in_flight);
        assert!(cap_snap.active);
        assert!(cap_gate.begin_setup("b").is_err());

        let ref_gate = Arc::new(SetupRefusalGate::new(
            Duration::from_secs(2),
            Duration::from_secs(30),
        ));
        let summary = SetupRefusalSummary::AuthenticationFailed {
            response: "481 initial".to_string(),
        };
        ref_gate.record_refusal(summary.clone());
        let first_delay = ref_gate
            .snapshot()
            .blocked_until
            .expect("blocked_until")
            .duration_since(tokio::time::Instant::now());
        tokio::time::advance(first_delay).await;
        let ref_canary = ref_gate
            .begin_setup("b")
            .unwrap()
            .expect("refusal canary admitted");
        ref_gate.record_refusal(summary);
        assert!(ref_gate.snapshot().canary_in_flight);
        assert!(ref_gate.begin_setup("b").is_err());
        ref_canary.succeed();
        let ref_snap = ref_gate.snapshot();
        assert!(!ref_snap.canary_in_flight);
        assert!(ref_snap.active);
        assert!(ref_gate.begin_setup("b").is_err());
    }
}
