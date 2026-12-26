//! Routing decisions and policies for session handling
//!
//! This module contains pure functions for making routing decisions without I/O.
//! All functions here are easily testable and have no side effects.

mod cache_policy;
mod decisions;
mod metrics_policy;

pub use cache_policy::{CacheAction, determine_cache_action_for_request};
pub(crate) use cache_policy::{validate_cached_body_yenc, yenc_validation_policy};
pub use metrics_policy::{
    MetricsAction, determine_metrics_action_for_kind, determine_metrics_action_for_request,
};
