//! Stream abstractions for NNTP connections
//!
//! This module provides:
//! - `ConnectionStream`: Enum supporting TCP, TLS, and compressed connections

mod connection_stream;
#[cfg(target_os = "linux")]
mod splice;

pub use connection_stream::{AsyncStream, ConnectionStream};
#[cfg(target_os = "linux")]
pub(crate) use splice::{SplicePipePair, SplicePipePool, is_splice_syscall_unsupported};
