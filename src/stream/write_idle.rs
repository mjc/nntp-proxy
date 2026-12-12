//! A shared backend must not wait indefinitely for one client's socket.
//! Start the timer only on backpressure and discard it on each successful write.
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::AsyncWrite;
use tokio::time::Sleep;

#[derive(Debug, thiserror::Error)]
#[error("no client write progress on shared pipeline")]
struct PipelineStall;

pub(crate) fn is_pipeline_stall(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<PipelineStall>())
}

#[derive(Default)]
struct WriteWait(Option<Pin<Box<Sleep>>>);

impl WriteWait {
    #[inline]
    fn check<T>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        match result {
            Poll::Ready(result) => {
                self.0 = None;
                Poll::Ready(result)
            }
            Poll::Pending => self.poll_blocked(cx).map(Err),
        }
    }

    #[cold]
    fn poll_blocked(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        let sleep = self.0.get_or_insert_with(|| {
            Box::pin(tokio::time::sleep(
                crate::constants::timeout::PIPELINE_WRITE_IDLE,
            ))
        });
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
    pub(crate) fn new(inner: &'a mut W) -> Self {
        Self {
            inner,
            wait: WriteWait::default(),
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
    Pipeline,
}

#[cfg(target_os = "linux")]
impl WritePolicy {
    /// Wrap one successful syscall, including all readiness retries before it.
    pub(crate) async fn write_once(
        self,
        write: impl Future<Output = io::Result<usize>>,
    ) -> io::Result<usize> {
        match self {
            Self::Dedicated => write.await,
            Self::Pipeline => {
                let mut wait = WriteWait::default();
                tokio::pin!(write);
                std::future::poll_fn(|cx| {
                    let result = write.as_mut().poll(cx);
                    wait.check(cx, result)
                })
                .await
            }
        }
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
}
