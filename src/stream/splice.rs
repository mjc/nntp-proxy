//! Linux-only protocol-agnostic pipe pair and pool for zero-copy socket splicing.
//!
//! This module knows zero NNTP syntax; it only transfers raw bytes between
//! TCP sockets and kernel pipes via `splice(2)` and `tee(2)`.

use rustix::fd::OwnedFd;
use rustix::io::Errno;
use rustix::pipe::{
    PipeFlags, SpliceFlags, fcntl_getpipe_size, fcntl_setpipe_size, pipe_with, splice, tee,
};
use std::io;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use tokio::io::Interest;
use tokio::net::TcpStream;

const PREFERRED_PIPE_SIZES: [usize; 5] =
    [1024 * 1024, 512 * 1024, 256 * 1024, 128 * 1024, 64 * 1024];
pub(crate) const DEFAULT_MAX_IDLE_PIPE_PAIRS: usize = 16;
const MIN_USEFUL_PIPE_SIZE: usize = 64 * 1024;
// 24 pairs * 2 MiB (p1 + p2) = 48 MiB, safely under Linux's default 64 MiB fs.pipe-user-pages-soft.
const MAX_LIVE_SPLICE_PIPE_PAIRS: usize = 24;

static LIVE_SPLICE_PIPE_PAIRS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
struct LivePipePairSlot {
    #[cfg(test)]
    counter: &'static AtomicUsize,
}

impl LivePipePairSlot {
    fn try_acquire() -> Option<Self> {
        Self::try_acquire_from(&LIVE_SPLICE_PIPE_PAIRS, MAX_LIVE_SPLICE_PIPE_PAIRS)
    }

    fn try_acquire_from(counter: &'static AtomicUsize, max_live: usize) -> Option<Self> {
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < max_live).then_some(current + 1)
            })
            .ok()
            .map(|_| Self {
                #[cfg(test)]
                counter,
            })
    }
}

impl Drop for LivePipePairSlot {
    fn drop(&mut self) {
        #[cfg(test)]
        let counter = self.counter;
        #[cfg(not(test))]
        let counter = &LIVE_SPLICE_PIPE_PAIRS;
        counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Returns `true` when Linux denied `splice(2)` or `tee(2)` due to kernel,
/// sandbox, or unsupported socket-transport policy (`ENOSYS`, `EPERM`,
/// `EACCES`, or `EINVAL`).
///
/// `SplicePipePair` only operates on verified plain `TcpStream` and pipe file
/// descriptors, so a zero-transfer `EINVAL` indicates an unsupported kernel,
/// seccomp, or transport splice path.
pub(crate) fn is_splice_syscall_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(code)
            if code == Errno::NOSYS.raw_os_error()
                || code == Errno::PERM.raw_os_error()
                || code == Errno::ACCESS.raw_os_error()
                || code == Errno::INVAL.raw_os_error()
    )
}

fn configure_pipe_size(fd: &OwnedFd) -> io::Result<()> {
    for size in PREFERRED_PIPE_SIZES {
        match fcntl_setpipe_size(fd, size) {
            Ok(_) => return Ok(()),
            Err(Errno::PERM | Errno::INVAL | Errno::NOMEM) => continue,
            Err(err) => return Err(io::Error::from(err)),
        }
    }
    Ok(())
}

/// Paired kernel pipes (`p1` for zero-copy socket transfer, `p2` for `tee` inspection).
///
/// `p2` is always drained completely before `tee_and_read_into_uninit` returns,
/// and `splice_from_tcp` is only valid when `p1_buffered == 0`.
#[derive(Debug)]
pub(crate) struct SplicePipePair {
    p1_read: OwnedFd,
    p1_write: OwnedFd,
    p2_read: OwnedFd,
    p2_write: OwnedFd,
    capacity: usize,
    p1_buffered: usize,
    _live_slot: LivePipePairSlot,
}

impl SplicePipePair {
    /// Allocate a non-blocking `CLOEXEC` pipe pair and size both pipes up to 1 MiB.
    pub(crate) fn new() -> io::Result<Self> {
        let live_slot = LivePipePairSlot::try_acquire().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "process splice pipe pair budget exhausted",
            )
        })?;
        Self::new_with_slot(live_slot)
    }

    #[cfg(test)]
    fn new_with_budget(counter: &'static AtomicUsize, max_live: usize) -> io::Result<Self> {
        let live_slot = LivePipePairSlot::try_acquire_from(counter, max_live).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "process splice pipe pair budget exhausted",
            )
        })?;
        Self::new_with_slot(live_slot)
    }

    fn new_with_slot(live_slot: LivePipePairSlot) -> io::Result<Self> {
        let (p1_read, p1_write) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).map_err(io::Error::from)?;
        let (p2_read, p2_write) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).map_err(io::Error::from)?;

        configure_pipe_size(&p1_write)?;
        configure_pipe_size(&p2_write)?;

        let cap1 = fcntl_getpipe_size(&p1_read).map_err(io::Error::from)?;
        let cap2 = fcntl_getpipe_size(&p2_read).map_err(io::Error::from)?;
        let capacity = cap1.min(cap2);
        if capacity < MIN_USEFUL_PIPE_SIZE {
            return Err(io::Error::other(
                "splice pipe capacity below minimum threshold",
            ));
        }

        Ok(Self {
            p1_read,
            p1_write,
            p2_read,
            p2_write,
            capacity,
            p1_buffered: 0,
            _live_slot: live_slot,
        })
    }

    #[cfg(test)]
    pub(crate) const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns `true` when no unread bytes remain buffered in `p1`.
    #[inline]
    pub(crate) const fn is_empty(&self) -> bool {
        self.p1_buffered == 0
    }

    /// Number of bytes currently buffered in `p1`.
    #[inline]
    pub(crate) const fn buffered(&self) -> usize {
        self.p1_buffered
    }

    /// Non-blockingly splice up to `min(max_len, capacity)` bytes from `tcp` into `p1`.
    ///
    /// Returns `Err(WouldBlock)` immediately when the socket is not readable so
    /// callers in `tokio::select!` loops can re-enter `select!` without blocking.
    ///
    /// # Panics
    /// Panics if `p1` is not empty before the splice, because a full or partial
    /// `p1` would make `EAGAIN` ambiguous between socket readiness and pipe space.
    pub(crate) fn try_splice_from_tcp(
        &mut self,
        tcp: &TcpStream,
        max_len: usize,
    ) -> io::Result<usize> {
        assert_eq!(
            self.p1_buffered, 0,
            "try_splice_from_tcp requires empty p1 pipe"
        );
        let want = max_len.min(self.capacity);
        if want == 0 {
            return Ok(0);
        }

        let n = tcp.try_io(Interest::READABLE, || {
            loop {
                match splice(
                    tcp,
                    None,
                    &self.p1_write,
                    None,
                    want,
                    SpliceFlags::NONBLOCK | SpliceFlags::MOVE,
                ) {
                    Ok(n) => return Ok(n),
                    Err(err) if err == Errno::INTR => continue,
                    Err(err) => return Err(io::Error::from(err)),
                }
            }
        })?;
        self.p1_buffered += n;
        Ok(n)
    }

    /// Splice up to `min(max_len, capacity)` bytes from `tcp` into `p1`.
    ///
    /// # Panics
    /// Panics if `p1` is not empty before the splice, because a full or partial
    /// `p1` would make `EAGAIN` ambiguous between socket readiness and pipe space.
    pub(crate) async fn splice_from_tcp(
        &mut self,
        tcp: &TcpStream,
        max_len: usize,
    ) -> io::Result<usize> {
        assert_eq!(
            self.p1_buffered, 0,
            "splice_from_tcp requires empty p1 pipe"
        );
        if max_len.min(self.capacity) == 0 {
            return Ok(0);
        }

        loop {
            tcp.readable().await?;
            match self.try_splice_from_tcp(tcp, max_len) {
                Ok(n) => return Ok(n),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => return Err(err),
            }
        }
    }

    fn tee_to_p2(&self, max_len: usize) -> io::Result<usize> {
        let want = self.p1_buffered.min(max_len);
        if want == 0 {
            return Ok(0);
        }
        loop {
            match tee(&self.p1_read, &self.p2_write, want, SpliceFlags::NONBLOCK) {
                Ok(n) => return Ok(n),
                Err(err) if err == Errno::INTR => continue,
                Err(err) => return Err(io::Error::from(err)),
            }
        }
    }

    #[cfg(test)]
    fn read_via_uninit(&mut self, dst: &mut [u8], op: TestPipeReadOp) -> io::Result<usize> {
        let mut uninit = vec![MaybeUninit::uninit(); dst.len()];
        let n = match op {
            TestPipeReadOp::Tee => self.tee_and_read_into_uninit(&mut uninit)?,
            TestPipeReadOp::Drain => self.read_from_p1_into_uninit(&mut uninit)?,
        };
        for (slot, byte) in dst[..n].iter_mut().zip(&uninit[..n]) {
            // SAFETY: `*_uninit` guarantees the returned `..n` prefix was initialized.
            *slot = unsafe { byte.assume_init() };
        }
        Ok(n)
    }

    #[cfg(test)]
    fn tee_and_read_into(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.read_via_uninit(dst, TestPipeReadOp::Tee)
    }

    /// Duplicate up to `min(p1_buffered, dst.len())` bytes via `tee` into `p2`
    /// and drain all `tee`'d bytes into uninitialized buffer storage without consuming `p1`.
    pub(crate) fn tee_and_read_into_uninit(
        &mut self,
        dst: &mut [MaybeUninit<u8>],
    ) -> io::Result<usize> {
        let t = self.tee_to_p2(dst.len())?;
        if t == 0 {
            return Ok(0);
        }

        let mut got = 0;
        while got < t {
            match rustix::io::read(&self.p2_read, &mut dst[got..t]) {
                Ok(([], _)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "pipe p2 returned unexpected EOF after tee",
                    ));
                }
                Ok((init, _)) => got += init.len(),
                Err(err) if err == Errno::INTR => continue,
                Err(err) => return Err(io::Error::from(err)),
            }
        }
        Ok(t)
    }

    /// Splice exactly `len` buffered bytes from `p1` into `tcp`.
    ///
    /// On error, `p1_buffered` reflects the exact remaining unspliced byte count.
    ///
    /// # Panics
    /// Panics if `len > self.p1_buffered`.
    pub(crate) async fn splice_to_tcp(
        &mut self,
        tcp: &TcpStream,
        mut len: usize,
    ) -> io::Result<usize> {
        assert!(
            len <= self.p1_buffered,
            "splice_to_tcp length ({len}) exceeds buffered bytes ({})",
            self.p1_buffered
        );
        let mut total = 0;
        while len > 0 {
            tcp.writable().await?;
            match tcp.try_io(Interest::WRITABLE, || {
                loop {
                    match splice(
                        &self.p1_read,
                        None,
                        tcp,
                        None,
                        len,
                        SpliceFlags::NONBLOCK | SpliceFlags::MOVE,
                    ) {
                        Ok(n) => return Ok(n),
                        Err(err) if err == Errno::INTR => continue,
                        Err(err) => return Err(io::Error::from(err)),
                    }
                }
            }) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "splice from pipe p1 to tcp socket wrote 0 bytes",
                    ));
                }
                Ok(w) => {
                    self.p1_buffered -= w;
                    len -= w;
                    total += w;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(total)
    }

    /// Discard exactly `len` bytes from `p1` without sending them to a socket.
    ///
    /// # Panics
    /// Panics if `len > self.p1_buffered`.
    pub(crate) fn discard_from_p1(&mut self, mut len: usize) -> io::Result<()> {
        assert!(
            len <= self.p1_buffered,
            "discard_from_p1 length ({len}) exceeds buffered bytes ({})",
            self.p1_buffered
        );
        let mut scratch = [0u8; 4096];
        while len > 0 {
            let want = len.min(scratch.len());
            match rustix::io::read(&self.p1_read, &mut scratch[..want]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "pipe p1 returned unexpected EOF while discarding bytes",
                    ));
                }
                Ok(n) => {
                    self.p1_buffered -= n;
                    len -= n;
                }
                Err(err) if err == Errno::INTR => continue,
                Err(err) => return Err(io::Error::from(err)),
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn read_from_p1_into(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.read_via_uninit(dst, TestPipeReadOp::Drain)
    }

    /// Drain up to `min(p1_buffered, dst.len())` bytes from `p1` into uninitialized storage.
    pub(crate) fn read_from_p1_into_uninit(
        &mut self,
        dst: &mut [MaybeUninit<u8>],
    ) -> io::Result<usize> {
        let want = self.p1_buffered.min(dst.len());
        if want == 0 {
            return Ok(0);
        }
        let mut got = 0;
        while got < want {
            match rustix::io::read(&self.p1_read, &mut dst[got..want]) {
                Ok(([], _)) => break,
                Ok((init, _)) => {
                    let n = init.len();
                    self.p1_buffered -= n;
                    got += n;
                }
                Err(err) if err == Errno::INTR => continue,
                Err(err) => return Err(io::Error::from(err)),
            }
        }
        Ok(got)
    }
}

#[cfg(test)]
enum TestPipeReadOp {
    Tee,
    Drain,
}

/// Bounded LIFO pool of empty [`SplicePipePair`] instances.
///
/// Only empty pipe pairs are accepted back on release; non-empty pairs are
/// dropped so their file descriptors close immediately without leaking state.
#[derive(Debug)]
pub(crate) struct SplicePipePool {
    idle: Mutex<Vec<SplicePipePair>>,
    max_idle: usize,
    unsupported: AtomicBool,
    #[cfg(test)]
    deny_acquire: AtomicBool,
    #[cfg(test)]
    live_budget_override: Option<(&'static AtomicUsize, usize)>,
}

impl Default for SplicePipePool {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_IDLE_PIPE_PAIRS)
    }
}

impl SplicePipePool {
    pub(crate) fn new(max_idle: usize) -> Self {
        Self {
            idle: Mutex::new(Vec::with_capacity(max_idle)),
            max_idle,
            unsupported: AtomicBool::new(false),
            #[cfg(test)]
            deny_acquire: AtomicBool::new(false),
            #[cfg(test)]
            live_budget_override: None,
        }
    }

    #[cfg(test)]
    fn new_with_live_budget_for_test(
        max_idle: usize,
        counter: &'static AtomicUsize,
        max_live: usize,
    ) -> Self {
        Self {
            idle: Mutex::new(Vec::with_capacity(max_idle)),
            max_idle,
            unsupported: AtomicBool::new(false),
            deny_acquire: AtomicBool::new(false),
            live_budget_override: Some((counter, max_live)),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_deny_acquire_for_test(&self, denied: bool) {
        self.deny_acquire.store(denied, Ordering::Release);
    }

    /// Returns `true` when splice has been permanently disabled on this pool.
    #[inline]
    pub(crate) fn is_unsupported(&self) -> bool {
        self.unsupported.load(Ordering::Acquire)
    }

    /// Permanently disable splice pipe acquisition on this pool after a syscall
    /// policy denial (`ENOSYS`/`EPERM`/`EACCES`) and close any idle pipe pairs.
    pub(crate) fn mark_unsupported(&self) {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        self.unsupported.store(true, Ordering::Release);
        idle.clear();
    }

    /// Pop an idle pipe pair or allocate a fresh one.
    ///
    /// Returns `None` if splicing has been disabled on this pool or pipe
    /// allocation fails (e.g. `EMFILE`/`ENFILE`) so callers can fall back to
    /// buffered forwarding.
    pub(crate) fn acquire(&self) -> Option<SplicePipePair> {
        #[cfg(test)]
        if self.deny_acquire.load(Ordering::Acquire) {
            return None;
        }
        if self.unsupported.load(Ordering::Acquire) {
            return None;
        }
        let popped = {
            let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
            idle.pop()
        };
        if let Some(pair) = popped {
            debug_assert!(pair.is_empty());
            return Some(pair);
        }
        #[cfg(test)]
        if let Some((counter, max_live)) = self.live_budget_override {
            return SplicePipePair::new_with_budget(counter, max_live).ok();
        }
        SplicePipePair::new().ok()
    }

    /// Return `pair` to the pool only when `pair.is_empty()`, splicing remains
    /// enabled, and capacity remains.
    pub(crate) fn release(&self, pair: SplicePipePair) {
        if !pair.is_empty() || self.max_idle == 0 || self.unsupported.load(Ordering::Acquire) {
            return;
        }
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        if self.unsupported.load(Ordering::Acquire) {
            return;
        }
        if idle.len() < self.max_idle {
            idle.push(pair);
        }
    }

    #[cfg(test)]
    fn idle_len(&self) -> usize {
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    #[cfg(test)]
    pub(crate) const fn max_idle(&self) -> usize {
        self.max_idle
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn loopback_tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, server) = tokio::join!(TcpStream::connect(addr), listener.accept());
        (client.unwrap(), server.unwrap().0)
    }

    #[tokio::test]
    async fn splice_pipe_pair_round_trip_large_payload_with_partial_reads_and_writes() {
        let (mut backend_writer, backend_reader) = loopback_tcp_pair().await;
        let (proxy_writer, mut client_reader) = loopback_tcp_pair().await;

        let payload_len = 1_250_000usize;
        let payload: Vec<u8> = (0..payload_len)
            .map(|i| u8::try_from((i * 31 + 7) % 251).unwrap())
            .collect();

        let writer_payload = payload.clone();
        let writer_task = tokio::spawn(async move {
            // Send in uneven chunks to force multiple partial splices.
            let mut offset = 0;
            for step in [13, 4097, 65537, 262145, 918204] {
                let end = (offset + step).min(writer_payload.len());
                if offset < end {
                    backend_writer
                        .write_all(&writer_payload[offset..end])
                        .await
                        .unwrap();
                    offset = end;
                    tokio::task::yield_now().await;
                }
            }
            if offset < writer_payload.len() {
                backend_writer
                    .write_all(&writer_payload[offset..])
                    .await
                    .unwrap();
            }
            backend_writer.shutdown().await.unwrap();
        });

        let reader_task = tokio::spawn(async move {
            let mut received = Vec::with_capacity(payload_len);
            let mut chunk = [0u8; 16384];
            loop {
                let n = client_reader.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&chunk[..n]);
            }
            received
        });

        let mut pipe = SplicePipePair::new().unwrap();
        let mut scan = vec![0u8; pipe.capacity()];
        let mut inspected = Vec::with_capacity(payload_len);

        loop {
            let n = pipe
                .splice_from_tcp(&backend_reader, 1024 * 1024)
                .await
                .unwrap();
            if n == 0 {
                break;
            }
            assert_eq!(pipe.buffered(), n);
            let mut scanned_this_batch = 0;
            while scanned_this_batch < n {
                let t = pipe.tee_and_read_into(&mut scan).unwrap();
                assert!(t > 0);
                inspected.extend_from_slice(&scan[..t]);
                pipe.splice_to_tcp(&proxy_writer, t).await.unwrap();
                scanned_this_batch += t;
            }
            assert!(pipe.is_empty());
        }
        drop(proxy_writer);

        writer_task.await.unwrap();
        let received = reader_task.await.unwrap();
        assert_eq!(inspected, payload);
        assert_eq!(received, payload);
    }

    #[tokio::test]
    async fn splice_pipe_pair_discard_and_read_from_p1_into_keep_exact_accounting() {
        let (mut writer, reader) = loopback_tcp_pair().await;
        let data = b"HEADER-BYTES-PAYLOAD-BYTES-TAIL";
        writer.write_all(data).await.unwrap();
        drop(writer);

        let mut pipe = SplicePipePair::new().unwrap();
        let n = pipe.splice_from_tcp(&reader, 1024).await.unwrap();
        assert_eq!(n, data.len());
        assert_eq!(pipe.buffered(), data.len());

        let mut tee_buf = [0u8; 64];
        let t = pipe.tee_and_read_into(&mut tee_buf).unwrap();
        assert_eq!(t, data.len());
        assert_eq!(&tee_buf[..t], data);
        assert_eq!(pipe.buffered(), data.len());

        pipe.discard_from_p1(b"HEADER-BYTES-".len()).unwrap();
        assert_eq!(pipe.buffered(), b"PAYLOAD-BYTES-TAIL".len());

        let mut out = [0u8; 8];
        let r1 = pipe.read_from_p1_into(&mut out).unwrap();
        assert_eq!(r1, 8);
        assert_eq!(&out[..r1], b"PAYLOAD-");
        assert_eq!(pipe.buffered(), b"BYTES-TAIL".len());

        let mut rest = [0u8; 32];
        let r2 = pipe.read_from_p1_into(&mut rest).unwrap();
        assert_eq!(r2, b"BYTES-TAIL".len());
        assert_eq!(&rest[..r2], b"BYTES-TAIL");
        assert!(pipe.is_empty());
    }

    #[tokio::test]
    async fn splice_pipe_pool_recycles_only_empty_pairs_and_respects_cap() {
        let pool = SplicePipePool::new(2);
        let p1 = pool.acquire().unwrap();
        let p2 = pool.acquire().unwrap();
        let p3 = pool.acquire().unwrap();
        assert!(p1.is_empty());
        assert!(p2.is_empty());
        assert!(p3.is_empty());

        pool.release(p1);
        pool.release(p2);
        pool.release(p3);
        assert_eq!(pool.idle_len(), 2);

        let (mut writer, reader) = loopback_tcp_pair().await;
        writer.write_all(b"non-empty").await.unwrap();
        let mut dirty = pool.acquire().unwrap();
        assert_eq!(pool.idle_len(), 1);
        let n = dirty.splice_from_tcp(&reader, 1024).await.unwrap();
        assert_eq!(n, b"non-empty".len());
        assert!(!dirty.is_empty());

        pool.release(dirty);
        assert_eq!(
            pool.idle_len(),
            1,
            "non-empty pipe pair must be dropped instead of returned to pool"
        );
    }

    #[test]
    fn splice_syscall_unsupported_classification_and_pool_latch() {
        assert_eq!(DEFAULT_MAX_IDLE_PIPE_PAIRS, 16);

        for errno in [Errno::NOSYS, Errno::PERM, Errno::ACCESS, Errno::INVAL] {
            let err = io::Error::from(errno);
            assert!(
                is_splice_syscall_unsupported(&err),
                "expected {errno:?} to mark splice syscall unsupported"
            );
        }
        for errno in [Errno::PIPE, Errno::AGAIN] {
            let err = io::Error::from(errno);
            assert!(
                !is_splice_syscall_unsupported(&err),
                "expected {errno:?} not to latch global splice disable"
            );
        }

        let pool = SplicePipePool::default();
        let pair = pool.acquire().expect("initial acquire succeeds");
        pool.release(pair);
        assert_eq!(pool.idle_len(), 1);

        pool.mark_unsupported();
        assert_eq!(pool.idle_len(), 0);
        assert!(pool.acquire().is_none());

        let fresh = SplicePipePair::new().unwrap();
        pool.release(fresh);
        assert_eq!(pool.idle_len(), 0);
    }

    #[tokio::test]
    async fn try_splice_from_tcp_returns_would_block_then_splices_on_data() {
        let (mut writer, reader) = loopback_tcp_pair().await;
        let mut pipe = SplicePipePair::new().unwrap();

        let err = pipe
            .try_splice_from_tcp(&reader, 1024)
            .expect_err("empty socket must return WouldBlock without blocking");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(pipe.is_empty());

        writer.write_all(b"hello-splice").await.unwrap();
        reader.readable().await.unwrap();
        let n = pipe.try_splice_from_tcp(&reader, 1024).unwrap();
        assert_eq!(n, b"hello-splice".len());
        assert_eq!(pipe.buffered(), b"hello-splice".len());
    }

    #[test]
    fn live_splice_pipe_pair_budget_tracks_lifecycle_and_recovers_after_exhaustion() {
        static TEST_LIVE_BUDGET: AtomicUsize = AtomicUsize::new(0);
        const TEST_MAX_LIVE: usize = 4;

        assert_eq!(DEFAULT_MAX_IDLE_PIPE_PAIRS, 16);
        assert_eq!(MIN_USEFUL_PIPE_SIZE, 64 * 1024);
        assert_eq!(MAX_LIVE_SPLICE_PIPE_PAIRS, 24);
        assert_eq!(
            PREFERRED_PIPE_SIZES,
            [1024 * 1024, 512 * 1024, 256 * 1024, 128 * 1024, 64 * 1024]
        );

        let pool =
            SplicePipePool::new_with_live_budget_for_test(2, &TEST_LIVE_BUDGET, TEST_MAX_LIVE);
        assert_eq!(pool.max_idle(), 2);

        // Creating pairs increments the live budget counter.
        let p1 = pool.acquire().expect("first pair acquires");
        let p2 = pool.acquire().expect("second pair acquires");
        let p3 = pool.acquire().expect("third pair acquires");
        assert!(p1.capacity() >= MIN_USEFUL_PIPE_SIZE);
        assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), 3);

        // Releasing into idle capacity keeps the live budget constant.
        pool.release(p1);
        pool.release(p2);
        assert_eq!(pool.idle_len(), 2);
        assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), 3);

        // Releasing past max_idle drops the excess pair and decrements the live budget.
        pool.release(p3);
        assert_eq!(pool.idle_len(), 2);
        assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), 2);

        // Pop the 2 idle pairs back out and allocate up to TEST_MAX_LIVE.
        let mut held = Vec::with_capacity(TEST_MAX_LIVE);
        held.push(pool.acquire().expect("idle pair 1"));
        held.push(pool.acquire().expect("idle pair 2"));
        assert_eq!(pool.idle_len(), 0);
        assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), 2);

        while TEST_LIVE_BUDGET.load(Ordering::Acquire) < TEST_MAX_LIVE {
            held.push(pool.acquire().expect("remaining budget acquires"));
        }
        assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), TEST_MAX_LIVE);

        // Exhausting the budget returns WouldBlock / None without latching unsupported.
        let err = SplicePipePair::new_with_budget(&TEST_LIVE_BUDGET, TEST_MAX_LIVE)
            .expect_err("budget exhaustion must fail");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(pool.acquire().is_none());
        assert!(!pool.is_unsupported());

        // Dropping one pair frees a slot and lets acquisition recover immediately.
        held.pop();
        assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), TEST_MAX_LIVE - 1);
        let recovered = pool
            .acquire()
            .expect("dropping one pair must allow immediate recovery");
        assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), TEST_MAX_LIVE);
        drop(recovered);
        drop(held);
        assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), 0);

        // Smoke-check the default process-wide constructor too without exhausting global slots.
        let default_pair = SplicePipePair::new().expect("default splice pipe pair allocates");
        assert!(default_pair.capacity() >= MIN_USEFUL_PIPE_SIZE);
    }
}
