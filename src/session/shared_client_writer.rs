/// Client writer owned by one per-command session.
///
/// Ownership can be temporarily lent to a cross-client backend pipeline worker
/// via [`Self::take_detached`] and restored via [`Self::restore_detached`] once
/// the response completes.
#[derive(Debug)]
pub(crate) struct ClientWriter {
    inner: Option<tokio::net::tcp::OwnedWriteHalf>,
}

impl ClientWriter {
    #[must_use]
    pub(crate) fn new(write_half: tokio::net::tcp::OwnedWriteHalf) -> Self {
        Self {
            inner: Some(write_half),
        }
    }

    pub(crate) fn is_attached(&self) -> bool {
        self.inner.is_some()
    }

    pub(crate) fn get_mut(&mut self) -> &mut tokio::net::tcp::OwnedWriteHalf {
        self.inner
            .as_mut()
            .expect("ClientWriter accessed while detached for backend pipelining")
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn as_tcp_stream(&self) -> &tokio::net::TcpStream {
        self.inner
            .as_ref()
            .expect("ClientWriter accessed while detached for backend pipelining")
            .as_ref()
    }

    pub(crate) fn into_inner(self) -> tokio::net::tcp::OwnedWriteHalf {
        self.inner
            .expect("ClientWriter converted while detached for backend pipelining")
    }

    /// Detach the owned write half so a backend pipeline worker can stream directly to it.
    pub(crate) fn take_detached(&mut self) -> Option<Self> {
        self.inner.take().map(Self::new)
    }

    /// Restore a detached write half returned from a backend pipeline worker.
    pub(crate) fn restore_detached(&mut self, mut returned: Self) {
        self.inner = returned.inner.take();
    }
}
