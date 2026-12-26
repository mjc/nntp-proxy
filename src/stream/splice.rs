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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use tokio::io::Interest;
use tokio::net::TcpStream;

const PREFERRED_PIPE_SIZES: [usize; 5] =
    [1024 * 1024, 512 * 1024, 256 * 1024, 128 * 1024, 64 * 1024];
pub(crate) const DEFAULT_MAX_IDLE_PIPE_PAIRS: usize = 16;
const MIN_USEFUL_PIPE_SIZE: usize = 64 * 1024;
// 48 MiB across p1 + p2, safely under Linux's default 64 MiB fs.pipe-user-pages-soft.
const MAX_LIVE_SPLICE_PIPE_BYTES: usize = 48 * 1024 * 1024;

static LIVE_SPLICE_PIPE_BYTES: AtomicUsize = AtomicUsize::new(0);

fn select_target_pipe_size(remaining: usize, max_live_bytes: usize) -> Option<usize> {
    if remaining < 2 * MIN_USEFUL_PIPE_SIZE {
        return None;
    }

    let headroom_target = if remaining >= max_live_bytes / 3 {
        PREFERRED_PIPE_SIZES[0]
    } else if remaining >= max_live_bytes / 6 {
        PREFERRED_PIPE_SIZES[1]
    } else if remaining >= max_live_bytes / 12 {
        PREFERRED_PIPE_SIZES[2]
    } else {
        PREFERRED_PIPE_SIZES[3]
    };

    PREFERRED_PIPE_SIZES
        .into_iter()
        .find(|&size| size <= headroom_target && size.saturating_mul(2) <= remaining)
}

#[derive(Debug)]
struct LivePipePairSlot {
    bytes: usize,
    #[cfg(test)]
    counter: &'static AtomicUsize,
}

impl LivePipePairSlot {
    fn try_acquire() -> Option<(Self, usize)> {
        Self::try_acquire_from(&LIVE_SPLICE_PIPE_BYTES, MAX_LIVE_SPLICE_PIPE_BYTES)
    }

    fn try_acquire_from(
        counter: &'static AtomicUsize,
        max_live_bytes: usize,
    ) -> Option<(Self, usize)> {
        let mut target_pipe_size = 0;
        let mut reserved_bytes = 0;
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                let remaining = max_live_bytes.saturating_sub(current);
                let size = select_target_pipe_size(remaining, max_live_bytes)?;
                let pair_bytes = size.checked_mul(2)?;
                let next = current.checked_add(pair_bytes)?;
                target_pipe_size = size;
                reserved_bytes = pair_bytes;
                Some(next)
            })
            .ok()?;

        Some((
            Self {
                bytes: reserved_bytes,
                #[cfg(test)]
                counter,
            },
            target_pipe_size,
        ))
    }

    fn budget_counter(&self) -> &'static AtomicUsize {
        #[cfg(test)]
        {
            self.counter
        }
        #[cfg(not(test))]
        {
            &LIVE_SPLICE_PIPE_BYTES
        }
    }

    fn try_adjust_to_actual(
        &mut self,
        actual_bytes: usize,
        max_live_bytes: usize,
    ) -> io::Result<()> {
        let counter = self.budget_counter();
        match actual_bytes.cmp(&self.bytes) {
            std::cmp::Ordering::Less => {
                let refund = self.bytes - actual_bytes;
                counter.fetch_sub(refund, Ordering::Release);
                self.bytes = actual_bytes;
            }
            std::cmp::Ordering::Greater => {
                let extra = actual_bytes - self.bytes;
                counter
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                        current
                            .checked_add(extra)
                            .filter(|&next| next <= max_live_bytes)
                    })
                    .map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "splice pipe actual capacity exceeds live byte budget",
                        )
                    })?;
                self.bytes = actual_bytes;
            }
            std::cmp::Ordering::Equal => {}
        }
        Ok(())
    }
}

impl Drop for LivePipePairSlot {
    fn drop(&mut self) {
        self.budget_counter()
            .fetch_sub(self.bytes, Ordering::Release);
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

fn configure_pipe_size(fd: &OwnedFd, target_pipe_size: usize) -> io::Result<()> {
    for size in PREFERRED_PIPE_SIZES
        .into_iter()
        .filter(|&size| size <= target_pipe_size && size >= MIN_USEFUL_PIPE_SIZE)
    {
        match fcntl_setpipe_size(fd, size) {
            Ok(_) => return Ok(()),
            Err(Errno::PERM | Errno::INVAL | Errno::NOMEM) => continue,
            Err(err) => return Err(io::Error::from(err)),
        }
    }
    Ok(())
}

/// L2-resident scratch buffer size for scanning `p2` bytes via `read(2)`.
///
/// Sizing this well below per-core L2 cache keeps `_copy_to_iter` writes hot
/// for the immediately following SIMD terminator scan while avoiding re-copying
/// pipelined bytes belonging to subsequent responses.
const SPLICE_SCAN_CHUNK_BYTES: usize = 64 * 1024;

/// Page-aligned 4 KiB block backing `SplicePipePair::scan_buf`.
///
/// Guarantees `(ptr as usize) % 4096 == 0` so `read(p2, ...)` never lands in a
/// CPU ERMS `rep movsb` 4K-aliasing offset window (`mod 4096 in 1..=31` on Zen 3).
#[repr(C, align(4096))]
struct AlignedScanPage([u8; 4096]);

impl std::fmt::Debug for AlignedScanPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AlignedScanPage(..)")
    }
}

/// Owned page-aligned byte buffer for scanning splice pipe `p2`.
#[derive(Debug)]
struct AlignedScanBuf {
    pages: Box<[AlignedScanPage]>,
    len: usize,
}

impl AlignedScanBuf {
    fn new(len: usize) -> Self {
        const PAGE: usize = 4096;
        let page_count = len.div_ceil(PAGE);
        let pages = (0..page_count)
            .map(|_| AlignedScanPage([0u8; PAGE]))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self { pages, len }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        // SAFETY: `AlignedScanPage` is `#[repr(C, align(4096))]` wrapping `[u8; 4096]`
        // with no padding, and `self.len <= self.pages.len() * 4096`.
        unsafe { std::slice::from_raw_parts(self.pages.as_ptr().cast::<u8>(), self.len) }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `AlignedScanPage` is `#[repr(C, align(4096))]` wrapping `[u8; 4096]`
        // with no padding, and `self.len <= self.pages.len() * 4096`.
        unsafe { std::slice::from_raw_parts_mut(self.pages.as_mut_ptr().cast::<u8>(), self.len) }
    }
}

impl std::ops::Deref for AlignedScanBuf {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl std::ops::DerefMut for AlignedScanBuf {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        self.as_mut_slice()
    }
}

// Per-pair scripts leave concurrent tests alone. A short transfer still
// uses the real kernel pipes so the next operation sees the exact remainder.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipeOp {
    Receive,
    Tee,
    Scan,
    Send,
    Drain,
    Discard,
}

/// Paired kernel pipes (`p1` for zero-copy socket transfer, `p2` for `tee` inspection).
///
/// `p1` holds unread backend bytes waiting to be spliced to the client.
/// `p2` and `scan_buf[scan_pos..scan_end]` hold already-`tee`'d bytes waiting
/// to be framed so trailing pipelined responses are never `tee`'d or copied
/// more than once: `scanned_in_p1 + (scan_end - scan_pos) + p2_buffered <= p1_buffered`.
#[derive(Debug)]
pub(crate) struct SplicePipePair {
    p1_read: OwnedFd,
    p1_write: OwnedFd,
    p2_read: OwnedFd,
    p2_write: OwnedFd,
    capacity: usize,
    p1_buffered: usize,
    p2_buffered: usize,
    scan_buf: AlignedScanBuf,
    scan_pos: usize,
    scan_end: usize,
    scanned_in_p1: usize,
    #[cfg(test)]
    script: std::collections::VecDeque<(PipeOp, Result<usize, Errno>)>,
    _live_slot: LivePipePairSlot,
}

impl SplicePipePair {
    #[cfg(test)]
    pub(crate) fn script(&mut self, op: PipeOp, result: Result<usize, Errno>) {
        self.script.push_back((op, result));
    }

    #[cfg(test)]
    fn test_limit(&mut self, op: PipeOp, limit: usize) -> io::Result<usize> {
        if self.script.front().is_some_and(|(next, _)| *next == op) {
            let (_, result) = self.script.pop_front().unwrap();
            return Ok(limit.min(result?));
        }
        Ok(limit)
    }

    /// Allocate a non-blocking `CLOEXEC` pipe pair sized from remaining process pipe budget.
    pub(crate) fn new() -> io::Result<Self> {
        let (live_slot, target_pipe_size) = LivePipePairSlot::try_acquire().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "process splice pipe byte budget exhausted",
            )
        })?;
        Self::new_with_slot(live_slot, target_pipe_size, MAX_LIVE_SPLICE_PIPE_BYTES)
    }

    #[cfg(test)]
    fn new_with_budget(counter: &'static AtomicUsize, max_live_bytes: usize) -> io::Result<Self> {
        let (live_slot, target_pipe_size) =
            LivePipePairSlot::try_acquire_from(counter, max_live_bytes).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "process splice pipe byte budget exhausted",
                )
            })?;
        Self::new_with_slot(live_slot, target_pipe_size, max_live_bytes)
    }

    fn new_with_slot(
        mut live_slot: LivePipePairSlot,
        target_pipe_size: usize,
        max_live_bytes: usize,
    ) -> io::Result<Self> {
        let (p1_read, p1_write) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).map_err(io::Error::from)?;
        let (p2_read, p2_write) =
            pipe_with(PipeFlags::CLOEXEC | PipeFlags::NONBLOCK).map_err(io::Error::from)?;

        configure_pipe_size(&p1_write, target_pipe_size)?;
        configure_pipe_size(&p2_write, target_pipe_size)?;

        let cap1 = fcntl_getpipe_size(&p1_read).map_err(io::Error::from)?;
        let cap2 = fcntl_getpipe_size(&p2_read).map_err(io::Error::from)?;
        let capacity = cap1.min(cap2);
        if capacity < MIN_USEFUL_PIPE_SIZE {
            return Err(io::Error::other(
                "splice pipe capacity below minimum threshold",
            ));
        }

        live_slot.try_adjust_to_actual(cap1.saturating_add(cap2), max_live_bytes)?;

        Ok(Self {
            p1_read,
            p1_write,
            p2_read,
            p2_write,
            capacity,
            p1_buffered: 0,
            p2_buffered: 0,
            scan_buf: AlignedScanBuf::new(capacity.min(SPLICE_SCAN_CHUNK_BYTES)),
            scan_pos: 0,
            scan_end: 0,
            scanned_in_p1: 0,
            #[cfg(test)]
            script: Default::default(),
            _live_slot: live_slot,
        })
    }

    #[cfg(test)]
    pub(crate) const fn capacity(&self) -> usize {
        self.capacity
    }

    #[cfg(test)]
    const fn live_bytes(&self) -> usize {
        self._live_slot.bytes
    }

    /// Returns `true` when no unread bytes remain buffered in `p1` or its scan mirror.
    #[inline]
    pub(crate) const fn is_empty(&self) -> bool {
        self.p1_buffered == 0
            && self.p2_buffered == 0
            && self.scan_pos == self.scan_end
            && self.scanned_in_p1 == 0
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
        debug_assert_eq!(self.p2_buffered, 0);
        debug_assert_eq!(self.scan_pos, self.scan_end);
        debug_assert_eq!(self.scanned_in_p1, 0);
        #[cfg(test)]
        let max_len = self.test_limit(PipeOp::Receive, max_len)?;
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
        let mut cursor = dst;
        match op {
            TestPipeReadOp::Tee => self.tee_and_read_into_buf(&mut cursor),
            TestPipeReadOp::Drain => self.read_from_p1_into_buf(&mut cursor),
        }
    }

    #[cfg(test)]
    fn tee_and_read_into(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.read_via_uninit(dst, TestPipeReadOp::Tee)
    }

    /// Ensure at least `min_bytes` (or all remaining mirrored bytes) are available
    /// in the L2-resident scan buffer without re-copying bytes already read from `p2`.
    pub(crate) fn fill_scan_buf_if_short(&mut self, min_bytes: usize) -> io::Result<&[u8]> {
        #[cfg(test)]
        self.test_limit(PipeOp::Scan, min_bytes)?;
        let unread = self.scan_end - self.scan_pos;
        if unread >= min_bytes {
            return Ok(&self.scan_buf[self.scan_pos..self.scan_end]);
        }

        if self.p2_buffered == 0 && unread == 0 && self.scanned_in_p1 == 0 && self.p1_buffered > 0 {
            self.p2_buffered = self.tee_to_p2(self.p1_buffered)?;
        }

        if self.p2_buffered > 0 {
            if self.scan_pos > 0 {
                if unread > 0 {
                    self.scan_buf.copy_within(self.scan_pos..self.scan_end, 0);
                }
                self.scan_pos = 0;
                self.scan_end = unread;
            }
            let target = (self.scan_end + self.p2_buffered).min(self.scan_buf.len());
            while self.scan_end < target {
                match rustix::io::read(&self.p2_read, &mut self.scan_buf[self.scan_end..target]) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "pipe p2 returned unexpected EOF while refilling scan buffer",
                        ));
                    }
                    Ok(n) => {
                        self.scan_end += n;
                        self.p2_buffered -= n;
                    }
                    Err(err) if err == Errno::INTR => continue,
                    Err(err) => return Err(io::Error::from(err)),
                }
            }
        }

        Ok(&self.scan_buf[self.scan_pos..self.scan_end])
    }

    /// Return the next non-empty slice of unscanned bytes from the L2-resident
    /// scan buffer, refilling from `p2` (or `tee`'ing `p1` when `p2` is empty)
    /// as needed. Returns an empty slice once all currently mirrored bytes have
    /// been scanned.
    pub(crate) fn next_scan_chunk(&mut self) -> io::Result<&[u8]> {
        self.fill_scan_buf_if_short(1)
    }

    /// Mark `len` leading bytes of the current scan slice as framed for the active
    /// response so they stay aligned with `p1` without being rescanned.
    #[inline]
    pub(crate) fn consume_scan_bytes(&mut self, len: usize) {
        debug_assert!(len <= self.scan_end - self.scan_pos);
        self.scan_pos += len;
        if self.scan_pos == self.scan_end {
            self.scan_pos = 0;
            self.scan_end = 0;
        }
        self.scanned_in_p1 += len;
    }

    /// Drain any unread mirrored bytes from `p2` and clear the scan buffer while
    /// leaving `p1` untouched. Used only on fallback/drain paths.
    pub(crate) fn discard_p2_and_scan_cache(&mut self) -> io::Result<()> {
        self.scan_pos = 0;
        self.scan_end = 0;
        self.scanned_in_p1 = 0;
        while self.p2_buffered > 0 {
            let want = self.p2_buffered.min(self.scan_buf.len());
            match rustix::io::read(&self.p2_read, &mut self.scan_buf[..want]) {
                Ok(0) => {
                    self.p2_buffered = 0;
                    break;
                }
                Ok(n) => self.p2_buffered -= n,
                Err(err) if err == Errno::INTR => continue,
                Err(err) => return Err(io::Error::from(err)),
            }
        }
        Ok(())
    }

    /// Duplicate up to `min(p1_buffered, dst.remaining_mut())` bytes via `tee`
    /// into `p2` and drain all `tee`'d bytes into `dst` without consuming `p1`.
    ///
    /// Keeps `advance_mut` adjacent to `rustix::io::read`'s initialized prefix
    /// slice so callers never touch uninitialized storage or `unsafe`.
    pub(crate) fn tee_and_read_into_buf<B: bytes::BufMut>(
        &mut self,
        dst: &mut B,
    ) -> io::Result<usize> {
        let max_len = dst.remaining_mut();
        #[cfg(test)]
        let max_len = self.test_limit(PipeOp::Tee, max_len)?;
        if max_len == 0 {
            return Ok(0);
        }
        let t = self.tee_to_p2(max_len)?;
        if t == 0 {
            return Ok(0);
        }

        let mut got = 0;
        while got < t {
            let chunk = dst.chunk_mut();
            let chunk_len = chunk.len().min(t - got);
            if chunk_len == 0 {
                break;
            }
            // SAFETY: `chunk.as_uninit_slice_mut()` exposes `chunk_len` valid uninit
            // bytes owned by `dst`; `rustix::io::read` returns `init`, proving the
            // leading `init.len()` bytes were initialized.
            let n = {
                let slice = unsafe { &mut chunk.as_uninit_slice_mut()[..chunk_len] };
                match rustix::io::read(&self.p2_read, slice) {
                    Ok(([], _)) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "pipe p2 returned unexpected EOF after tee",
                        ));
                    }
                    Ok((init, _)) => init.len(),
                    Err(err) if err == Errno::INTR => continue,
                    Err(err) => return Err(io::Error::from(err)),
                }
            };
            // SAFETY: `rustix::io::read` initialized the leading `n` bytes of `chunk`.
            unsafe {
                dst.advance_mut(n);
            }
            got += n;
        }
        Ok(got)
    }

    /// Splice exactly `len` buffered bytes from `p1` into `tcp`.
    ///
    /// On error, `p1_buffered` reflects the exact remaining unspliced byte count.
    ///
    /// # Panics
    /// Panics if `len > self.p1_buffered`.
    pub(crate) async fn splice_to_tcp(&mut self, tcp: &TcpStream, len: usize) -> io::Result<usize> {
        self.splice_to_tcp_with_policy(tcp, len, super::write_idle::WritePolicy::Dedicated)
            .await
    }

    pub(crate) async fn splice_to_tcp_with_policy(
        &mut self,
        tcp: &TcpStream,
        mut len: usize,
        policy: super::write_idle::WritePolicy,
    ) -> io::Result<usize> {
        assert!(
            len <= self.p1_buffered,
            "splice_to_tcp length ({len}) exceeds buffered bytes ({})",
            self.p1_buffered
        );
        let mut total = 0;
        while len > 0 {
            #[cfg(test)]
            let chunk_len = self.test_limit(PipeOp::Send, len)?;
            #[cfg(not(test))]
            let chunk_len = len;
            let write = tcp.async_io(Interest::WRITABLE, || {
                loop {
                    match splice(
                        &self.p1_read,
                        None,
                        tcp,
                        None,
                        chunk_len,
                        SpliceFlags::NONBLOCK | SpliceFlags::MOVE,
                    ) {
                        Ok(n) => return Ok(n),
                        Err(err) if err == Errno::INTR => continue,
                        Err(err) => return Err(io::Error::from(err)),
                    }
                }
            });
            let written = policy.write_once(write).await?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "splice from pipe p1 to tcp socket wrote 0 bytes",
                ));
            }
            self.p1_buffered -= written;
            self.scanned_in_p1 = self.scanned_in_p1.saturating_sub(written);
            len -= written;
            total += written;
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
        #[cfg(test)]
        self.test_limit(PipeOp::Discard, len)?;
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
                    self.scanned_in_p1 = self.scanned_in_p1.saturating_sub(n);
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

    /// Drain up to `min(p1_buffered, dst.remaining_mut())` bytes from `p1` into `dst`.
    ///
    /// Keeps `advance_mut` adjacent to `rustix::io::read`'s initialized prefix
    /// slice so callers never touch uninitialized storage or `unsafe`.
    pub(crate) fn read_from_p1_into_buf<B: bytes::BufMut>(
        &mut self,
        dst: &mut B,
    ) -> io::Result<usize> {
        let want = self.p1_buffered.min(dst.remaining_mut());
        #[cfg(test)]
        let want = self.test_limit(PipeOp::Drain, want)?;
        if want == 0 {
            return Ok(0);
        }
        let mut got = 0;
        while got < want {
            let chunk = dst.chunk_mut();
            let chunk_len = chunk.len().min(want - got);
            if chunk_len == 0 {
                break;
            }
            // SAFETY: `chunk.as_uninit_slice_mut()` exposes `chunk_len` valid uninit
            // bytes owned by `dst`; `rustix::io::read` returns `init`, proving the
            // leading `init.len()` bytes were initialized.
            let n = {
                let slice = unsafe { &mut chunk.as_uninit_slice_mut()[..chunk_len] };
                match rustix::io::read(&self.p1_read, slice) {
                    Ok(([], _)) => break,
                    Ok((init, _)) => init.len(),
                    Err(err) if err == Errno::INTR => continue,
                    Err(err) => return Err(io::Error::from(err)),
                }
            };
            // SAFETY: `rustix::io::read` initialized the leading `n` bytes of `chunk`.
            unsafe {
                dst.advance_mut(n);
            }
            self.p1_buffered -= n;
            self.scanned_in_p1 = self.scanned_in_p1.saturating_sub(n);
            got += n;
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
        if self.max_idle > 0 {
            let popped = {
                let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
                idle.pop()
            };
            if let Some(pair) = popped {
                debug_assert!(pair.is_empty());
                return Some(pair);
            }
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

    fn try_new_test_pipe() -> Option<SplicePipePair> {
        match SplicePipePair::new() {
            Ok(pair) => Some(pair),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::InvalidInput
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::Other
                ) =>
            {
                None
            }
            Err(err) => panic!("unexpected splice pipe error: {err}"),
        }
    }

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

        let Some(mut pipe) = try_new_test_pipe() else {
            return;
        };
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

        let Some(mut pipe) = try_new_test_pipe() else {
            return;
        };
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
    async fn every_short_mirror_and_drain_limit_preserves_the_pipe_contents() {
        let pool = SplicePipePool::new(0);
        let Some(mut pipe) = pool.acquire() else {
            return;
        };
        let (mut writer, reader) = loopback_tcp_pair().await;
        let input = b"abc123";
        for mirror in 0..=input.len() + 1 {
            for drain in 0..=input.len() + 1 {
                assert!(pipe.is_empty());
                assert_eq!(pipe.try_splice_from_tcp(&reader, 0).unwrap(), 0);
                assert_eq!(pipe.splice_from_tcp(&reader, 0).await.unwrap(), 0);
                let mut dst = [0; 7];
                assert_eq!(
                    pipe.tee_and_read_into_buf(&mut dst.as_mut_slice()).unwrap(),
                    0
                );
                writer.write_all(input).await.unwrap();
                let n = pipe.splice_from_tcp(&reader, input.len()).await.unwrap();
                assert_eq!(n, input.len());
                let copied = pipe.tee_and_read_into_buf(&mut &mut dst[..mirror]).unwrap();
                assert_eq!(copied, mirror.min(n));
                assert_eq!(&dst[..copied], &input[..copied]);
                assert_eq!(pipe.buffered(), n);
                dst.fill(0);
                let consumed = pipe.read_from_p1_into_buf(&mut &mut dst[..drain]).unwrap();
                assert_eq!(consumed, drain.min(n));
                assert_eq!(pipe.buffered(), n - consumed);
                let rest = pipe
                    .read_from_p1_into_buf(&mut &mut dst[consumed..])
                    .unwrap();
                assert_eq!(rest, n - consumed);
                assert_eq!(&dst[..n], input);
            }
        }
        pool.release(pipe);
        assert_eq!(pool.idle_len(), 0);
    }

    #[tokio::test]
    async fn splice_pipe_pool_recycles_only_empty_pairs_and_respects_cap() {
        let pool = SplicePipePool::new(2);
        let (Some(p1), Some(p2), Some(p3)) = (pool.acquire(), pool.acquire(), pool.acquire())
        else {
            return;
        };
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
        if let Some(pair) = pool.acquire() {
            pool.release(pair);
            assert_eq!(pool.idle_len(), 1);
        }

        pool.mark_unsupported();
        assert_eq!(pool.idle_len(), 0);
        assert!(pool.acquire().is_none());

        if let Some(fresh) = try_new_test_pipe() {
            pool.release(fresh);
            assert_eq!(pool.idle_len(), 0);
        }
    }

    #[tokio::test]
    async fn try_splice_from_tcp_returns_would_block_then_splices_on_data() {
        let (mut writer, reader) = loopback_tcp_pair().await;
        let Some(mut pipe) = try_new_test_pipe() else {
            return;
        };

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
    fn select_target_pipe_size_scales_with_headroom_and_clamps_to_remaining() {
        let budget = MAX_LIVE_SPLICE_PIPE_BYTES;
        assert_eq!(select_target_pipe_size(budget, budget), Some(1024 * 1024));
        assert_eq!(
            select_target_pipe_size(budget / 3, budget),
            Some(1024 * 1024)
        );
        assert_eq!(
            select_target_pipe_size(budget / 3 - 1, budget),
            Some(512 * 1024)
        );
        assert_eq!(
            select_target_pipe_size(budget / 6, budget),
            Some(512 * 1024)
        );
        assert_eq!(
            select_target_pipe_size(budget / 6 - 1, budget),
            Some(256 * 1024)
        );
        assert_eq!(
            select_target_pipe_size(budget / 12, budget),
            Some(256 * 1024)
        );
        assert_eq!(
            select_target_pipe_size(budget / 12 - 1, budget),
            Some(128 * 1024)
        );
        assert_eq!(
            select_target_pipe_size(2 * MIN_USEFUL_PIPE_SIZE, budget),
            Some(64 * 1024)
        );
        assert_eq!(
            select_target_pipe_size(2 * MIN_USEFUL_PIPE_SIZE - 1, budget),
            None
        );

        // Even when remaining >= 1/3 of a tiny budget, clamp so 2 * target <= remaining.
        let small_budget = 512 * 1024;
        assert_eq!(
            select_target_pipe_size(small_budget, small_budget),
            Some(256 * 1024)
        );
        assert_eq!(
            select_target_pipe_size(384 * 1024, small_budget),
            Some(128 * 1024)
        );
    }

    #[test]
    fn live_pipe_pair_slot_refunds_smaller_actual_and_adjusts_larger_actual_within_cap() {
        static TEST_SLOT_BUDGET: AtomicUsize = AtomicUsize::new(0);
        const MAX_BUDGET: usize = 4 * 1024 * 1024;

        let (mut slot, target) =
            LivePipePairSlot::try_acquire_from(&TEST_SLOT_BUDGET, MAX_BUDGET).unwrap();
        assert_eq!(target, 1024 * 1024);
        assert_eq!(TEST_SLOT_BUDGET.load(Ordering::Acquire), 2 * 1024 * 1024);

        // Smaller kernel size refunds the unused difference immediately.
        slot.try_adjust_to_actual(512 * 1024, MAX_BUDGET).unwrap();
        assert_eq!(TEST_SLOT_BUDGET.load(Ordering::Acquire), 512 * 1024);

        // Larger kernel-rounded size adjusts upward accurately without underflow on Drop.
        slot.try_adjust_to_actual(520 * 1024, MAX_BUDGET).unwrap();
        assert_eq!(TEST_SLOT_BUDGET.load(Ordering::Acquire), 520 * 1024);

        drop(slot);
        assert_eq!(TEST_SLOT_BUDGET.load(Ordering::Acquire), 0);
    }

    #[test]
    fn live_pipe_pair_slot_enforces_cap_on_exhaustion_recovery_and_try_adjust_to_actual() {
        static TEST_SLOT_CAP_BUDGET: AtomicUsize = AtomicUsize::new(0);
        const MAX_BUDGET: usize = 4 * 1024 * 1024;

        let (first, first_target) =
            LivePipePairSlot::try_acquire_from(&TEST_SLOT_CAP_BUDGET, MAX_BUDGET).unwrap();
        assert_eq!(first_target, 1024 * 1024);
        assert_eq!(
            TEST_SLOT_CAP_BUDGET.load(Ordering::Acquire),
            2 * 1024 * 1024
        );

        let (mut second, second_target) =
            LivePipePairSlot::try_acquire_from(&TEST_SLOT_CAP_BUDGET, MAX_BUDGET).unwrap();
        assert_eq!(second_target, 1024 * 1024);
        assert_eq!(
            TEST_SLOT_CAP_BUDGET.load(Ordering::Acquire),
            4 * 1024 * 1024
        );

        // Reconciling a larger actual capacity with insufficient headroom fails with WouldBlock
        // and leaves the reservation intact until Drop.
        let err = second
            .try_adjust_to_actual(2 * 1024 * 1024 + 64 * 1024, MAX_BUDGET)
            .expect_err("exceeding live byte budget during reconciliation must fail");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(second.bytes, 2 * 1024 * 1024);
        assert_eq!(
            TEST_SLOT_CAP_BUDGET.load(Ordering::Acquire),
            4 * 1024 * 1024
        );

        let mut held = vec![first, second];
        while let Some((slot, _target)) =
            LivePipePairSlot::try_acquire_from(&TEST_SLOT_CAP_BUDGET, MAX_BUDGET)
        {
            held.push(slot);
        }

        let used_at_exhaustion = TEST_SLOT_CAP_BUDGET.load(Ordering::Acquire);
        assert!(used_at_exhaustion <= MAX_BUDGET);
        assert!(MAX_BUDGET - used_at_exhaustion < 2 * MIN_USEFUL_PIPE_SIZE);
        assert!(LivePipePairSlot::try_acquire_from(&TEST_SLOT_CAP_BUDGET, MAX_BUDGET).is_none());

        // Dropping one slot refunds its reservation and allows immediate recovery.
        let dropped = held.pop().expect("at least one held slot");
        let dropped_bytes = dropped.bytes;
        drop(dropped);
        assert_eq!(
            TEST_SLOT_CAP_BUDGET.load(Ordering::Acquire),
            used_at_exhaustion - dropped_bytes
        );

        let (recovered, _) = LivePipePairSlot::try_acquire_from(&TEST_SLOT_CAP_BUDGET, MAX_BUDGET)
            .expect("dropping one slot must allow immediate recovery");
        assert!(TEST_SLOT_CAP_BUDGET.load(Ordering::Acquire) <= MAX_BUDGET);

        drop(recovered);
        drop(held);
        assert_eq!(TEST_SLOT_CAP_BUDGET.load(Ordering::Acquire), 0);
    }

    #[test]
    fn live_splice_pipe_pool_reconciles_actual_capacity_and_reuses_idle_pairs() {
        static TEST_LIVE_BUDGET: AtomicUsize = AtomicUsize::new(0);
        const TEST_MAX_LIVE_BYTES: usize = 4 * 1024 * 1024;

        assert_eq!(DEFAULT_MAX_IDLE_PIPE_PAIRS, 16);
        assert_eq!(MIN_USEFUL_PIPE_SIZE, 64 * 1024);
        assert_eq!(MAX_LIVE_SPLICE_PIPE_BYTES, 48 * 1024 * 1024);
        assert_eq!(
            PREFERRED_PIPE_SIZES,
            [1024 * 1024, 512 * 1024, 256 * 1024, 128 * 1024, 64 * 1024]
        );

        let pool = SplicePipePool::new_with_live_budget_for_test(
            2,
            &TEST_LIVE_BUDGET,
            TEST_MAX_LIVE_BYTES,
        );
        assert_eq!(pool.max_idle(), 2);

        // Exhausting the application byte budget returns None without latching unsupported.
        static TEST_EXHAUSTED_BUDGET: AtomicUsize = AtomicUsize::new(0);
        let exhausted_pool = SplicePipePool::new_with_live_budget_for_test(
            2,
            &TEST_EXHAUSTED_BUDGET,
            MIN_USEFUL_PIPE_SIZE,
        );
        assert!(exhausted_pool.acquire().is_none());
        assert!(!exhausted_pool.is_unsupported());

        // First pair sees full 4 MiB headroom -> targets 1 MiB pipes (2 MiB pair) if kernel allows.
        let Some(p1) = pool.acquire() else {
            assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), 0);
            return;
        };
        assert!(p1.capacity() >= MIN_USEFUL_PIPE_SIZE);
        let p1_bytes = p1.live_bytes();
        assert!(p1_bytes >= 2 * p1.capacity());
        assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), p1_bytes);

        // Second pair sees reduced headroom and automatically shrinks target pipe size.
        let Some(p2) = pool.acquire() else {
            drop(p1);
            assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), 0);
            return;
        };
        let p2_bytes = p2.live_bytes();
        assert!(p2_bytes >= 2 * p2.capacity());
        assert!(p2_bytes <= p1_bytes);
        assert_eq!(
            TEST_LIVE_BUDGET.load(Ordering::Acquire),
            p1_bytes + p2_bytes
        );

        let Some(p3) = pool.acquire() else {
            drop(p2);
            drop(p1);
            assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), 0);
            return;
        };
        let p3_bytes = p3.live_bytes();
        assert!(p3_bytes >= 2 * p3.capacity());
        assert_eq!(
            TEST_LIVE_BUDGET.load(Ordering::Acquire),
            p1_bytes + p2_bytes + p3_bytes
        );

        // Releasing into idle capacity keeps the live byte budget constant.
        pool.release(p1);
        pool.release(p2);
        assert_eq!(pool.idle_len(), 2);
        assert_eq!(
            TEST_LIVE_BUDGET.load(Ordering::Acquire),
            p1_bytes + p2_bytes + p3_bytes
        );

        // Releasing past max_idle drops the excess pair and refunds its bytes.
        pool.release(p3);
        assert_eq!(pool.idle_len(), 2);
        assert_eq!(
            TEST_LIVE_BUDGET.load(Ordering::Acquire),
            p1_bytes + p2_bytes
        );

        // Popping the 2 idle pairs reuses existing live bytes without double-charging.
        let idle1 = pool.acquire().expect("idle pair 1");
        let idle2 = pool.acquire().expect("idle pair 2");
        assert_eq!(pool.idle_len(), 0);
        assert_eq!(
            TEST_LIVE_BUDGET.load(Ordering::Acquire),
            p1_bytes + p2_bytes
        );
        drop(idle1);
        drop(idle2);
        assert_eq!(TEST_LIVE_BUDGET.load(Ordering::Acquire), 0);

        // Smoke-check the default process-wide constructor if kernel pipe growth is allowed.
        if let Some(default_pair) = try_new_test_pipe() {
            assert!(default_pair.capacity() >= MIN_USEFUL_PIPE_SIZE);
        }
    }

    #[tokio::test]
    async fn persistent_p2_scan_serves_pipelined_tail_without_recopying() {
        let Some(mut pipe) = try_new_test_pipe() else {
            return;
        };
        let (mut sender, src_tcp) = loopback_tcp_pair().await;
        let (mut receiver, dst_tcp) = loopback_tcp_pair().await;

        let cap = pipe.capacity();
        let total = cap.min(320 * 1024);
        let payload: Vec<u8> = (0..total).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
        let expected = payload.clone();

        let payload_len = payload.len();
        let send_task = tokio::spawn(async move {
            sender.write_all(&payload).await.unwrap();
        });
        // Wait for the sender write to land in loopback socket buffers so one
        // splice_from_tcp pulls a multi-tile pipelined chunk (> 64 KiB).
        send_task.await.unwrap();
        let recv_task = tokio::spawn(async move {
            let mut got = vec![0u8; payload_len];
            receiver.read_exact(&mut got).await.unwrap();
            got
        });

        let loaded = match pipe.splice_from_tcp(&src_tcp, total).await {
            Ok(n) => n,
            Err(err) if is_splice_syscall_unsupported(&err) => return,
            Err(err) => panic!("splice_from_tcp failed: {err}"),
        };
        assert!(
            loaded > 1024,
            "expected multi-kilobyte splice, got {loaded}"
        );
        let first_len = (loaded / 2) + 37;
        let second_len = loaded - first_len;
        assert!(second_len > 0);

        // Scan first logical response across scan tiles and stop at first_len.
        let mut scanned1 = Vec::with_capacity(first_len);
        while scanned1.len() < first_len {
            let chunk = match pipe.next_scan_chunk() {
                Ok(chunk) => chunk,
                Err(err) if is_splice_syscall_unsupported(&err) => return,
                Err(err) => panic!("next_scan_chunk failed: {err}"),
            };
            assert!(!chunk.is_empty());
            let take = (first_len - scanned1.len()).min(chunk.len());
            scanned1.extend_from_slice(&chunk[..take]);
            pipe.consume_scan_bytes(take);
        }
        assert_eq!(scanned1, expected[..first_len]);

        // Splice only the first logical response out of p1.
        let sent1 = pipe.splice_to_tcp(&dst_tcp, first_len).await.unwrap();
        assert_eq!(sent1, first_len);
        assert_eq!(pipe.buffered(), second_len);
        assert!(!pipe.is_empty());

        // Scan second logical response directly from persistent scan_buf + p2.
        let mut scanned2 = Vec::with_capacity(second_len);
        if second_len > 0 {
            let head = pipe.fill_scan_buf_if_short(512).unwrap();
            assert!(!head.is_empty());
            let take = second_len.min(head.len());
            scanned2.extend_from_slice(&head[..take]);
            pipe.consume_scan_bytes(take);
            while scanned2.len() < second_len {
                let chunk = pipe.next_scan_chunk().unwrap();
                assert!(!chunk.is_empty());
                let take = (second_len - scanned2.len()).min(chunk.len());
                scanned2.extend_from_slice(&chunk[..take]);
                pipe.consume_scan_bytes(take);
            }
            assert_eq!(scanned2, expected[first_len..loaded]);

            let sent2 = pipe.splice_to_tcp(&dst_tcp, second_len).await.unwrap();
            assert_eq!(sent2, second_len);
        }

        assert!(pipe.is_empty());

        // Drain any remaining bytes if initial splice_from_tcp was partial so recv_task finishes.
        let mut offset = loaded;
        while offset < total {
            let n = pipe
                .splice_from_tcp(&src_tcp, total - offset)
                .await
                .unwrap();
            let sent = pipe.splice_to_tcp(&dst_tcp, n).await.unwrap();
            assert_eq!(sent, n);
            offset += n;
        }
        assert!(pipe.is_empty());

        assert_eq!(recv_task.await.unwrap(), expected);
    }

    #[tokio::test]
    async fn discard_p2_and_scan_cache_preserves_p1_bytes_for_fallback_drain() {
        let Some(mut pipe) = try_new_test_pipe() else {
            return;
        };
        let (mut sender, src_tcp) = loopback_tcp_pair().await;

        let payload: Vec<u8> = (0usize..(128 * 1024)).map(|i| (i & 0xff) as u8).collect();
        let expected = payload.clone();
        let send_task = tokio::spawn(async move {
            sender.write_all(&payload).await.unwrap();
        });

        let mut loaded = 0;
        while loaded == 0 {
            match pipe.splice_from_tcp(&src_tcp, expected.len()).await {
                Ok(n) => loaded = n,
                Err(err) if is_splice_syscall_unsupported(&err) => return,
                Err(err) => panic!("splice_from_tcp failed: {err}"),
            }
        }

        // Tee into p2 and read the first scan tile without consuming p1.
        let head = match pipe.fill_scan_buf_if_short(512) {
            Ok(head) => head,
            Err(err) if is_splice_syscall_unsupported(&err) => return,
            Err(err) => panic!("fill_scan_buf_if_short failed: {err}"),
        };
        assert!(!head.is_empty());

        pipe.discard_p2_and_scan_cache().unwrap();
        assert_eq!(pipe.buffered(), loaded);

        // Draining p1 must still yield every single byte in exact wire order.
        let mut drained = vec![0u8; loaded];
        let n = pipe.read_from_p1_into(&mut drained).unwrap();
        assert_eq!(n, loaded);
        assert_eq!(drained, expected[..loaded]);
        assert!(pipe.is_empty());

        send_task.abort();
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(128))]

        #[test]
        fn prop_select_target_pipe_size_is_bounded_and_monotonic(
            max_live_bytes in 0usize..=(128 * 1024 * 1024),
            rem_a in 0usize..=(128 * 1024 * 1024),
            rem_b in 0usize..=(128 * 1024 * 1024),
        ) {
            let max_live = max_live_bytes.max(1);
            let lo = rem_a.min(rem_b).min(max_live);
            let hi = rem_a.max(rem_b).min(max_live);

            let res_lo = select_target_pipe_size(lo, max_live);
            let res_hi = select_target_pipe_size(hi, max_live);

            for (rem, res) in [(lo, res_lo), (hi, res_hi)] {
                if rem < 2 * MIN_USEFUL_PIPE_SIZE {
                    proptest::prop_assert_eq!(res, None);
                } else {
                    let size = res.expect("sufficient remaining budget must select a pipe size");
                    proptest::prop_assert!(PREFERRED_PIPE_SIZES.contains(&size));
                    proptest::prop_assert!(size >= MIN_USEFUL_PIPE_SIZE);
                    proptest::prop_assert!(size.saturating_mul(2) <= rem);
                }
            }

            if let Some(sz_lo) = res_lo {
                let sz_hi = res_hi.expect("higher remaining budget must also select a pipe size");
                proptest::prop_assert!(sz_lo <= sz_hi);
            }
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(24))]

        #[test]
        fn prop_splice_pipe_pair_conserves_bytes_across_arbitrary_tee_and_splice_chunks(
            payload in proptest::collection::vec(proptest::prelude::any::<u8>(), 1..=8192),
            splice_chunk in 64usize..=4096usize,
            out_chunk in 17usize..=2048usize,
            use_discard_path in proptest::prelude::any::<bool>(),
        ) {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::TcpListener;

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let Some(mut pipe) = try_new_test_pipe() else {
                    return;
                };

                let src_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let dst_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let (src_client, src_accept) = tokio::join!(
                    TcpStream::connect(src_listener.local_addr().unwrap()),
                    src_listener.accept(),
                );
                let (dst_client, dst_accept) = tokio::join!(
                    TcpStream::connect(dst_listener.local_addr().unwrap()),
                    dst_listener.accept(),
                );
                let mut sender = src_client.unwrap();
                let (src_tcp, _) = src_accept.unwrap();
                let mut receiver = dst_client.unwrap();
                let (mut dst_tcp, _) = dst_accept.unwrap();

                let expected = payload.clone();
                let expected_len = expected.len();
                let send_task = tokio::spawn(async move {
                    sender.write_all(&payload).await.unwrap();
                    sender.shutdown().await.unwrap();
                });

                let recv_task = tokio::spawn(async move {
                    let mut out = Vec::with_capacity(expected_len);
                    receiver.read_to_end(&mut out).await.unwrap();
                    out
                });

                let mut teed_all = Vec::with_capacity(expected_len);
                let mut scratch = vec![0u8; out_chunk];
                loop {
                    src_tcp.readable().await.unwrap();
                    match pipe.try_splice_from_tcp(&src_tcp, splice_chunk) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
                        Err(err) if is_splice_syscall_unsupported(&err) => return,
                        Err(err) => panic!("unexpected splice_from_tcp error: {err}"),
                    }

                    while !pipe.is_empty() {
                        let n = match pipe.tee_and_read_into(&mut scratch) {
                            Ok(n) => n,
                            Err(err) if is_splice_syscall_unsupported(&err) => return,
                            Err(err) => panic!("unexpected tee error: {err}"),
                        };
                        assert!(n > 0);
                        teed_all.extend_from_slice(&scratch[..n]);

                        let before = pipe.buffered();
                        if use_discard_path {
                            pipe.discard_from_p1(n).unwrap();
                            assert_eq!(pipe.buffered(), before - n);
                            dst_tcp.write_all(&scratch[..n]).await.unwrap();
                        } else {
                            let moved = pipe.splice_to_tcp(&dst_tcp, n).await.unwrap();
                            assert_eq!(moved, n);
                            assert_eq!(pipe.buffered(), before - n);
                        }
                    }
                    assert_eq!(pipe.buffered(), 0);
                }

                drop(dst_tcp);
                send_task.await.unwrap();
                let received = recv_task.await.unwrap();

                assert_eq!(teed_all, expected);
                assert_eq!(received, expected);
                assert!(pipe.is_empty());
            });
        }
    }

    #[test]
    fn aligned_scan_buf_is_page_aligned_and_preserves_length() {
        for len in [1, 4095, 4096, 4097, 64 * 1024] {
            let mut buf = AlignedScanBuf::new(len);
            assert_eq!(buf.len(), len);
            assert_eq!((buf.as_ptr() as usize) % 4096, 0, "len={len}");
            buf[0] = 0xAB;
            buf[len - 1] = 0xCD;
            assert_eq!(buf[len - 1], 0xCD);
            if len > 1 {
                assert_eq!(buf[0], 0xAB);
            }
        }
    }
}
