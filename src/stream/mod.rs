//! Stream abstractions for NNTP connections
//!
//! This module provides:
//! - `ConnectionStream`: Enum supporting TCP, TLS, and compressed connections

mod connection_stream;
#[cfg(target_os = "linux")]
mod splice;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use splice::PipeOp;
pub(crate) mod write_idle;

pub(crate) use connection_stream::ActiveTlsLease;
pub use connection_stream::{AsyncStream, ConnectionStream};
#[cfg(target_os = "linux")]
pub(crate) use splice::{
    DEFAULT_MAX_IDLE_PIPE_PAIRS, SplicePipePair, SplicePipePool, is_splice_syscall_unsupported,
};
