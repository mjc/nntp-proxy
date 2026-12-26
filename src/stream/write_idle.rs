//! A shared backend must not wait indefinitely for one client's socket.
//! Start the timer only on backpressure and discard it on each successful write.
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::AsyncWrite;
use tokio::time::Sleep;

#[derive(Debug, thiserror::Error)]
#[error("no client write progress on shared pipeline")]
struct PipelineStall;

pub(crate) fn is_pipeline_stall(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<PipelineStall>())
}

struct WriteWait {
    idle_timeout: Duration,
    sleep: Option<Pin<Box<Sleep>>>,
}

impl WriteWait {
    const fn new(idle_timeout: Duration) -> Self {
        Self {
            idle_timeout,
            sleep: None,
        }
    }

    #[inline]
    fn check<T>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        match result {
            Poll::Ready(result) => {
                self.sleep = None;
                Poll::Ready(result)
            }
            Poll::Pending => self.poll_blocked(cx).map(Err),
        }
    }

    #[cold]
    fn poll_blocked(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        let idle_timeout = self.idle_timeout;
        let sleep = self
            .sleep
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(idle_timeout)));
        sleep
            .as_mut()
            .poll(cx)
            .map(|()| io::Error::new(io::ErrorKind::TimedOut, PipelineStall))
    }
}

pub(crate) struct PipelineWriter<'a, W> {
    inner: &'a mut W,
    wait: WriteWait,
}

impl<'a, W> PipelineWriter<'a, W> {
    #[allow(dead_code)] // Used by multiline_framing tests with the default stall limit.
    pub(crate) fn new(inner: &'a mut W) -> Self {
        Self::with_idle_timeout(inner, crate::constants::timeout::PIPELINE_WRITE_IDLE)
    }

    pub(crate) const fn with_idle_timeout(inner: &'a mut W, idle_timeout: Duration) -> Self {
        Self {
            inner,
            wait: WriteWait::new(idle_timeout),
        }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for PipelineWriter<'_, W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut *self.inner).poll_write(cx, buf);
        self.wait.check(cx, result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut *self.inner).poll_write_vectored(cx, bufs);
        self.wait.check(cx, result)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut *self.inner).poll_flush(cx);
        self.wait.check(cx, result)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.inner).poll_shutdown(cx)
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
pub(crate) enum WritePolicy {
    Dedicated,
    #[allow(dead_code)] // Used by multiline_framing tests with the default stall limit.
    Pipeline,
    PipelineWithTimeout(Duration),
}

#[cfg(target_os = "linux")]
impl WritePolicy {
    #[inline]
    pub(crate) const fn pipeline_with_timeout(idle_timeout: Duration) -> Self {
        Self::PipelineWithTimeout(idle_timeout)
    }

    /// Wrap one successful syscall, including all readiness retries before it.
    pub(crate) async fn write_once(
        self,
        write: impl Future<Output = io::Result<usize>>,
    ) -> io::Result<usize> {
        let idle_timeout = match self {
            Self::Dedicated => return write.await,
            Self::Pipeline => crate::constants::timeout::PIPELINE_WRITE_IDLE,
            Self::PipelineWithTimeout(idle_timeout) => idle_timeout,
        };
        let mut wait = WriteWait::new(idle_timeout);
        tokio::pin!(write);
        std::future::poll_fn(|cx| {
            let result = write.as_mut().poll(cx);
            wait.check(cx, result)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::timeout::PIPELINE_WRITE_IDLE;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test(start_paused = true)]
    async fn slow_reader_resets_write_wait_on_each_partial_write() {
        let (mut tx, mut rx) = tokio::io::duplex(1);
        let mut writer = PipelineWriter::new(&mut tx);
        let read = async {
            for byte in b"slow" {
                tokio::time::sleep(PIPELINE_WRITE_IDLE / 2).await;
                assert_eq!(rx.read_u8().await.unwrap(), *byte);
            }
        };
        let (result, ()) = tokio::join!(writer.write_all(b"slow"), read);
        result.unwrap();
    }

    #[tokio::test(start_paused = true)]
    #[cfg(target_os = "linux")]
    async fn splice_wait_expires_only_for_shared_writes() {
        let delayed = || async {
            tokio::time::sleep(PIPELINE_WRITE_IDLE * 2).await;
            Ok(1)
        };
        let error = WritePolicy::Pipeline
            .write_once(delayed())
            .await
            .unwrap_err();
        assert!(is_pipeline_stall(&error));
        assert_eq!(
            WritePolicy::Dedicated.write_once(delayed()).await.unwrap(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stopped_reader_expires_only_while_blocked() {
        let (mut tx, _rx) = tokio::io::duplex(1);
        let mut writer = PipelineWriter::new(&mut tx);
        tokio::time::sleep(PIPELINE_WRITE_IDLE * 2).await;
        let start = tokio::time::Instant::now();
        let error = writer.write_all(b"ab").await.unwrap_err();
        assert!(is_pipeline_stall(&error));
        assert_eq!(start.elapsed(), PIPELINE_WRITE_IDLE);
    }

    #[tokio::test(start_paused = true)]
    async fn custom_idle_timeout_overrides_default_pipeline_write_limit() {
        let extended = PIPELINE_WRITE_IDLE * 3;
        let (mut tx, mut rx) = tokio::io::duplex(1);
        let mut writer = PipelineWriter::with_idle_timeout(&mut tx, extended);
        let read = async {
            // Sleep longer than default PIPELINE_WRITE_IDLE (5s), but within extended (15s).
            tokio::time::sleep(PIPELINE_WRITE_IDLE * 2).await;
            assert_eq!(rx.read_u8().await.unwrap(), b'a');
            assert_eq!(rx.read_u8().await.unwrap(), b'b');
        };
        let (result, ()) = tokio::join!(writer.write_all(b"ab"), read);
        result.unwrap();

        let (mut tx2, _rx2) = tokio::io::duplex(1);
        let mut stalled = PipelineWriter::with_idle_timeout(&mut tx2, extended);
        let start = tokio::time::Instant::now();
        let err = stalled.write_all(b"ab").await.unwrap_err();
        assert!(is_pipeline_stall(&err));
        assert_eq!(start.elapsed(), extended);
    }

    #[tokio::test(start_paused = true)]
    #[cfg(target_os = "linux")]
    async fn splice_policy_honors_configured_idle_timeout() {
        let extended = PIPELINE_WRITE_IDLE * 3;
        let slow_ok = async {
            tokio::time::sleep(PIPELINE_WRITE_IDLE * 2).await;
            Ok(1)
        };
        assert_eq!(
            WritePolicy::pipeline_with_timeout(extended)
                .write_once(slow_ok)
                .await
                .unwrap(),
            1
        );

        let too_slow = async {
            tokio::time::sleep(extended + Duration::from_secs(1)).await;
            Ok(1)
        };
        let start = tokio::time::Instant::now();
        let err = WritePolicy::pipeline_with_timeout(extended)
            .write_once(too_slow)
            .await
            .unwrap_err();
        assert!(is_pipeline_stall(&err));
        assert_eq!(start.elapsed(), extended);
    }
}
