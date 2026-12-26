//! Response transfer error and connection reuse decisions.
//!
//! This module deliberately contains no response framing logic. It records the
//! outcome of a transfer after the framer/backend layer has already determined
//! whether a response was completely consumed, partially consumed, or left the
//! backend connection with queued bytes.

/// Backend response bytes read off the wire (before any local rewriting).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BackendBytesRead(u64);

impl BackendBytesRead {
    #[inline]
    pub(crate) const fn new(bytes: u64) -> Self {
        Self(bytes)
    }

    #[inline]
    #[must_use]
    pub(crate) const fn as_u64(self) -> u64 {
        self.0
    }

    #[inline]
    #[must_use]
    pub(crate) const fn max(self, other: Self) -> Self {
        if self.0 >= other.0 { self } else { other }
    }
}

/// Response bytes written toward the client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ClientBytesWritten(u64);

impl ClientBytesWritten {
    #[inline]
    pub(crate) const fn new(bytes: u64) -> Self {
        Self(bytes)
    }

    #[inline]
    #[must_use]
    pub(crate) const fn as_u64(self) -> u64 {
        self.0
    }
}

/// Exact byte progress observed before a transfer completed or failed.
///
/// Kept small and `Copy` so error paths carry byte counts without allocation,
/// while distinct newtypes prevent swapping backend wire bytes and client writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TransferProgress {
    pub(crate) backend_bytes_read: BackendBytesRead,
    pub(crate) client_bytes_written: ClientBytesWritten,
}

impl TransferProgress {
    #[inline]
    pub(crate) const fn new(
        backend_bytes_read: BackendBytesRead,
        client_bytes_written: ClientBytesWritten,
    ) -> Self {
        Self {
            backend_bytes_read,
            client_bytes_written,
        }
    }

    #[inline]
    pub(crate) const fn add_client_written(&mut self, bytes: u64) {
        self.client_bytes_written =
            ClientBytesWritten(self.client_bytes_written.0.saturating_add(bytes));
    }

    #[inline]
    pub(crate) const fn set_backend_read(&mut self, bytes: u64) {
        self.backend_bytes_read = BackendBytesRead(bytes);
    }
}

/// Error returned when reading a backend status line after sending a request,
/// preserving any partial response bytes read before the failure.
#[derive(Debug)]
pub(crate) struct StatusLineReadError {
    pub(crate) source: anyhow::Error,
    pub(crate) bytes_read: u64,
}

impl StatusLineReadError {
    #[inline]
    pub(crate) fn new(source: anyhow::Error, bytes_read: u64) -> Self {
        Self { source, bytes_read }
    }
}

impl std::fmt::Display for StatusLineReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.source, f)
    }
}

impl std::error::Error for StatusLineReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.source()
    }
}

/// Write all bytes to `writer`, returning how many bytes were written before an error.
pub(crate) async fn write_all_counting<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    mut buf: &[u8],
) -> Result<usize, (usize, std::io::Error)> {
    let total = buf.len();
    write_all_advancing(writer, &mut buf)
        .await
        .map(|()| total)
        .map_err(|error| (total - buf.len(), error))
}

/// Keep the unsent slice in the caller so cancellation cannot erase progress.
pub(super) async fn write_all_advancing<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    remaining: &mut &[u8],
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    while !remaining.is_empty() {
        match writer.write(remaining).await {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => *remaining = &remaining[n..],
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Outcome of transferring a backend response.
#[derive(Debug)]
pub(crate) enum ResponseTransferError {
    /// Client disconnected after the proxy had already captured a complete
    /// backend response and started writing it locally.
    ClientDisconnect(std::io::Error),

    /// Client write failed for a reason other than the client disconnecting.
    ///
    /// The attempt stops. A fully consumed backend response stays reusable.
    /// An incomplete response or queued bytes still retire the connection.
    ClientWrite(std::io::Error),

    /// Client write failed, and the backend response was not preserved.
    ///
    /// The attempt stops and the backend connection is retired even when the
    /// frame had already looked complete.
    ClientWriteUnpreserved(std::io::Error),

    /// Response bytes were already written to the client, and the backend then
    /// failed. The attempt stops so another response is not appended.
    DeliveredPrefix(Box<Self>),

    /// Backend closed connection before sending a complete multiline response.
    BackendEof {
        backend_id: crate::types::BackendId,
        bytes_received: u64,
    },

    /// Local splice-pipe syscall error while advancing or discarding buffered
    /// data after client delivery began.
    ///
    /// Retires the dirty socket without charging backend error metrics or
    /// applying replacement cooldown.
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    LocalPipe(anyhow::Error),

    /// Other I/O / protocol error.
    Io(anyhow::Error),
}

impl ResponseTransferError {
    /// Whether this transfer failed due to a client-side disconnect or write error.
    #[inline]
    #[must_use]
    pub(crate) const fn is_client_write_error(&self) -> bool {
        match self {
            Self::ClientDisconnect(_) | Self::ClientWrite(_) | Self::ClientWriteUnpreserved(_) => {
                true
            }
            Self::DeliveredPrefix(_)
            | Self::BackendEof { .. }
            | Self::LocalPipe(_)
            | Self::Io(_) => false,
        }
    }

    /// Whether this transfer failed due to a local splice-pipe syscall error.
    #[inline]
    #[must_use]
    pub(crate) fn is_local_pipe_error(&self) -> bool {
        match self {
            Self::LocalPipe(_) => true,
            Self::DeliveredPrefix(inner) => inner.is_local_pipe_error(),
            Self::ClientDisconnect(_)
            | Self::ClientWrite(_)
            | Self::ClientWriteUnpreserved(_)
            | Self::BackendEof { .. }
            | Self::Io(_) => false,
        }
    }
}

/// Fate of a backend connection after a response transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackendConnectionOutcome {
    Healthy,
    Dirty,
    Failed,
}

impl ResponseTransferError {
    /// A disconnect or another client write failure can leave a fully read
    /// backend connection reusable. The reuse state decides the pool fate.
    pub(crate) fn from_client_write(error: std::io::Error) -> Self {
        if crate::connection_error::is_disconnect_kind(error.kind()) {
            Self::ClientDisconnect(error)
        } else {
            Self::ClientWrite(error)
        }
    }

    /// Keep the client-write failure when preserving the backend response fails.
    ///
    /// The cleanup error must not replace the write error. Replacing it lets
    /// the article loop treat a partial client write as a retryable backend
    /// failure and send another response.
    pub(crate) fn from_client_write_after_cleanup(
        write_error: std::io::Error,
        cleanup: Result<(), Self>,
    ) -> Self {
        if let Err(cleanup_error) = cleanup {
            tracing::warn!(
                %write_error,
                %cleanup_error,
                "client write failed and the backend response was not preserved"
            );
            return Self::ClientWriteUnpreserved(write_error);
        }
        Self::from_client_write(write_error)
    }

    /// The client already has response bytes, so a later backend failure must
    /// not be retried as a fresh attempt.
    pub(crate) fn after_client_delivery(self) -> Self {
        match self {
            Self::ClientDisconnect(_)
            | Self::ClientWrite(_)
            | Self::ClientWriteUnpreserved(_)
            | Self::DeliveredPrefix(_) => self,
            Self::BackendEof { .. } | Self::LocalPipe(_) | Self::Io(_) => {
                Self::DeliveredPrefix(Box::new(self))
            }
        }
    }

    /// Derive the backend connection fate from the response-transfer outcome.
    ///
    /// A client disconnect or other client write, after a complete response has
    /// been captured, is safe for connection reuse. Backend EOF, a write whose
    /// backend response was not preserved, and other I/O errors may leave
    /// unread bytes in flight and must retire it. Queued bytes make the
    /// connection dirty even when the transfer itself only saw a client write.
    pub(super) const fn pool_fate(
        &self,
        reuse: ResponseConnectionReuse,
    ) -> BackendConnectionOutcome {
        if let Self::ClientWriteUnpreserved(_) | Self::DeliveredPrefix(_) = self {
            return BackendConnectionOutcome::Failed;
        }
        match reuse {
            ResponseConnectionReuse::Incomplete => BackendConnectionOutcome::Failed,
            ResponseConnectionReuse::QueuedBytes { .. } => BackendConnectionOutcome::Dirty,
            ResponseConnectionReuse::Reusable => match self {
                Self::ClientDisconnect(_) | Self::ClientWrite(_) => {
                    BackendConnectionOutcome::Healthy
                }
                Self::ClientWriteUnpreserved(_)
                | Self::DeliveredPrefix(_)
                | Self::BackendEof { .. }
                | Self::LocalPipe(_)
                | Self::Io(_) => BackendConnectionOutcome::Failed,
            },
        }
    }
}

impl std::fmt::Display for ResponseTransferError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClientDisconnect(e) => write!(f, "client disconnected: {e}"),
            Self::ClientWrite(e) | Self::ClientWriteUnpreserved(e) => {
                write!(f, "client write failed: {e}")
            }
            Self::DeliveredPrefix(error) => {
                write!(f, "client already received response bytes: {error}")
            }
            Self::BackendEof {
                backend_id,
                bytes_received,
            } => write!(
                f,
                "backend {backend_id:?} closed connection before complete multiline response \
                 ({bytes_received} bytes received)"
            ),
            Self::LocalPipe(e) => write!(f, "local splice pipe error: {e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ResponseTransferError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ClientDisconnect(e) | Self::ClientWrite(e) | Self::ClientWriteUnpreserved(e) => {
                Some(e)
            }
            Self::DeliveredPrefix(error) => error.source(),
            Self::BackendEof { .. } => None,
            Self::LocalPipe(e) | Self::Io(e) => e.source(),
        }
    }
}

/// Reuse decision after a response transfer completed successfully.
#[derive(Debug, Clone, Copy)]
pub(super) enum ResponseConnectionReuse {
    /// The active response operation has not proven a complete backend frame.
    /// An empty local buffer is not evidence that the protocol exchange is clean.
    Incomplete,
    /// No queued bytes remain on the connection.
    Reusable,
    /// Bytes are queued for the next response and the connection must stay on
    /// the same processing path until they are consumed.
    QueuedBytes { len: usize },
}

impl ResponseConnectionReuse {
    /// Derive the backend connection fate from a successful transfer.
    pub(super) const fn pool_fate(self) -> BackendConnectionOutcome {
        match self {
            Self::Incomplete => BackendConnectionOutcome::Failed,
            Self::Reusable => BackendConnectionOutcome::Healthy,
            Self::QueuedBytes { .. } => BackendConnectionOutcome::Dirty,
        }
    }
}

/// Inspect a connection after response transfer without exposing the queued
/// bytes themselves to the caller.
#[must_use]
pub(super) fn connection_reuse_after_response(
    conn: &crate::pool::ConnectionGuard,
) -> ResponseConnectionReuse {
    if !conn.response_is_complete() {
        ResponseConnectionReuse::Incomplete
    } else if conn.has_pending_bytes() {
        ResponseConnectionReuse::QueuedBytes {
            len: conn.pending_bytes_len(),
        }
    } else {
        ResponseConnectionReuse::Reusable
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn progress_never_loses_backend_bytes_when_a_transfer_changes_paths() {
        for (a, b) in [(0, 23), (23, 0), (23, 23), (u64::MAX, 23)] {
            assert_eq!(
                BackendBytesRead::new(a)
                    .max(BackendBytesRead::new(b))
                    .as_u64(),
                a.max(b)
            );
        }
    }

    #[test]
    fn response_transfer_error_pool_fate_matches_disconnect_semantics() {
        let disconnect = ResponseTransferError::ClientDisconnect(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        ));
        let client_write = ResponseTransferError::ClientWrite(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        ));
        let eof = ResponseTransferError::BackendEof {
            backend_id: crate::types::BackendId::from_index(0),
            bytes_received: 12,
        };
        let io = ResponseTransferError::Io(anyhow::anyhow!("backend dirty"));

        assert_eq!(
            disconnect.pool_fate(ResponseConnectionReuse::Reusable),
            BackendConnectionOutcome::Healthy
        );
        assert_eq!(
            disconnect.pool_fate(ResponseConnectionReuse::Incomplete),
            BackendConnectionOutcome::Failed
        );
        assert_eq!(
            disconnect.pool_fate(ResponseConnectionReuse::QueuedBytes { len: 1 }),
            BackendConnectionOutcome::Dirty
        );
        assert_eq!(
            client_write.pool_fate(ResponseConnectionReuse::Reusable),
            BackendConnectionOutcome::Healthy
        );
        assert_eq!(
            client_write.pool_fate(ResponseConnectionReuse::Incomplete),
            BackendConnectionOutcome::Failed
        );
        assert_eq!(
            client_write.pool_fate(ResponseConnectionReuse::QueuedBytes { len: 1 }),
            BackendConnectionOutcome::Dirty
        );
        let unpreserved = ResponseTransferError::ClientWriteUnpreserved(std::io::Error::from(
            std::io::ErrorKind::TimedOut,
        ));
        assert_eq!(
            unpreserved.pool_fate(ResponseConnectionReuse::Reusable),
            BackendConnectionOutcome::Failed
        );
        assert_eq!(
            eof.pool_fate(ResponseConnectionReuse::Reusable),
            BackendConnectionOutcome::Failed
        );
        let delivered = eof.after_client_delivery();
        assert_eq!(
            delivered.pool_fate(ResponseConnectionReuse::Reusable),
            BackendConnectionOutcome::Failed
        );
        assert_eq!(
            io.pool_fate(ResponseConnectionReuse::Reusable),
            BackendConnectionOutcome::Failed
        );
        assert_eq!(
            ResponseConnectionReuse::Reusable.pool_fate(),
            BackendConnectionOutcome::Healthy
        );
        assert_eq!(
            ResponseConnectionReuse::Incomplete.pool_fate(),
            BackendConnectionOutcome::Failed
        );
        assert_eq!(
            ResponseConnectionReuse::QueuedBytes { len: 12 }.pool_fate(),
            BackendConnectionOutcome::Dirty
        );
    }

    #[test]
    fn response_transfer_error_preserves_sources_for_io_variants() {
        let disconnect = ResponseTransferError::ClientDisconnect(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        ));
        assert!(std::error::Error::source(&disconnect).is_some());

        let backend_eof = ResponseTransferError::BackendEof {
            backend_id: crate::types::BackendId::from_index(2),
            bytes_received: 99,
        };
        assert!(std::error::Error::source(&backend_eof).is_none());
        assert!(
            backend_eof.to_string().contains("99 bytes received"),
            "display should include received byte count"
        );
    }

    #[tokio::test]
    async fn write_all_counting_reports_partial_progress_on_error_and_write_zero() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct PartialFailWriter {
            step: usize,
            write_zero: bool,
        }

        impl tokio::io::AsyncWrite for PartialFailWriter {
            fn poll_write(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                if self.step == 0 {
                    self.step = 1;
                    Poll::Ready(Ok(buf.len().min(3)))
                } else if self.step == 1 {
                    self.step += 1;
                    Poll::Ready(Err(std::io::ErrorKind::Interrupted.into()))
                } else if self.write_zero {
                    Poll::Ready(Ok(0))
                } else {
                    Poll::Ready(Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe)))
                }
            }
            fn poll_flush(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let mut writer = PartialFailWriter {
            step: 0,
            write_zero: false,
        };
        let (written, err) = write_all_counting(&mut writer, b"abcdef")
            .await
            .expect_err("expected broken pipe after partial write");
        assert_eq!(written, 3);
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);

        let mut zero_writer = PartialFailWriter {
            step: 0,
            write_zero: true,
        };
        let (written, err) = write_all_counting(&mut zero_writer, b"abcdef")
            .await
            .expect_err("expected WriteZero after partial write");
        assert_eq!(written, 3);
        assert_eq!(err.kind(), std::io::ErrorKind::WriteZero);
    }

    #[test]
    fn status_line_read_error_preserves_bytes_and_message() {
        let err = anyhow::Error::new(StatusLineReadError::new(
            anyhow::anyhow!("unexpected EOF"),
            42,
        ));
        let read_err = err
            .downcast_ref::<StatusLineReadError>()
            .expect("downcast StatusLineReadError");
        assert_eq!(read_err.bytes_read, 42);
        assert!(err.to_string().contains("unexpected EOF"));
    }
}
