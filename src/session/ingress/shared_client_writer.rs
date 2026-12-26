#[cfg(target_os = "linux")]
use crate::session::multiline_framing::SpliceTarget;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::AsyncWrite;
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;

/// Tokio write halves also implement AsRef<TcpStream>. Keep that conversion
/// private so a writer cannot start a second reader on the same socket.
#[derive(Debug)]
pub(crate) struct ClientOutput<W>(W);

impl<'a> ClientOutput<tokio::net::tcp::WriteHalf<'a>> {
    pub(super) fn borrowed(writer: tokio::net::tcp::WriteHalf<'a>) -> Self {
        Self(writer)
    }
}

#[cfg(target_os = "linux")]
impl<W: AsRef<tokio::net::TcpStream>> ClientOutput<W> {
    pub(in crate::session) fn target(&self) -> SpliceTarget<'_> {
        self.0.as_ref().into()
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ClientOutput<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

/// Client writer owned by one per-command session.
///
/// Ownership can be temporarily lent to a cross-client backend pipeline worker
/// via [`Self::take_detached`] and restored via [`Self::restore_detached`] once
/// the response completes.
#[derive(Debug)]
pub(crate) struct ClientWriter {
    inner: Option<ClientOutput<OwnedWriteHalf>>,
}

impl ClientWriter {
    #[cfg(not(test))]
    #[must_use]
    pub(super) fn new(write_half: tokio::net::tcp::OwnedWriteHalf) -> Self {
        Self {
            inner: Some(ClientOutput(write_half)),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(write_half: tokio::net::tcp::OwnedWriteHalf) -> Self {
        Self {
            inner: Some(ClientOutput(write_half)),
        }
    }

    pub(crate) fn is_attached(&self) -> bool {
        self.inner.is_some()
    }

    pub(crate) fn get_mut(&mut self) -> &mut ClientOutput<OwnedWriteHalf> {
        self.inner
            .as_mut()
            .expect("ClientWriter accessed while detached for backend pipelining")
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn splice_target(&self) -> SpliceTarget<'_> {
        self.inner
            .as_ref()
            .expect("ClientWriter accessed while detached for backend pipelining")
            .target()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn as_tcp_stream(&self) -> &tokio::net::TcpStream {
        self.inner.as_ref().unwrap().0.as_ref()
    }

    pub(crate) fn into_inner(self) -> ClientOutput<OwnedWriteHalf> {
        self.inner
            .expect("ClientWriter converted while detached for backend pipelining")
    }

    /// Detach the owned write half so a backend pipeline worker can stream directly to it.
    pub(crate) fn take_detached(&mut self) -> Option<Self> {
        self.inner.take().map(|output| Self {
            inner: Some(output),
        })
    }

    /// Restore a detached write half returned from a backend pipeline worker.
    pub(crate) fn restore_detached(&mut self, mut returned: Self) {
        self.inner = returned.inner.take();
    }
}

#[cfg(not(test))]
mod sealed {
    pub trait Sealed {}

    impl<W: tokio::io::AsyncWrite + Unpin + AsRef<tokio::net::TcpStream>> Sealed
        for super::ClientOutput<W>
    {
    }
}

#[cfg(not(test))]
pub(in crate::session) trait StatefulClientWrite:
    sealed::Sealed + tokio::io::AsyncWrite + Unpin
{
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<SpliceTarget<'_>> {
        None
    }
}

#[cfg(test)]
pub(in crate::session) trait StatefulClientWrite:
    tokio::io::AsyncWrite + Unpin
{
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<SpliceTarget<'_>> {
        None
    }
}

impl<W: tokio::io::AsyncWrite + Unpin + AsRef<TcpStream>> StatefulClientWrite for ClientOutput<W> {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<SpliceTarget<'_>> {
        Some(self.target())
    }
}

#[cfg(test)]
impl StatefulClientWrite for TcpStream {
    #[cfg(target_os = "linux")]
    fn as_plain_tcp(&self) -> Option<SpliceTarget<'_>> {
        Some(self.into())
    }
}

#[cfg(test)]
impl<T: tokio::io::AsyncWrite> StatefulClientWrite for tokio::io::WriteHalf<T> {}
#[cfg(test)]
impl StatefulClientWrite for tokio::io::DuplexStream {}
#[cfg(test)]
impl StatefulClientWrite for Vec<u8> {}
