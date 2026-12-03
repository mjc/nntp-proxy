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
use crate::pool::ConnectionGuard;
use crate::types::BackendId;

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

    pub(super) fn fail_backend(self) {
        self.connection.fail_backend();
    }

    pub(super) fn has_checkout_waiters(&self) -> bool {
        self.connection.provider().has_checkout_waiters()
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

mod article_retry;
mod cache_operations;
mod command_execution;
pub(crate) use command_execution::should_sample_backend_timing;
mod hybrid;
mod per_command;
mod pipeline;
mod stateful;
