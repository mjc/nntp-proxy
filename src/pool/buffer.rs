use crate::types::BufferSize;
use bytes::{BufMut, Bytes, BytesMut};
use crossbeam::utils::CachePadded;
use smallvec::SmallVec;
use std::cell::Cell;
use std::future::poll_fn;
use std::ops::{Deref, Range};
use std::pin::Pin;
#[cfg(not(test))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;
use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};
use tracing::{debug, info, warn};

/// A pooled buffer that automatically returns to the pool when dropped
///
/// # Safety and Initialized Bytes
///
/// The backing allocation is kept logically empty until bytes are read or copied
/// into it. `BytesMut::len()` is the initialized length, and immutable access
/// only exposes that initialized portion.
///
/// ## Usage
/// ```
/// use nntp_proxy::pool::BufferPool;
/// use nntp_proxy::types::BufferSize;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let pool = BufferPool::new(BufferSize::try_new(8192)?, 1);
/// let mut stream = b"hello".as_slice();
/// let mut buffer = pool.acquire();
/// let n = buffer.read_from(&mut stream).await?;
/// assert_eq!(n, 5);
/// assert_eq!(&*buffer, b"hello");
/// assert_eq!(buffer.initialized(), n);
///
/// drop(buffer);
/// assert_eq!(pool.available_buffers(), 1);
/// # Ok(())
/// # }
/// # futures::executor::block_on(example()).unwrap();
/// ```
#[repr(align(64))]
#[derive(Debug)]
struct PoolStorage {
    stack: Mutex<Vec<BytesMut>>,
    pool_size: AtomicUsize,
    allocated_count: AtomicUsize,
    max_pool_size: usize,
    writable_len: usize,
    expected_capacity: AtomicUsize,
}

impl PoolStorage {
    fn new(max_pool_size: usize, writable_len: usize) -> Self {
        Self {
            stack: Mutex::new(Vec::with_capacity(max_pool_size)),
            pool_size: AtomicUsize::new(0),
            allocated_count: AtomicUsize::new(0),
            max_pool_size,
            writable_len,
            expected_capacity: AtomicUsize::new(0),
        }
    }

    fn record_expected_capacity(&self, capacity: usize) {
        if self.expected_capacity.load(Ordering::Relaxed) == 0 {
            let _ = self.expected_capacity.compare_exchange(
                0,
                capacity,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
    }

    #[inline]
    fn pop(&self) -> Option<BytesMut> {
        let mut stack = self.stack.lock().unwrap_or_else(PoisonError::into_inner);
        let buffer = stack.pop()?;
        self.pool_size.store(stack.len(), Ordering::Relaxed);
        Some(buffer)
    }

    #[inline]
    fn push(&self, buffer: BytesMut) {
        let mut stack = self.stack.lock().unwrap_or_else(PoisonError::into_inner);
        if stack.len() < self.max_pool_size {
            stack.push(buffer);
            self.pool_size.store(stack.len(), Ordering::Relaxed);
            return;
        }
        drop(stack);
        self.allocated_count.fetch_sub(1, Ordering::Relaxed);
        drop(buffer);
    }

    #[inline]
    fn try_reserve_slot(&self) -> bool {
        let mut allocated = self.allocated_count.load(Ordering::Relaxed);
        while allocated < self.max_pool_size {
            match self.allocated_count.compare_exchange_weak(
                allocated,
                allocated + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(new_allocated) => allocated = new_allocated,
            }
        }
        false
    }

    #[inline]
    fn available(&self) -> usize {
        self.pool_size.load(Ordering::Relaxed)
    }

    #[inline]
    fn allocated(&self) -> usize {
        self.allocated_count.load(Ordering::Relaxed)
    }
}

pub struct PooledBuffer {
    buffer: BufferStorage,
    storage: Arc<PoolStorage>,
    acquired_at: Option<Instant>,
    source: PooledBufferSource,
    counts_toward_pool: bool,
}

/// One permission to append a backend read to a retained buffer.
pub(crate) struct RetainedAppendPermit<'a> {
    buffer: &'a mut PooledBuffer,
}

pub(crate) struct AppendedRead<'a> {
    buffer: &'a mut PooledBuffer,
    previous_len: usize,
}

pub(crate) enum AppendOutcome<'a> {
    Data(AppendedRead<'a>),
    Eof(&'a mut PooledBuffer),
}

#[cfg(feature = "framing-bench")]
#[doc(hidden)]
pub struct RetainedAppendBenchmark {
    buffer: PooledBuffer,
    reader: std::io::Cursor<Vec<u8>>,
}

#[cfg(feature = "framing-bench")]
#[doc(hidden)]
#[must_use]
pub fn retained_append_benchmark(physical_tail: usize) -> RetainedAppendBenchmark {
    const CAPACITY: usize = 64 * 1024;
    const RETAINED: usize = 32;

    assert!(physical_tail <= CAPACITY - RETAINED);
    let initialized = CAPACITY - physical_tail;
    let pool = BufferPool::new(
        BufferSize::try_new(CAPACITY).expect("valid benchmark size"),
        1,
    );
    let mut buffer = pool.acquire();
    buffer.copy_from_slice(&vec![b'x'; initialized]);
    buffer.expose_initialized_range_without_copying(initialized - RETAINED..initialized);

    RetainedAppendBenchmark {
        buffer,
        reader: std::io::Cursor::new(vec![b'y'; CAPACITY - RETAINED]),
    }
}

#[cfg(feature = "framing-bench")]
impl RetainedAppendBenchmark {
    pub async fn drain(mut self) -> (usize, usize) {
        let Some(permit) = self.buffer.retained_append_permit() else {
            panic!("benchmark buffer should have logical room to append");
        };
        let AppendOutcome::Data(appended) = permit
            .read(&mut self.reader)
            .await
            .expect("benchmark cursor read should succeed")
        else {
            panic!("benchmark cursor should contain data");
        };
        let first_read = appended.as_new_bytes().len();
        let buffer = appended.into_inner();
        let second_read = if self.reader.position() < self.reader.get_ref().len() as u64 {
            buffer
                .read_from(&mut self.reader)
                .await
                .expect("benchmark cursor read should succeed")
        } else {
            0
        };
        assert_eq!(first_read + second_read, 64 * 1024 - 32);
        (first_read, second_read)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PooledBufferKind {
    Regular,
    Capture,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PooledBufferSource {
    kind: PooledBufferKind,
    fallback: bool,
}

struct BufferAcquisition {
    buffer: BytesMut,
    fallback: bool,
    counts_toward_pool: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RetainedPrefix {
    #[default]
    None,
    Retained,
}

#[derive(Default)]
struct BufferStorage {
    bytes: BytesMut,
    visible_from: u32,
    retained_prefix: RetainedPrefix,
}

impl BufferStorage {
    fn new(bytes: BytesMut) -> Self {
        Self {
            bytes,
            visible_from: 0,
            retained_prefix: RetainedPrefix::None,
        }
    }

    #[inline]
    fn capacity(&self) -> usize {
        self.bytes.capacity()
    }

    #[inline]
    fn initialized_len(&self) -> usize {
        self.bytes.len() - self.visible_from as usize
    }

    #[inline]
    fn clear(&mut self) {
        self.bytes.clear();
        self.visible_from = 0;
        self.retained_prefix = RetainedPrefix::None;
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        &self.bytes[self.visible_from as usize..]
    }

    fn copy_from_slice(&mut self, data: &[u8]) {
        self.clear();
        self.bytes.extend_from_slice(data);
    }

    fn extend_from_slice(&mut self, data: &[u8]) {
        self.compact_visible();
        self.bytes.extend_from_slice(data);
    }

    fn retain_range(&mut self, range: Range<usize>) {
        assert!(
            range.start < range.end && range.end <= self.initialized_len(),
            "exposed range must be non-empty and inside initialized bytes"
        );
        let visible_from = self.visible_from as usize;
        let start = visible_from + range.start;
        let end = visible_from + range.end;
        self.bytes.truncate(end);
        self.visible_from = u32::try_from(start).expect("retained buffer offset exceeds u32::MAX");
        self.retained_prefix = RetainedPrefix::Retained;
    }

    fn replace_leading_span_with_zero(&mut self, span: Range<usize>) {
        assert!(
            span.start < span.end && span.end <= self.initialized_len(),
            "span must be non-empty and inside initialized bytes"
        );
        let visible_from = self.visible_from as usize;
        let abs_start = visible_from + span.start;
        let abs_end = visible_from + span.end;
        let shift = span.len() - 1;
        if shift > 0 {
            self.bytes
                .copy_within(visible_from..abs_start, visible_from + shift);
            self.visible_from =
                u32::try_from(visible_from + shift).expect("buffer offset exceeds u32::MAX");
        }
        self.bytes[abs_end - 1] = b'0';
    }

    fn compact_visible(&mut self) {
        self.retained_prefix = RetainedPrefix::None;
        let visible_from = self.visible_from as usize;
        if visible_from == 0 {
            return;
        }

        let len = self.initialized_len();
        if len == 0 {
            self.bytes.clear();
            self.visible_from = 0;
            return;
        }
        self.bytes.copy_within(visible_from.., 0);
        self.bytes.truncate(len);
        self.visible_from = 0;
    }

    #[inline]
    fn tail_is_full(&self) -> bool {
        self.visible_from != 0 && self.bytes.capacity() == self.bytes.len()
    }

    fn compact_visible_if_tail_full(&mut self) {
        if self.tail_is_full() {
            self.compact_visible();
        }
    }

    fn has_retained_prefix(&self) -> bool {
        matches!(self.retained_prefix, RetainedPrefix::Retained)
    }

    fn freeze(&mut self) -> Bytes {
        self.take().freeze()
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes[self.visible_from as usize..]
    }

    fn try_read_tcp_after_prefix(
        &mut self,
        tcp: &tokio::net::TcpStream,
        prefix: &[u8],
        max_total: usize,
    ) -> std::io::Result<usize> {
        self.clear();
        let spare = self.bytes.spare_capacity_mut();
        let cap = spare.len().min(max_total);
        if prefix.len() > cap {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "prefix exceeds pooled buffer capacity",
            ));
        }
        if !prefix.is_empty() {
            let mut prefix_buf = ReadBuf::uninit(&mut spare[..prefix.len()]);
            prefix_buf.put_slice(prefix);
            // SAFETY: `prefix.len() <= cap <= spare.len()`, and `ReadBuf::put_slice`
            // initialized exactly `prefix.len()` contiguous bytes at the start of `spare`.
            unsafe {
                self.bytes.advance_mut(prefix.len());
            }
        }
        let max_read = cap - prefix.len();
        if max_read == 0 {
            return Ok(0);
        }
        // `max_read <= self.bytes.capacity() - self.bytes.len()`, so `try_read_buf`
        // writes directly into remaining pre-allocated spare capacity without growing.
        let mut limited = (&mut self.bytes).limit(max_read);
        tcp.try_read_buf(&mut limited)
    }

    fn take(&mut self) -> BytesMut {
        let visible_from = std::mem::take(&mut self.visible_from) as usize;
        self.retained_prefix = RetainedPrefix::None;
        let mut bytes = std::mem::take(&mut self.bytes);
        if visible_from == 0 {
            bytes
        } else {
            bytes.split_off(visible_from)
        }
    }

    async fn read_from<R>(&mut self, reader: &mut R, read_len: usize) -> std::io::Result<usize>
    where
        R: AsyncRead + Unpin,
    {
        if read_len == 0 {
            return Ok(0);
        }

        let spare = self.bytes.spare_capacity_mut();
        let read_len = read_len.min(spare.len());
        if read_len == 0 {
            return Ok(0);
        }

        let mut read_buf = ReadBuf::uninit(&mut spare[..read_len]);
        poll_fn(|cx| Pin::new(&mut *reader).poll_read(cx, &mut read_buf)).await?;
        let read = read_buf.filled().len();
        // SAFETY: `poll_read` initialized exactly `read` bytes in the spare slice.
        unsafe {
            self.bytes.advance_mut(read);
        }
        Ok(read)
    }

    #[cfg(target_os = "linux")]
    fn fill_from_pipe(
        &mut self,
        read_len: usize,
        pipe: &mut crate::stream::SplicePipePair,
        op: SplicePipeReadOp,
    ) -> std::io::Result<usize> {
        self.clear();
        if read_len == 0 {
            return Ok(0);
        }

        let spare = self.bytes.spare_capacity_mut();
        let read_len = read_len.min(spare.len());
        if read_len == 0 {
            return Ok(0);
        }

        let read = match op {
            SplicePipeReadOp::Tee => pipe.tee_and_read_into_uninit(&mut spare[..read_len])?,
            SplicePipeReadOp::Drain => pipe.read_from_p1_into_uninit(&mut spare[..read_len])?,
        };
        assert!(read <= read_len, "pipe read exceeded spare slice length");
        // SAFETY: `SplicePipePair` initialized exactly `read` bytes in `spare`.
        unsafe {
            self.bytes.advance_mut(read);
        }
        Ok(read)
    }
}

#[cfg(target_os = "linux")]
enum SplicePipeReadOp {
    Tee,
    Drain,
}

impl PooledBufferSource {
    const fn regular(fallback: bool) -> Self {
        Self {
            kind: PooledBufferKind::Regular,
            fallback,
        }
    }

    const fn capture(fallback: bool) -> Self {
        Self {
            kind: PooledBufferKind::Capture,
            fallback,
        }
    }
}

impl std::fmt::Debug for PooledBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledBuffer")
            .field("initialized", &self.buffer.initialized_len())
            .field("capacity", &self.buffer.capacity())
            .finish_non_exhaustive()
    }
}

impl PooledBuffer {
    /// Get the backing allocation capacity of the buffer.
    #[must_use]
    #[inline]
    pub fn capacity(&self) -> usize {
        self.buffer.capacity()
    }

    /// Get the number of initialized bytes
    #[must_use]
    #[inline]
    pub fn initialized(&self) -> usize {
        self.buffer.initialized_len()
    }

    pub(crate) fn available_read_capacity(&self) -> usize {
        self.read_limit().saturating_sub(self.initialized())
    }

    #[inline]
    pub(crate) fn read_limit(&self) -> usize {
        if self.storage.writable_len == 0 {
            self.buffer.capacity()
        } else {
            self.storage.writable_len
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn tee_from_pipe(
        &mut self,
        pipe: &mut crate::stream::SplicePipePair,
    ) -> std::io::Result<usize> {
        let limit = self.read_limit();
        self.buffer
            .fill_from_pipe(limit, pipe, SplicePipeReadOp::Tee)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn read_from_splice_pipe(
        &mut self,
        pipe: &mut crate::stream::SplicePipePair,
    ) -> std::io::Result<usize> {
        let limit = self.read_limit();
        self.buffer
            .fill_from_pipe(limit, pipe, SplicePipeReadOp::Drain)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn read_from_splice_pipe_up_to(
        &mut self,
        pipe: &mut crate::stream::SplicePipePair,
        max_len: usize,
    ) -> std::io::Result<usize> {
        let limit = self.read_limit().min(max_len);
        self.buffer
            .fill_from_pipe(limit, pipe, SplicePipeReadOp::Drain)
    }

    /// Borrow the initialized portion of the buffer mutably (e.g. for in-place
    /// TLS record deframing/decryption).
    #[inline]
    pub(crate) fn as_mut_initialized_slice(&mut self) -> &mut [u8] {
        self.buffer.as_mut_slice()
    }

    /// Clear the buffer, place `prefix` at the front, and perform a single
    /// non-blocking `try_read_buf` from `tcp` up to `min(read_limit, max_total)`.
    ///
    /// Returns the number of newly read bytes; total initialized length is
    /// `prefix.len() + n`.
    pub(crate) fn try_read_tcp_after_prefix(
        &mut self,
        tcp: &tokio::net::TcpStream,
        prefix: &[u8],
        max_total: usize,
    ) -> std::io::Result<usize> {
        let limit = self.read_limit().min(max_total);
        self.buffer.try_read_tcp_after_prefix(tcp, prefix, limit)
    }

    /// Read from an `AsyncRead` source, automatically tracking initialized bytes
    ///
    /// # Errors
    /// Returns any read error produced by the underlying async reader.
    pub async fn read_from<R>(&mut self, reader: &mut R) -> std::io::Result<usize>
    where
        R: AsyncRead + Unpin,
    {
        self.buffer.clear();
        self.read_into_spare(reader, self.read_limit()).await
    }

    /// Read more data at the current initialized offset, accumulating bytes.
    ///
    /// Unlike `read_from` which resets the buffer, this appends to existing data.
    /// Used when a higher-level reader needs more bytes in the same allocation.
    ///
    /// Returns the number of NEW bytes read (not total).
    ///
    /// # Errors
    /// Returns any read error produced by the underlying async reader.
    pub async fn read_more<R>(&mut self, reader: &mut R) -> std::io::Result<usize>
    where
        R: AsyncRead + Unpin,
    {
        self.buffer.compact_visible_if_tail_full();
        let read_len = self
            .read_limit()
            .saturating_sub(self.buffer.initialized_len());
        self.read_into_spare(reader, read_len).await
    }

    async fn read_into_spare<R>(
        &mut self,
        reader: &mut R,
        read_len: usize,
    ) -> std::io::Result<usize>
    where
        R: AsyncRead + Unpin,
    {
        self.buffer.read_from(reader, read_len).await
    }

    /// Expose only `range` while retaining the backing allocation in place.
    pub(crate) fn expose_initialized_range_without_copying(&mut self, range: Range<usize>) {
        self.buffer.retain_range(range);
    }

    /// Replace a leading visible span with `'0'` without moving the trailing payload.
    pub(crate) fn replace_leading_span_with_zero(&mut self, span: Range<usize>) {
        self.buffer.replace_leading_span_with_zero(span);
    }

    pub(crate) fn retained_append_permit(&mut self) -> Option<RetainedAppendPermit<'_>> {
        if !self.buffer.has_retained_prefix() || self.buffer.initialized_len() >= self.read_limit()
        {
            return None;
        }
        Some(RetainedAppendPermit { buffer: self })
    }

    /// True when appending would have to memmove a large retained tail back to offset 0.
    ///
    /// Above 16 KiB, forwarding the retained bytes directly and reading into offset 0
    /// beats compacting hundreds of KiB inside a 1 MiB buffer on every pipelined article.
    #[inline]
    pub(crate) fn should_flush_retained_instead_of_compacting(&self) -> bool {
        const COMPACT_SKIP_THRESHOLD: usize = 16 * 1024;
        self.buffer.tail_is_full() && self.buffer.initialized_len() > COMPACT_SKIP_THRESHOLD
    }

    #[cfg(test)]
    pub(crate) fn allocation_ptr(&self) -> *const u8 {
        self.buffer.bytes.as_ptr()
    }

    /// Copy data into buffer and mark as initialized
    ///
    /// # Panics
    /// Panics if `data.len()` > capacity
    #[inline]
    pub fn copy_from_slice(&mut self, data: &[u8]) {
        assert!(
            data.len() <= self.buffer.capacity(),
            "data exceeds buffer capacity"
        );
        self.buffer.copy_from_slice(data);
    }

    /// Reset the logical contents of the buffer without changing its backing allocation.
    ///
    /// This is safe for both fixed-size I/O buffers and accumulator-style capture buffers:
    /// callers see an empty initialized slice afterwards, while the underlying allocation
    /// stays available for reuse.
    #[inline]
    pub fn clear(&mut self) {
        self.buffer.clear();
    }

    /// Append data to the buffer (accumulator mode)
    ///
    /// Used when `PooledBuffer` is acquired from capture pool for accumulating
    /// streaming data. Unlike `copy_from_slice` which overwrites, this extends.
    ///
    /// # Performance
    ///
    /// Capture buffers are allocated with sufficient capacity (1 MiB by default).
    /// As long as total accumulated data fits within capacity, this operation performs
    /// no Rust heap allocation.
    ///
    /// If data exceeds capacity, the `BytesMut` will grow automatically (with allocation).
    /// This ensures complete data is always captured rather than truncating, which
    /// would corrupt cached responses.
    ///
    /// # Note on length
    ///
    /// After calling this, `.len()` (via Deref) returns the total accumulated length.
    #[inline]
    pub fn extend_from_slice(&mut self, data: &[u8]) {
        let needed = self.buffer.initialized_len() + data.len();
        // Accumulator/capture mode may grow; resized buffers are discarded on drop.
        if needed > self.buffer.capacity() {
            tracing::warn!(
                "Capture buffer growing: {} + {} > {} capacity (will allocate)",
                self.buffer.initialized_len(),
                data.len(),
                self.buffer.capacity()
            );
        }
        self.buffer.extend_from_slice(data);
    }

    /// Freeze the initialized bytes into a shared immutable buffer.
    ///
    /// The backing allocation is intentionally detached from the pool because
    /// ownership escapes through `Bytes`.
    #[must_use]
    pub fn freeze(mut self) -> Bytes {
        self.buffer.freeze()
    }
}

impl<'a> RetainedAppendPermit<'a> {
    pub(crate) async fn read<R>(self, reader: &mut R) -> std::io::Result<AppendOutcome<'a>>
    where
        R: AsyncRead + Unpin,
    {
        let Self { buffer } = self;
        let previous_len = buffer.initialized();
        let read = buffer.read_more(reader).await?;
        Ok(match read {
            0 => AppendOutcome::Eof(buffer),
            _ => AppendOutcome::Data(AppendedRead {
                buffer,
                previous_len,
            }),
        })
    }
}

impl<'a> AppendedRead<'a> {
    #[must_use]
    pub(crate) fn previous_len(&self) -> usize {
        self.previous_len
    }

    #[must_use]
    pub(crate) fn as_new_bytes(&self) -> &[u8] {
        &self.buffer.as_ref()[self.previous_len..]
    }

    #[cfg(any(test, feature = "framing-bench"))]
    pub(crate) fn into_inner(self) -> &'a mut PooledBuffer {
        self.buffer
    }
}

impl Deref for PooledBuffer {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.buffer.as_slice()
    }
}

// Intentionally NO DerefMut or AsMut - forces explicit use of read_from()/read_more()

impl AsRef<[u8]> for PooledBuffer {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.buffer.as_slice()
    }
}

impl Drop for PooledBuffer {
    fn drop(&mut self) {
        let held_micros = self
            .acquired_at
            .map(|acquired_at| duration_micros_u64(acquired_at.elapsed()));
        record_buffer_hold(self.source, held_micros);
        if let Some(held_micros) = held_micros {
            maybe_log_buffer_hold(self.source, held_micros, self.buffer.capacity());
        }

        let expected_capacity = self.storage.expected_capacity.load(Ordering::Relaxed);
        if expected_capacity != 0 && self.buffer.capacity() != expected_capacity {
            debug!(
                "Dropping resized pooled buffer instead of returning it to the pool (capacity {} != expected {})",
                self.buffer.capacity(),
                expected_capacity
            );
            if self.counts_toward_pool {
                self.storage.allocated_count.fetch_sub(1, Ordering::Relaxed);
            }
            return;
        }

        self.buffer.clear();

        if !self.counts_toward_pool {
            return;
        }

        self.storage.push(self.buffer.take());
    }
}

/// Buffered response assembled from one or more pooled capture buffers.
///
/// This avoids reallocating or growing a single `Vec` on the hot path when
/// a multiline response is larger than the typical capture size.
///
/// `ChunkedResponse` is storage only. It intentionally does not expose response
/// boundary helpers such as prefix or terminator checks; callers that need to
/// interpret backend bytes must go through the session framer/backend facade
/// before putting data here.
#[derive(Debug, Default)]
pub struct ChunkedResponse {
    chunks: SmallVec<[ResponseChunk; 16]>,
    len: usize,
}

#[derive(Debug, Default)]
struct ResponseWriteMetrics {
    responses: AtomicUsize,
    single_chunk_responses: AtomicUsize,
    multi_chunk_responses: AtomicUsize,
    chunks_written: AtomicUsize,
    bytes_written: AtomicUsize,
    tiny_chunks: AtomicUsize,
    tiny_chunk_bytes: AtomicUsize,
    small_chunks: AtomicUsize,
    small_chunk_bytes: AtomicUsize,
    max_chunks_per_response: AtomicUsize,
}

const BUFFER_HOLD_SHARD_COUNT: usize = 64;
const BUFFER_HOLD_SAMPLE_MASK: u64 = 0x3f;

static NEXT_HOLD_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static BUFFER_HOLD_SHARD_IDX: usize =
        NEXT_HOLD_SHARD.fetch_add(1, Ordering::Relaxed) % BUFFER_HOLD_SHARD_COUNT;
    static BUFFER_HOLD_SAMPLE_COUNTER: Cell<u64> = const { Cell::new(0) };
}

#[inline]
fn should_sample_buffer_hold_timing() -> bool {
    if buffer_hold_log_threshold_micros().is_some() {
        return true;
    }
    BUFFER_HOLD_SAMPLE_COUNTER.with(|counter| {
        let current = counter.get();
        counter.set(current.wrapping_add(1));
        current & BUFFER_HOLD_SAMPLE_MASK == 0
    })
}

#[derive(Debug, Default)]
struct BufferHoldShard {
    regular_holds: AtomicUsize,
    regular_hold_samples: AtomicU64,
    regular_hold_micros_total: AtomicU64,
    capture_holds: AtomicUsize,
    capture_hold_samples: AtomicU64,
    capture_hold_micros_total: AtomicU64,
}

#[derive(Debug)]
struct HotPathAllocationMetrics {
    regular_pool_fallback_allocations: CachePadded<AtomicUsize>,
    regular_pool_exhaustions: CachePadded<AtomicUsize>,
    capture_pool_fallback_allocations: CachePadded<AtomicUsize>,
    chunked_response_metadata_spills: CachePadded<AtomicUsize>,
    pending_backend_byte_heap_fallbacks: CachePadded<AtomicUsize>,
    regular_pool_buffer_hold_micros_max: CachePadded<AtomicU64>,
    capture_pool_buffer_hold_micros_max: CachePadded<AtomicU64>,
    hold_shards: [CachePadded<BufferHoldShard>; BUFFER_HOLD_SHARD_COUNT],
}

impl Default for HotPathAllocationMetrics {
    fn default() -> Self {
        Self {
            regular_pool_fallback_allocations: CachePadded::new(AtomicUsize::new(0)),
            regular_pool_exhaustions: CachePadded::new(AtomicUsize::new(0)),
            capture_pool_fallback_allocations: CachePadded::new(AtomicUsize::new(0)),
            chunked_response_metadata_spills: CachePadded::new(AtomicUsize::new(0)),
            pending_backend_byte_heap_fallbacks: CachePadded::new(AtomicUsize::new(0)),
            regular_pool_buffer_hold_micros_max: CachePadded::new(AtomicU64::new(0)),
            capture_pool_buffer_hold_micros_max: CachePadded::new(AtomicU64::new(0)),
            hold_shards: std::array::from_fn(|_| CachePadded::default()),
        }
    }
}

/// Snapshot of logical response writes emitted to clients.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResponseWriteMetricsSnapshot {
    pub responses: usize,
    pub single_chunk_responses: usize,
    pub multi_chunk_responses: usize,
    pub chunks_written: usize,
    pub bytes_written: usize,
    pub tiny_chunks: usize,
    pub tiny_chunk_bytes: usize,
    pub small_chunks: usize,
    pub small_chunk_bytes: usize,
    pub max_chunks_per_response: usize,
}

/// Snapshot of allocation-sensitive hot-path activity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HotPathAllocationMetricsSnapshot {
    pub regular_pool_fallback_allocations: usize,
    pub regular_pool_exhaustions: usize,
    pub capture_pool_fallback_allocations: usize,
    pub chunked_response_metadata_spills: usize,
    pub pending_backend_byte_heap_fallbacks: usize,
    /// Total regular buffer returns across all drops.
    pub regular_pool_buffer_holds: usize,
    /// Timed regular buffer samples covered by `regular_pool_buffer_hold_micros_total` and `regular_pool_buffer_hold_micros_max`.
    pub regular_pool_buffer_hold_samples: u64,
    /// Sum of hold durations (in microseconds) across `regular_pool_buffer_hold_samples` timed samples.
    pub regular_pool_buffer_hold_micros_total: u64,
    /// Maximum observed hold duration (in microseconds) across `regular_pool_buffer_hold_samples` timed samples.
    pub regular_pool_buffer_hold_micros_max: u64,
    /// Total capture buffer returns across all drops.
    pub capture_pool_buffer_holds: usize,
    /// Timed capture buffer samples covered by `capture_pool_buffer_hold_micros_total` and `capture_pool_buffer_hold_micros_max`.
    pub capture_pool_buffer_hold_samples: u64,
    /// Sum of hold durations (in microseconds) across `capture_pool_buffer_hold_samples` timed samples.
    pub capture_pool_buffer_hold_micros_total: u64,
    /// Maximum observed hold duration (in microseconds) across `capture_pool_buffer_hold_samples` timed samples.
    pub capture_pool_buffer_hold_micros_max: u64,
}

fn response_write_metrics_enabled() -> bool {
    #[cfg(test)]
    {
        TEST_RESPONSE_WRITE_METRICS_ENABLED.with(std::cell::Cell::get)
    }

    #[cfg(not(test))]
    response_write_metrics_enabled_flag().load(Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn set_response_write_metrics_enabled(enabled: bool) {
    TEST_RESPONSE_WRITE_METRICS_ENABLED.with(|value| value.set(enabled));
}

#[cfg(test)]
thread_local! {
    static TEST_RESPONSE_WRITE_METRICS_ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(not(test))]
fn response_write_metrics_enabled_flag() -> &'static AtomicBool {
    static ENABLED: OnceLock<AtomicBool> = OnceLock::new();
    ENABLED.get_or_init(|| {
        AtomicBool::new(std::env::var_os("NNTP_PROXY_RESPONSE_WRITE_METRICS_SECS").is_some())
    })
}

fn response_write_metrics() -> &'static ResponseWriteMetrics {
    static METRICS: OnceLock<ResponseWriteMetrics> = OnceLock::new();
    METRICS.get_or_init(ResponseWriteMetrics::default)
}

fn hot_path_allocation_metrics() -> &'static HotPathAllocationMetrics {
    static METRICS: OnceLock<HotPathAllocationMetrics> = OnceLock::new();
    METRICS.get_or_init(HotPathAllocationMetrics::default)
}

fn duration_micros_u64(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

#[cfg(test)]
thread_local! {
    static TEST_BUFFER_HOLD_LOG_THRESHOLD_MICROS: Cell<Option<Option<u64>>> =
        const { Cell::new(None) };
}

fn parse_buffer_hold_log_threshold_micros(value: &str) -> Option<u64> {
    let millis = value.parse::<u64>().ok()?;
    if millis == 0 {
        None
    } else {
        Some(millis.saturating_mul(1000))
    }
}

fn buffer_hold_log_threshold_micros() -> Option<u64> {
    #[cfg(test)]
    if let Some(override_threshold) = TEST_BUFFER_HOLD_LOG_THRESHOLD_MICROS.with(Cell::get) {
        return override_threshold;
    }

    static THRESHOLD: OnceLock<Option<u64>> = OnceLock::new();
    *THRESHOLD.get_or_init(|| {
        std::env::var("NNTP_PROXY_BUFFER_HOLD_LOG_MS")
            .ok()
            .and_then(|value| parse_buffer_hold_log_threshold_micros(&value))
    })
}

fn record_buffer_hold_in_bucket(
    holds: &AtomicUsize,
    samples: &AtomicU64,
    micros_total: &AtomicU64,
    micros_max: &AtomicU64,
    held_micros: Option<u64>,
) {
    holds.fetch_add(1, Ordering::Relaxed);
    if let Some(held_micros) = held_micros {
        samples.fetch_add(1, Ordering::Relaxed);
        micros_total.fetch_add(held_micros, Ordering::Relaxed);
        if held_micros > micros_max.load(Ordering::Relaxed) {
            micros_max.fetch_max(held_micros, Ordering::Relaxed);
        }
    }
}

fn record_buffer_hold(source: PooledBufferSource, held_micros: Option<u64>) {
    let metrics = hot_path_allocation_metrics();
    let shard_idx = BUFFER_HOLD_SHARD_IDX.with(|idx| *idx);
    let shard = &metrics.hold_shards[shard_idx];
    match source.kind {
        PooledBufferKind::Regular => record_buffer_hold_in_bucket(
            &shard.regular_holds,
            &shard.regular_hold_samples,
            &shard.regular_hold_micros_total,
            &metrics.regular_pool_buffer_hold_micros_max,
            held_micros,
        ),
        PooledBufferKind::Capture => record_buffer_hold_in_bucket(
            &shard.capture_holds,
            &shard.capture_hold_samples,
            &shard.capture_hold_micros_total,
            &metrics.capture_pool_buffer_hold_micros_max,
            held_micros,
        ),
    }
}

fn maybe_log_buffer_hold(source: PooledBufferSource, held_micros: u64, capacity: usize) {
    let Some(threshold) = buffer_hold_log_threshold_micros() else {
        return;
    };
    if held_micros < threshold {
        return;
    }

    let pool = match source.kind {
        PooledBufferKind::Regular => "regular",
        PooledBufferKind::Capture => "capture",
    };
    debug!(
        pool,
        fallback = source.fallback,
        held_ms = held_micros / 1000,
        capacity,
        "Pooled buffer held longer than threshold"
    );
}

pub(crate) fn record_pending_backend_byte_heap_fallback() {
    hot_path_allocation_metrics()
        .pending_backend_byte_heap_fallbacks
        .fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn classify_response_write_chunk(bytes: usize) -> (usize, usize, usize, usize) {
    let tiny_chunks = if bytes <= 256 { 1 } else { 0 };
    let tiny_chunk_bytes = if bytes <= 256 { bytes } else { 0 };
    let small_chunks = if bytes <= 4096 { 1 } else { 0 };
    let small_chunk_bytes = if bytes <= 4096 { bytes } else { 0 };
    (
        tiny_chunks,
        tiny_chunk_bytes,
        small_chunks,
        small_chunk_bytes,
    )
}

#[must_use]
pub fn hot_path_allocation_metrics_snapshot() -> HotPathAllocationMetricsSnapshot {
    let metrics = hot_path_allocation_metrics();
    let mut regular_pool_buffer_holds = 0usize;
    let mut regular_pool_buffer_hold_samples = 0u64;
    let mut regular_pool_buffer_hold_micros_total = 0u64;
    let mut capture_pool_buffer_holds = 0usize;
    let mut capture_pool_buffer_hold_samples = 0u64;
    let mut capture_pool_buffer_hold_micros_total = 0u64;

    for shard in &metrics.hold_shards {
        regular_pool_buffer_holds += shard.regular_holds.load(Ordering::Relaxed);
        regular_pool_buffer_hold_samples += shard.regular_hold_samples.load(Ordering::Relaxed);
        regular_pool_buffer_hold_micros_total +=
            shard.regular_hold_micros_total.load(Ordering::Relaxed);
        capture_pool_buffer_holds += shard.capture_holds.load(Ordering::Relaxed);
        capture_pool_buffer_hold_samples += shard.capture_hold_samples.load(Ordering::Relaxed);
        capture_pool_buffer_hold_micros_total +=
            shard.capture_hold_micros_total.load(Ordering::Relaxed);
    }

    HotPathAllocationMetricsSnapshot {
        regular_pool_fallback_allocations: metrics
            .regular_pool_fallback_allocations
            .load(Ordering::Relaxed),
        regular_pool_exhaustions: metrics.regular_pool_exhaustions.load(Ordering::Relaxed),
        capture_pool_fallback_allocations: metrics
            .capture_pool_fallback_allocations
            .load(Ordering::Relaxed),
        chunked_response_metadata_spills: metrics
            .chunked_response_metadata_spills
            .load(Ordering::Relaxed),
        pending_backend_byte_heap_fallbacks: metrics
            .pending_backend_byte_heap_fallbacks
            .load(Ordering::Relaxed),
        regular_pool_buffer_holds,
        regular_pool_buffer_hold_samples,
        regular_pool_buffer_hold_micros_total,
        regular_pool_buffer_hold_micros_max: metrics
            .regular_pool_buffer_hold_micros_max
            .load(Ordering::Relaxed),
        capture_pool_buffer_holds,
        capture_pool_buffer_hold_samples,
        capture_pool_buffer_hold_micros_total,
        capture_pool_buffer_hold_micros_max: metrics
            .capture_pool_buffer_hold_micros_max
            .load(Ordering::Relaxed),
    }
}

pub fn reset_hot_path_allocation_metrics() {
    let metrics = hot_path_allocation_metrics();
    metrics
        .regular_pool_fallback_allocations
        .store(0, Ordering::Relaxed);
    metrics.regular_pool_exhaustions.store(0, Ordering::Relaxed);
    metrics
        .capture_pool_fallback_allocations
        .store(0, Ordering::Relaxed);
    metrics
        .chunked_response_metadata_spills
        .store(0, Ordering::Relaxed);
    metrics
        .pending_backend_byte_heap_fallbacks
        .store(0, Ordering::Relaxed);
    metrics
        .regular_pool_buffer_hold_micros_max
        .store(0, Ordering::Relaxed);
    metrics
        .capture_pool_buffer_hold_micros_max
        .store(0, Ordering::Relaxed);
    for shard in &metrics.hold_shards {
        shard.regular_holds.store(0, Ordering::Relaxed);
        shard.regular_hold_samples.store(0, Ordering::Relaxed);
        shard.regular_hold_micros_total.store(0, Ordering::Relaxed);
        shard.capture_holds.store(0, Ordering::Relaxed);
        shard.capture_hold_samples.store(0, Ordering::Relaxed);
        shard.capture_hold_micros_total.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) fn reset_response_write_metrics() {
    let metrics = response_write_metrics();
    metrics.responses.store(0, Ordering::Relaxed);
    metrics.single_chunk_responses.store(0, Ordering::Relaxed);
    metrics.multi_chunk_responses.store(0, Ordering::Relaxed);
    metrics.chunks_written.store(0, Ordering::Relaxed);
    metrics.bytes_written.store(0, Ordering::Relaxed);
    metrics.tiny_chunks.store(0, Ordering::Relaxed);
    metrics.tiny_chunk_bytes.store(0, Ordering::Relaxed);
    metrics.small_chunks.store(0, Ordering::Relaxed);
    metrics.small_chunk_bytes.store(0, Ordering::Relaxed);
    metrics.max_chunks_per_response.store(0, Ordering::Relaxed);
}

pub(crate) fn record_response_write_metrics_internal(
    chunk_count: usize,
    bytes_written: usize,
    tiny_chunks: usize,
    tiny_chunk_bytes: usize,
    small_chunks: usize,
    small_chunk_bytes: usize,
) {
    if !response_write_metrics_enabled() {
        return;
    }

    let metrics = response_write_metrics();
    metrics.responses.fetch_add(1, Ordering::Relaxed);
    metrics
        .chunks_written
        .fetch_add(chunk_count, Ordering::Relaxed);
    metrics
        .bytes_written
        .fetch_add(bytes_written, Ordering::Relaxed);
    metrics
        .tiny_chunks
        .fetch_add(tiny_chunks, Ordering::Relaxed);
    metrics
        .tiny_chunk_bytes
        .fetch_add(tiny_chunk_bytes, Ordering::Relaxed);
    metrics
        .small_chunks
        .fetch_add(small_chunks, Ordering::Relaxed);
    metrics
        .small_chunk_bytes
        .fetch_add(small_chunk_bytes, Ordering::Relaxed);
    metrics
        .max_chunks_per_response
        .fetch_max(chunk_count, Ordering::Relaxed);
    if chunk_count <= 1 {
        metrics
            .single_chunk_responses
            .fetch_add(1, Ordering::Relaxed);
    } else {
        metrics
            .multi_chunk_responses
            .fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
pub(crate) fn response_write_metrics_test_guard() -> std::sync::MutexGuard<'static, ()> {
    use std::sync::Mutex;

    static GUARD: Mutex<()> = Mutex::new(());
    GUARD
        .lock()
        .expect("response-write metrics test guard poisoned")
}

#[must_use]
pub fn response_write_metrics_snapshot() -> ResponseWriteMetricsSnapshot {
    let metrics = response_write_metrics();
    ResponseWriteMetricsSnapshot {
        responses: metrics.responses.load(Ordering::Relaxed),
        single_chunk_responses: metrics.single_chunk_responses.load(Ordering::Relaxed),
        multi_chunk_responses: metrics.multi_chunk_responses.load(Ordering::Relaxed),
        chunks_written: metrics.chunks_written.load(Ordering::Relaxed),
        bytes_written: metrics.bytes_written.load(Ordering::Relaxed),
        tiny_chunks: metrics.tiny_chunks.load(Ordering::Relaxed),
        tiny_chunk_bytes: metrics.tiny_chunk_bytes.load(Ordering::Relaxed),
        small_chunks: metrics.small_chunks.load(Ordering::Relaxed),
        small_chunk_bytes: metrics.small_chunk_bytes.load(Ordering::Relaxed),
        max_chunks_per_response: metrics.max_chunks_per_response.load(Ordering::Relaxed),
    }
}

#[derive(Debug)]
struct ResponseChunk {
    storage: ResponseChunkStorage,
    range: Range<usize>,
}

#[derive(Debug)]
enum ResponseChunkStorage {
    Pooled(PooledBuffer),
    #[cfg(test)]
    SharedPooled(Arc<PooledBuffer>),
}

impl ResponseChunk {
    fn as_slice(&self) -> &[u8] {
        match &self.storage {
            ResponseChunkStorage::Pooled(buffer) => &buffer.as_ref()[self.range.clone()],
            #[cfg(test)]
            ResponseChunkStorage::SharedPooled(buffer) => &buffer.as_ref()[self.range.clone()],
        }
    }

    fn initialized(&self) -> usize {
        match &self.storage {
            ResponseChunkStorage::Pooled(buffer) => buffer.initialized(),
            #[cfg(test)]
            ResponseChunkStorage::SharedPooled(buffer) => buffer.initialized(),
        }
    }

    fn capacity(&self) -> usize {
        match &self.storage {
            ResponseChunkStorage::Pooled(buffer) => buffer.capacity(),
            #[cfg(test)]
            ResponseChunkStorage::SharedPooled(buffer) => buffer.capacity(),
        }
    }

    fn can_append(&self) -> bool {
        matches!(self.storage, ResponseChunkStorage::Pooled(_))
            && self.range.end == self.initialized()
            && self.initialized() < self.capacity()
    }

    fn extend_from_slice(&mut self, data: &[u8]) {
        match &mut self.storage {
            ResponseChunkStorage::Pooled(buffer) => buffer.extend_from_slice(data),
            #[cfg(test)]
            ResponseChunkStorage::SharedPooled(_) => {
                panic!("cannot extend shared response chunk")
            }
        }
    }
}

impl ChunkedResponse {
    /// Total buffered length across all chunks.
    #[must_use]
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns true when no bytes are buffered.
    #[must_use]
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Remove all buffered data, returning chunks to the pool on drop.
    #[inline]
    pub fn clear(&mut self) {
        self.chunks.clear();
        self.len = 0;
    }

    /// Append bytes using one or more pooled capture buffers.
    ///
    /// # Panics
    /// Panics if the internal chunk list becomes unexpectedly empty after a
    /// new capture buffer is acquired.
    pub fn extend_from_slice(&mut self, pool: &BufferPool, mut data: &[u8]) {
        while !data.is_empty() {
            let need_new_chunk = self.chunks.last().is_none_or(|chunk| !chunk.can_append());

            if need_new_chunk {
                if self.chunks.len() == self.chunks.inline_size() {
                    hot_path_allocation_metrics()
                        .chunked_response_metadata_spills
                        .fetch_add(1, Ordering::Relaxed);
                }
                self.chunks.push(ResponseChunk {
                    storage: ResponseChunkStorage::Pooled(pool.acquire_capture_now()),
                    range: 0..0,
                });
            }

            let chunk = self
                .chunks
                .last_mut()
                .expect("chunk just pushed or already existed");
            let available = chunk.capacity().saturating_sub(chunk.initialized());
            debug_assert!(available > 0, "chunk must have space after allocation");

            let take = available.min(data.len());
            chunk.extend_from_slice(&data[..take]);
            chunk.range.end += take;
            self.len += take;
            data = &data[take..];
        }
    }

    /// Move a byte range from an initialized pooled buffer into this response.
    ///
    /// This avoids copying large backend reads into separate capture buffers.
    /// The caller must pass only a range already produced by response framing.
    /// Later appends will allocate a fresh pooled chunk when this range does not
    /// end at the initialized length, so skipped bytes are never exposed.
    /// # Panics
    /// Panics if `range` is outside the buffer's initialized bytes.
    pub(crate) fn push_buffer_range(&mut self, buffer: PooledBuffer, range: Range<usize>) {
        assert!(
            range.start <= range.end && range.end <= buffer.initialized(),
            "response range must be inside initialized buffer"
        );
        if self.chunks.len() == self.chunks.inline_size() {
            hot_path_allocation_metrics()
                .chunked_response_metadata_spills
                .fetch_add(1, Ordering::Relaxed);
        }
        self.len += range.end - range.start;
        self.chunks.push(ResponseChunk {
            storage: ResponseChunkStorage::Pooled(buffer),
            range,
        });
    }

    /// Add a range from a shared pooled buffer without copying.
    ///
    /// # Panics
    /// Panics if `range` is outside the pooled buffer's initialized bytes.
    #[cfg(test)]
    pub(crate) fn push_shared_pooled_range(
        &mut self,
        buffer: Arc<PooledBuffer>,
        range: Range<usize>,
    ) {
        assert!(
            range.start <= range.end && range.end <= buffer.initialized(),
            "response range must be inside initialized pooled buffer"
        );
        if self.chunks.len() == self.chunks.inline_size() {
            hot_path_allocation_metrics()
                .chunked_response_metadata_spills
                .fetch_add(1, Ordering::Relaxed);
        }
        self.len += range.end - range.start;
        self.chunks.push(ResponseChunk {
            storage: ResponseChunkStorage::SharedPooled(buffer),
            range,
        });
    }

    /// First chunk of buffered data, if any.
    #[cfg(test)]
    #[must_use]
    pub fn first_chunk(&self) -> Option<&[u8]> {
        self.chunks.first().map(ResponseChunk::as_slice)
    }

    /// Total backing capacity retained across all chunks in bytes.
    #[cfg(test)]
    #[must_use]
    pub fn total_capacity(&self) -> usize {
        self.chunks.iter().map(ResponseChunk::capacity).sum()
    }

    /// Starting data pointers for each retained chunk (zero-copy verification).
    #[cfg(test)]
    #[must_use]
    pub fn chunk_ptrs(&self) -> Vec<usize> {
        self.chunks
            .iter()
            .map(|chunk| chunk.as_slice().as_ptr() as usize)
            .collect()
    }

    /// Iterate buffered chunks without flattening.
    pub fn iter_chunks(&self) -> impl Iterator<Item = &[u8]> {
        self.chunks.iter().map(ResponseChunk::as_slice)
    }

    /// Copy up to `len` bytes from the front of the response into a small stack-backed buffer.
    pub fn copy_prefix_into(&self, len: usize, out: &mut SmallVec<[u8; 128]>) {
        out.clear();
        let mut remaining = len.min(self.len);
        for chunk in self.iter_chunks() {
            if remaining == 0 {
                break;
            }
            let take = remaining.min(chunk.len());
            out.extend_from_slice(&chunk[..take]);
            remaining -= take;
        }
    }

    /// Copy the buffered response into a contiguous `Vec<u8>`.
    #[must_use]
    pub fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len);
        for chunk in self.iter_chunks() {
            out.extend_from_slice(chunk);
        }
        out
    }

    /// Write all buffered chunks to a sink in order.
    ///
    /// # Errors
    /// Returns any write error produced by the underlying async sink.
    pub async fn write_all_to_recording<W>(&self, writer: &mut W) -> std::io::Result<()>
    where
        W: AsyncWriteExt + Unpin,
    {
        self.write_all_to_recording_counting(writer)
            .await
            .map(|_| ())
            .map_err(|(_, err)| err)
    }

    /// Write all buffered chunks to a sink in order, returning bytes written before an error.
    ///
    /// # Errors
    /// Returns `(bytes_written, io_error)` on the first write failure.
    pub(crate) async fn write_all_to_recording_counting<W>(
        &self,
        writer: &mut W,
    ) -> Result<usize, (usize, std::io::Error)>
    where
        W: AsyncWriteExt + Unpin,
    {
        let mut total_written = 0usize;
        for chunk in self.iter_chunks() {
            match crate::session::response_transfer::write_all_counting(writer, chunk).await {
                Ok(n) => total_written += n,
                Err((n, err)) => return Err((total_written + n, err)),
            }
        }
        Ok(total_written)
    }
}

/// Bounded LIFO buffer pool for reusing large I/O buffers.
///
/// Uses preallocated `Vec` stacks so recently returned buffers are reused first
/// (staying hot in L2/L3 cache) and buffer return does not allocate on the
/// forwarding path.
#[derive(Debug, Clone)]
pub struct BufferPool {
    regular: Arc<PoolStorage>,
    buffer_size: BufferSize,
    // Capture buffer pool (for accumulating streaming data)
    capture: Arc<PoolStorage>,
    capture_capacity: usize,
    #[cfg(target_os = "linux")]
    splice_pipes: Arc<crate::stream::SplicePipePool>,
}

impl BufferPool {
    /// Create a page-aligned buffer for optimal DMA and ERMS `rep movsb` performance.
    ///
    /// Rounds both size and starting pointer to a 4096-byte page boundary so kernel
    /// `copy_to_iter` reads from page-aligned pipe/socket pages avoid Zen 3's
    /// `(dst - src) mod 4096 in 1..=31` ERMS 4K-aliasing fallback when glibc serves
    /// `>128 KiB` allocations from `mmap()` at `+0x10`.
    ///
    /// Returns a raw `BytesMut` that will be wrapped in `PooledBuffer` by `acquire()`.
    /// The buffer has a logical length of zero before it enters the pool.
    fn create_aligned_buffer(size: usize) -> BytesMut {
        const PAGE_SIZE: usize = 4096;
        let aligned_size = size.div_ceil(PAGE_SIZE) * PAGE_SIZE;
        Self::create_page_aligned_with_capacity(aligned_size)
    }

    /// Allocate a 4096-byte pointer-aligned `BytesMut` while preserving exact `capacity`.
    fn create_page_aligned_with_capacity(capacity: usize) -> BytesMut {
        const PAGE_SIZE: usize = 4096;
        let mut buffer = BytesMut::with_capacity(capacity + PAGE_SIZE);
        let misalign = (buffer.as_ptr() as usize) & (PAGE_SIZE - 1);
        let skip = if misalign == 0 {
            0
        } else {
            PAGE_SIZE - misalign
        };

        // Keep exact `capacity` and `ptr % 4096 == 0` with zero unsafe code:
        // splitting off the misaligned head and excess tail preserves exact deallocation
        // layout inside `BytesMut`'s shared backing header.
        buffer.resize(skip + capacity, 0);
        if skip > 0 {
            let _ = buffer.split_to(skip);
        }
        let _ = buffer.split_off(capacity);
        buffer.clear();
        debug_assert_eq!((buffer.as_ptr() as usize) % PAGE_SIZE, 0);
        debug_assert_eq!(buffer.capacity(), capacity);
        buffer
    }

    /// Create a new lazy buffer pool
    ///
    /// # Arguments
    /// * `buffer_size` - Size of each buffer in bytes (must be non-zero)
    /// * `max_pool_size` - Maximum number of buffers to pool
    ///
    /// # Design Philosophy
    ///
    /// **Buffer pool stack capacity is allocated once at application boot**. Backing
    /// buffers are allocated lazily as clients/backend work first need them, then
    /// returned to the pool for LIFO reuse. This is a critical performance
    /// optimization:
    ///
    /// - **Boot time**: Stack slots only; idle RSS stays small
    /// - **Warm runtime**: Zero allocations in hot path (acquire/release from pool)
    /// - **Per-connection**: Buffers are borrowed and returned, never owned
    ///
    /// **IMPORTANT**: Do NOT create a `BufferPool` per-client, per-connection, or
    /// per-request. Create ONE pool at application startup and share it across
    /// all operations via Arc or static reference.
    ///
    /// Buffers are allocated on first use up to `max_pool_size`; allocations beyond
    /// that remain visible through fallback metrics.
    #[must_use]
    pub fn new(buffer_size: BufferSize, max_pool_size: usize) -> Self {
        info!(
            "Creating lazy buffer pool for up to {} buffers of {}KB each ({}MB max resident after use)",
            max_pool_size,
            buffer_size.get() / 1024,
            (max_pool_size * buffer_size.get()) / (1024 * 1024)
        );

        Self {
            regular: Arc::new(PoolStorage::new(max_pool_size, buffer_size.get())),
            buffer_size,
            // Initialize capture pool as empty (will be configured via with_capture_pool)
            capture: Arc::new(PoolStorage::new(0, 0)),
            capture_capacity: 0,
            #[cfg(target_os = "linux")]
            splice_pipes: Arc::new(crate::stream::SplicePipePool::default()),
        }
    }

    /// Configure the capture buffer pool for accumulator buffers
    ///
    /// Capture buffers are used for accumulating streaming data (e.g., caching).
    /// # Arguments
    /// * `capacity` - Size of each capture buffer in bytes (e.g., 1 MiB by default)
    /// * `count` - Maximum number of capture buffers to pool
    #[must_use]
    pub fn with_capture_pool(mut self, capacity: usize, count: usize) -> Self {
        info!(
            "Creating lazy capture buffer pool for up to {} buffers of {}KB each ({}MB max resident after use)",
            count,
            capacity / 1024,
            (count * capacity) / (1024 * 1024)
        );

        self.capture = Arc::new(PoolStorage::new(count, 0));
        self.capture_capacity = capacity;

        self
    }

    /// Override the maximum number of idle Linux splice pipe pairs cached by this pool.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub(crate) fn with_max_idle_splice_pipes(mut self, max_idle: usize) -> Self {
        self.splice_pipes = Arc::new(crate::stream::SplicePipePool::new(max_idle));
        self
    }

    /// Create a buffer pool suitable for testing
    ///
    /// Uses sensible defaults (8KB buffers, pool of 4) that work for most tests.
    /// Prefer this over manually constructing `BufferPool` in tests.
    ///
    /// # Panics
    /// Panics only if the built-in test buffer size stops satisfying
    /// `BufferSize` validation.
    #[cfg(test)]
    #[must_use]
    pub fn for_tests() -> Self {
        Self::new(BufferSize::try_new(8192).expect("valid size"), 4).with_capture_pool(8192, 2)
    }

    /// Get the current number of available buffers in the pool
    #[must_use]
    pub fn available_buffers(&self) -> usize {
        self.regular.available()
    }

    /// Get the number of buffers currently in use
    #[must_use]
    pub fn buffers_in_use(&self) -> usize {
        self.regular
            .allocated()
            .saturating_sub(self.available_buffers())
    }

    /// Get the current number of available capture buffers in the pool.
    #[cfg(test)]
    #[must_use]
    pub fn capture_available_buffers(&self) -> usize {
        self.capture.available()
    }

    /// Get the number of capture buffers currently in use.
    #[cfg(test)]
    #[must_use]
    pub fn capture_buffers_in_use(&self) -> usize {
        self.capture
            .allocated()
            .saturating_sub(self.capture_available_buffers())
    }

    /// Get buffer pool statistics (available, in-use, total)
    #[must_use]
    pub fn stats(&self) -> (usize, usize, usize) {
        let available = self.available_buffers();
        let in_use = self.buffers_in_use();
        (available, in_use, self.regular.max_pool_size)
    }

    /// Get a buffer from the pool or create a new one.
    ///
    /// Returns a `PooledBuffer` that automatically returns to the pool when dropped.
    ///
    /// # Performance: Warm Zero-Allocation Hot Path
    ///
    /// This method allocates lazily until the pool reaches `max_pool_size`.
    /// Once buffers have been created and returned, reuse pops from the LIFO
    /// stack. This keeps idle RSS low while preserving the warm zero-allocation
    /// forwarding path and CPU cache locality.
    ///
    /// Only if the pool is exhausted (all buffers in use) will a new buffer
    /// be allocated. Size the pool appropriately to avoid this fallback.
    ///
    /// # Safety Notes
    ///
    /// The buffer may contain old bytes outside its logical length, but immutable
    /// access only exposes `BytesMut::len()` initialized bytes.
    fn wrap_regular_buffer(
        &self,
        buffer: BytesMut,
        fallback: bool,
        counts_toward_pool: bool,
    ) -> PooledBuffer {
        self.regular.record_expected_capacity(buffer.capacity());
        PooledBuffer {
            buffer: BufferStorage::new(buffer),
            storage: Arc::clone(&self.regular),
            acquired_at: should_sample_buffer_hold_timing().then(Instant::now),
            source: PooledBufferSource::regular(fallback),
            counts_toward_pool,
        }
    }

    fn acquire_now(&self) -> PooledBuffer {
        if let Some(buffer) = self.regular.pop() {
            // Buffer from pool is logically empty and has the expected allocation
            // capacity (enforced on return).
            debug_assert_eq!(buffer.len(), 0);
            return self.wrap_regular_buffer(buffer, false, true);
        }

        if self.regular.try_reserve_slot() {
            return self.wrap_regular_buffer(
                Self::create_aligned_buffer(self.buffer_size.get()),
                false,
                true,
            );
        }

        hot_path_allocation_metrics()
            .regular_pool_fallback_allocations
            .fetch_add(1, Ordering::Relaxed);
        warn!(
            max_pool_size = self.regular.max_pool_size,
            buffer_size = self.buffer_size.get(),
            "Regular buffer pool exhausted; allocating fallback buffer"
        );
        self.wrap_regular_buffer(
            Self::create_aligned_buffer(self.buffer_size.get()),
            true,
            false,
        )
    }

    pub fn acquire(&self) -> PooledBuffer {
        self.acquire_now()
    }

    /// Configured regular buffer read size in bytes.
    #[must_use]
    #[inline]
    pub(crate) fn buffer_size_bytes(&self) -> usize {
        self.buffer_size.get()
    }

    /// Get a regular buffer only if one is already available in the pool.
    ///
    /// This is for strict proxy forwarding paths where falling back to a fresh
    /// allocation would hide hot-path pressure. Pool exhaustion remains visible
    /// through the separate exhaustion metric, but this method returns `None`
    /// instead of allocating.
    #[cfg(test)]
    pub(crate) fn try_acquire(&self) -> Option<PooledBuffer> {
        let Some(buffer) = self.regular.pop() else {
            hot_path_allocation_metrics()
                .regular_pool_exhaustions
                .fetch_add(1, Ordering::Relaxed);
            return None;
        };
        debug_assert_eq!(buffer.len(), 0);
        Some(self.wrap_regular_buffer(buffer, false, true))
    }

    /// Get a capture buffer from the capture pool
    ///
    /// Returns a `PooledBuffer` backed by a pooled capture buffer.
    /// Used for accumulating streaming data (e.g., caching articles).
    pub(crate) fn acquire_capture_now(&self) -> PooledBuffer {
        let acquisition = if let Some(mut buffer) = self.capture.pop() {
            // Clear but keep capacity for reuse.
            buffer.clear();
            BufferAcquisition {
                buffer,
                fallback: false,
                counts_toward_pool: true,
            }
        } else {
            let capacity = if self.capture_capacity > 0 {
                self.capture_capacity
            } else {
                self.buffer_size.get()
            };

            // Page-align real (>= 4 KiB) capture buffers so >128 KiB glibc mmap()
            // allocations do not land at +0x10; preserve exact sub-page capacities
            // used by chunked-response unit tests.
            let alloc_capture = |cap: usize| {
                if cap >= 4096 {
                    Self::create_page_aligned_with_capacity(cap)
                } else {
                    BytesMut::with_capacity(cap)
                }
            };

            if self.capture.try_reserve_slot() {
                BufferAcquisition {
                    buffer: alloc_capture(capacity),
                    fallback: false,
                    counts_toward_pool: true,
                }
            } else {
                hot_path_allocation_metrics()
                    .capture_pool_fallback_allocations
                    .fetch_add(1, Ordering::Relaxed);
                warn!(
                    max_pool_size = self.capture.max_pool_size,
                    capacity, "Capture buffer pool exhausted; allocating fallback buffer"
                );
                // Pool exhausted - allocate a visible fallback buffer.
                BufferAcquisition {
                    buffer: alloc_capture(capacity),
                    fallback: true,
                    counts_toward_pool: false,
                }
            }
        };

        self.capture
            .record_expected_capacity(acquisition.buffer.capacity());
        PooledBuffer {
            buffer: BufferStorage::new(acquisition.buffer),
            storage: Arc::clone(&self.capture),
            acquired_at: should_sample_buffer_hold_timing().then(Instant::now),
            source: PooledBufferSource::capture(acquisition.fallback),
            counts_toward_pool: acquisition.counts_toward_pool,
        }
    }

    pub fn acquire_capture(&self) -> PooledBuffer {
        self.acquire_capture_now()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn acquire_splice_pipe(&self) -> Option<crate::stream::SplicePipePair> {
        self.splice_pipes.acquire()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn release_splice_pipe(&self, pair: crate::stream::SplicePipePair) {
        self.splice_pipes.release(pair);
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn is_splice_unsupported(&self) -> bool {
        self.splice_pipes.is_unsupported()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn mark_splice_unsupported(&self) {
        self.splice_pipes.mark_unsupported();
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn set_splice_acquire_denied_for_test(&self, denied: bool) {
        self.splice_pipes.set_deny_acquire_for_test(denied);
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn max_idle_splice_pipes(&self) -> usize {
        self.splice_pipes.max_idle()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    fn hot_path_metrics_test_guard() -> MutexGuard<'static, ()> {
        static GUARD: Mutex<()> = Mutex::new(());
        GUARD.lock().expect("hot-path metrics test guard poisoned")
    }

    fn response_write_metrics_test_guard() -> MutexGuard<'static, ()> {
        super::response_write_metrics_test_guard()
    }
    use tokio::io::AsyncWriteExt;

    #[test]
    fn test_buffer_pool_creation() {
        let pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 10);

        assert_eq!(pool.stats(), (0, 0, 10));

        // Pool should lazily allocate buffers on first use.
        let buffer1 = pool.acquire();
        assert_eq!(buffer1.capacity(), 8192);
        assert_eq!(buffer1.initialized(), 0); // No bytes initialized yet
        // Buffer automatically returned on drop
    }

    #[test]
    fn test_acquire_starts_empty_with_stable_capacity() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);

        let capacity = {
            let buffer = pool.acquire();
            assert_eq!(buffer.initialized(), 0);
            assert_eq!(buffer.len(), 0);
            buffer.capacity()
        };

        let buffer = pool.acquire();
        assert_eq!(buffer.initialized(), 0);
        assert_eq!(buffer.len(), 0);
        assert_eq!(buffer.capacity(), capacity);
    }

    #[tokio::test]
    async fn test_read_from_sets_initialized_without_reducing_capacity() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let mut buffer = pool.acquire();
        let capacity = buffer.capacity();
        let (mut writer, mut reader) = tokio::io::duplex(64);

        writer.write_all(b"220 ready\r\n").await.unwrap();
        drop(writer);

        let read = buffer.read_from(&mut reader).await.unwrap();
        assert_eq!(read, 11);
        assert_eq!(buffer.initialized(), 11);
        assert_eq!(&*buffer, b"220 ready\r\n");
        assert_eq!(buffer.capacity(), capacity);
    }

    #[tokio::test]
    async fn test_read_from_exposes_only_initialized_bytes() {
        let pool = BufferPool::for_tests();
        let mut buffer = pool.acquire();
        let data = b"Test data for AsyncRead";
        let mut reader = std::io::Cursor::new(data);

        let read = buffer.read_from(&mut reader).await.unwrap();
        assert_eq!(read, data.len());
        assert_eq!(buffer.initialized(), data.len());
        assert_eq!(buffer.as_ref(), data);
    }

    #[tokio::test]
    async fn test_read_from_is_limited_to_fixed_writable_region() {
        let pool = BufferPool::new(BufferSize::try_new(8).unwrap(), 1);
        let mut buffer = pool.acquire();
        assert_eq!(buffer.capacity(), 4096);

        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer
            .write_all(b"220 long response over eight bytes\r\n")
            .await
            .unwrap();
        drop(writer);

        let read = buffer.read_from(&mut reader).await.unwrap();
        assert_eq!(read, 8);
        assert_eq!(buffer.initialized(), 8);
        assert_eq!(buffer[..read].len(), read);
    }

    #[tokio::test]
    async fn test_read_more_appends_after_initialized_bytes() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"22");

        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"0 ready\r\n").await.unwrap();
        drop(writer);

        let read = buffer.read_more(&mut reader).await.unwrap();
        assert_eq!(read, 9);
        assert_eq!(buffer.initialized(), 11);
        assert_eq!(&*buffer, b"220 ready\r\n");
    }

    #[test]
    fn retained_range_exposes_the_same_backing_allocation_without_copying() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"discardkeepdiscard");
        let allocation = buffer.allocation_ptr();
        let capacity = buffer.capacity();

        buffer.expose_initialized_range_without_copying(7..11);

        assert_eq!(buffer.as_ref(), b"keep");
        assert_eq!(buffer.allocation_ptr(), allocation);
        assert_eq!(buffer.capacity(), capacity);
    }

    #[tokio::test]
    async fn read_more_appends_after_a_retained_prefix_without_compacting() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"discard22unused");
        let allocation = buffer.allocation_ptr();
        buffer.expose_initialized_range_without_copying(7..9);
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"0 ready\r\n").await.unwrap();
        drop(writer);

        let Some(appendable) = buffer.retained_append_permit() else {
            panic!("retained prefix should have spare tail capacity");
        };
        let AppendOutcome::Data(appended) = appendable.read(&mut reader).await.unwrap() else {
            panic!("the reader has data available");
        };
        let read = appended.as_new_bytes().len();
        let buffer = appended.into_inner();

        assert_eq!(read, 9);
        assert_eq!(buffer.as_ref(), b"220 ready\r\n");
        assert_eq!(buffer.allocation_ptr(), allocation);
        assert!(buffer.buffer.has_retained_prefix());
    }

    #[tokio::test]
    async fn retained_append_result_owns_the_new_logical_window() {
        let pool = BufferPool::new(BufferSize::try_new(8).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"discard22unused");
        buffer.expose_initialized_range_without_copying(7..9);

        let mut reader = std::io::Cursor::new(b"abcdefghi");
        let Some(appendable) = buffer.retained_append_permit() else {
            panic!("retained prefix should have logical room to append");
        };
        let AppendOutcome::Data(appended) = appendable.read(&mut reader).await.unwrap() else {
            panic!("the reader has data available");
        };

        assert_eq!(appended.previous_len(), 2);
        assert_eq!(appended.as_new_bytes(), b"abcdef");
        let buffer = appended.into_inner();
        assert_eq!(buffer.as_ref(), b"22abcdef");
        assert!(buffer.retained_append_permit().is_none());
    }

    #[tokio::test]
    async fn retained_append_result_distinguishes_eof_from_logical_exhaustion() {
        let pool = BufferPool::new(BufferSize::try_new(8).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"discard22unused");
        buffer.expose_initialized_range_without_copying(7..9);

        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        let Some(appendable) = buffer.retained_append_permit() else {
            panic!("retained prefix should have logical room to append");
        };

        let AppendOutcome::Eof(buffer) = appendable.read(&mut reader).await.unwrap() else {
            panic!("an exhausted reader should produce the typed EOF outcome");
        };
        assert_eq!(buffer.initialized(), 2);
    }

    #[tokio::test]
    async fn read_more_compacts_a_retained_prefix_when_tail_is_full() {
        let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(&vec![b'x'; 4096]);
        let allocation = buffer.allocation_ptr();
        buffer.expose_initialized_range_without_copying(4094..4096);
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"y").await.unwrap();
        drop(writer);

        let Some(appendable) = buffer.retained_append_permit() else {
            panic!("retained prefix should have logical room to append");
        };
        let AppendOutcome::Data(appended) = appendable.read(&mut reader).await.unwrap() else {
            panic!("the reader has data available");
        };
        let read = appended.as_new_bytes().len();
        assert_eq!(appended.as_new_bytes(), b"y");
        let buffer = appended.into_inner();

        assert_eq!(read, 1);
        assert_eq!(buffer.as_ref(), b"xxy");
        assert_eq!(buffer.allocation_ptr(), allocation);
    }

    #[tokio::test]
    async fn retained_append_uses_a_tiny_physical_tail_without_compacting() {
        let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(&vec![b'x'; 4095]);
        let allocation = buffer.allocation_ptr();
        buffer.expose_initialized_range_without_copying(4063..4095);
        let mut reader = std::io::Cursor::new(vec![b'y'; 4096]);

        let Some(permit) = buffer.retained_append_permit() else {
            panic!("retained prefix should have logical room to append");
        };
        let AppendOutcome::Data(appended) = permit.read(&mut reader).await.unwrap() else {
            panic!("the reader has data available");
        };

        assert_eq!(appended.as_new_bytes(), b"y");
        let buffer = appended.into_inner();
        assert_eq!(buffer.initialized(), 33);
        assert_eq!(buffer.allocation_ptr(), allocation);
        assert_eq!(buffer.buffer.visible_from, 4063);
    }

    #[tokio::test]
    async fn cancelling_retained_append_after_compaction_preserves_visible_bytes() {
        let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(&vec![b'x'; 4096]);
        let allocation = buffer.allocation_ptr();
        buffer.expose_initialized_range_without_copying(4094..4096);
        let (_writer, mut reader) = tokio::io::duplex(64);

        let Some(permit) = buffer.retained_append_permit() else {
            panic!("retained prefix should have logical room to append");
        };
        let mut read = Box::pin(permit.read(&mut reader));
        match futures::poll!(read.as_mut()) {
            std::task::Poll::Pending => {}
            std::task::Poll::Ready(_) => panic!("empty open reader should remain pending"),
        }
        drop(read);

        assert_eq!(buffer.as_ref(), b"xx");
        assert_eq!(buffer.allocation_ptr(), allocation);
        assert_eq!(buffer.buffer.visible_from, 0);
    }

    #[tokio::test]
    async fn retained_append_error_after_compaction_preserves_visible_bytes() {
        struct ErrorReader;

        impl AsyncRead for ErrorReader {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Err(std::io::Error::from(
                    std::io::ErrorKind::ConnectionReset,
                )))
            }
        }

        let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(&vec![b'x'; 4096]);
        let allocation = buffer.allocation_ptr();
        buffer.expose_initialized_range_without_copying(4094..4096);

        let Some(permit) = buffer.retained_append_permit() else {
            panic!("retained prefix should have logical room to append");
        };
        let error = match permit.read(&mut ErrorReader).await {
            Err(error) => error,
            Ok(_) => panic!("error reader should fail the append"),
        };

        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
        assert_eq!(buffer.as_ref(), b"xx");
        assert_eq!(buffer.allocation_ptr(), allocation);
        assert_eq!(buffer.buffer.visible_from, 0);
    }

    #[test]
    fn replace_leading_span_with_zero_does_not_mark_retained_prefix() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"220 12345 <id@example>\r\nbody");

        buffer.replace_leading_span_with_zero(4..9);

        assert_eq!(buffer.as_ref(), b"220 0 <id@example>\r\nbody");
        assert_eq!(buffer.buffer.visible_from, 4);
        assert!(!buffer.buffer.has_retained_prefix());
        assert!(buffer.retained_append_permit().is_none());

        // A genuinely retained prefix keeps its retained state across zero-normalization.
        let mut retained = pool.acquire();
        retained.copy_from_slice(b"discard220 12345 <id@example>\r\nbody");
        retained.expose_initialized_range_without_copying(7..35);
        retained.replace_leading_span_with_zero(4..9);

        assert_eq!(retained.as_ref(), b"220 0 <id@example>\r\nbody");
        assert!(retained.buffer.has_retained_prefix());
        assert!(retained.retained_append_permit().is_some());
    }

    #[tokio::test]
    async fn read_more_compacts_shifted_zero_prefix_when_tail_is_full() {
        let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 1);
        let mut buffer = pool.acquire();
        let mut initial = b"220 12345 <id>\r\n".to_vec();
        initial.resize(4096, b'x');
        buffer.copy_from_slice(&initial);

        buffer.replace_leading_span_with_zero(4..9);
        assert_eq!(buffer.buffer.visible_from, 4);
        assert!(!buffer.buffer.has_retained_prefix());
        assert!(buffer.retained_append_permit().is_none());

        let mut reader = std::io::Cursor::new(b"tail");
        let read = buffer.read_more(&mut reader).await.unwrap();

        assert_eq!(read, 4);
        assert_eq!(buffer.buffer.visible_from, 0);
        assert_eq!(buffer.initialized(), 4096);
        let mut expected = b"220 0 <id>\r\n".to_vec();
        expected.resize(4096, b'x');
        expected[4092..].copy_from_slice(b"tail");
        assert_eq!(buffer.as_ref(), expected.as_slice());
    }

    #[tokio::test]
    async fn fresh_read_after_a_range_view_restores_the_full_writable_region() {
        let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(&vec![b'x'; 4096]);
        let allocation = buffer.allocation_ptr();
        buffer.expose_initialized_range_without_copying(3072..4096);
        let mut reader = std::io::Cursor::new(vec![b'y'; 4096]);

        let read = buffer.read_from(&mut reader).await.unwrap();

        assert_eq!(read, 4096);
        assert_eq!(buffer.as_ref(), vec![b'y'; 4096]);
        assert_eq!(buffer.allocation_ptr(), allocation);
    }

    #[test]
    fn dropping_a_range_view_returns_the_complete_allocation_to_the_pool() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let capacity = {
            let mut buffer = pool.acquire();
            buffer.copy_from_slice(b"discardkeep");
            buffer.expose_initialized_range_without_copying(7..11);
            assert_eq!(buffer.as_ref(), b"keep");
            buffer.capacity()
        };

        let buffer = pool
            .try_acquire()
            .expect("range view should return its allocation to the pool");
        assert_eq!(buffer.capacity(), capacity);
        assert!(buffer.is_empty());
    }

    #[test]
    fn freezing_a_range_view_exposes_only_the_selected_bytes() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"discardkeepdiscard");
        buffer.expose_initialized_range_without_copying(7..11);

        assert_eq!(buffer.freeze(), Bytes::from_static(b"keep"));
    }

    #[tokio::test]
    async fn test_read_more_is_limited_to_remaining_fixed_writable_region() {
        let pool = BufferPool::new(BufferSize::try_new(8).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"22");
        assert_eq!(buffer.available_read_capacity(), 6);

        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"0 long response\r\n").await.unwrap();
        drop(writer);

        let read = buffer.read_more(&mut reader).await.unwrap();
        assert_eq!(read, 6);
        assert_eq!(buffer.initialized(), 8);
        assert_eq!(buffer.available_read_capacity(), 0);
        assert_eq!(&*buffer, b"220 long");
    }

    #[test]
    fn retained_append_permit_allows_large_full_tail_compaction() {
        let pool = BufferPool::new(BufferSize::try_new(16384).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(&vec![b'x'; 16384]);
        // 8192-byte retained prefix with 0 physical tail must still compact so large
        // pipelined reads refill inside the pooled buffer instead of splitting writes.
        buffer.expose_initialized_range_without_copying(8192..16384);
        assert!(buffer.buffer.tail_is_full());
        assert!(buffer.retained_append_permit().is_some());

        // When the visible slice already fills the read limit, no room remains to append.
        let mut full = pool.acquire();
        full.copy_from_slice(&vec![b'x'; 16384]);
        full.expose_initialized_range_without_copying(0..16384);
        assert!(full.retained_append_permit().is_none());
    }

    #[test]
    fn compact_visible_resets_when_visible_slice_is_empty() {
        let pool = BufferPool::new(BufferSize::try_new(64).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"abcdef");
        buffer.buffer.visible_from = 6;
        assert_eq!(buffer.initialized(), 0);

        buffer.buffer.compact_visible();
        assert_eq!(buffer.buffer.visible_from, 0);
        assert_eq!(buffer.buffer.bytes.len(), 0);
    }

    #[test]
    fn test_copy_from_slice_overwrites_and_allows_up_to_capacity() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let mut buffer = pool.acquire();
        let capacity = buffer.capacity();

        buffer.copy_from_slice(b"previous bytes");
        assert_eq!(&*buffer, b"previous bytes");

        let data = vec![b'X'; capacity];
        buffer.copy_from_slice(&data);
        assert_eq!(buffer.initialized(), capacity);
        assert_eq!(&buffer[..4], b"XXXX");
        assert_eq!(buffer.capacity(), capacity);
    }

    #[test]
    #[should_panic(expected = "data exceeds buffer capacity")]
    fn test_copy_from_slice_rejects_larger_than_capacity() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let mut buffer = pool.acquire();
        let too_large = vec![b'X'; buffer.capacity() + 1];

        buffer.copy_from_slice(&too_large);
    }

    #[test]
    fn test_clear_only_changes_initialized_length() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let mut buffer = pool.acquire();
        let capacity = buffer.capacity();

        buffer.copy_from_slice(b"abcdef");
        buffer.clear();
        assert_eq!(buffer.initialized(), 0);
        assert_eq!(buffer.len(), 0);
        assert_eq!(buffer.capacity(), capacity);
    }

    #[test]
    fn test_resized_buffers_are_discarded_instead_of_repooled() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1).with_capture_pool(8, 1);

        let normal_capacity = {
            let mut buffer = pool.acquire();
            let capacity = buffer.capacity();
            buffer.extend_from_slice(&vec![b'N'; capacity + 1]);
            assert!(buffer.capacity() > capacity);
            capacity
        };

        let buffer = pool.acquire();
        assert_eq!(buffer.capacity(), normal_capacity);
        drop(buffer);

        {
            let mut capture = pool.acquire_capture();
            capture.extend_from_slice(&[b'C'; 9]);
            assert!(capture.capacity() > 8);
        }

        let capture = pool.acquire_capture();
        assert_eq!(capture.capacity(), 8);
    }

    #[test]
    fn test_buffer_pool_get_and_return() {
        let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 5);

        // Get a buffer
        let buffer = pool.acquire();
        assert_eq!(buffer.capacity(), 4096);
        assert_eq!(buffer.initialized(), 0);

        // Callers see an empty initialized slice until data is read or copied in.

        // Drop it (automatically returns to pool)
        drop(buffer);

        // Get it again - should be from pool
        let buffer2 = pool.acquire();
        assert_eq!(buffer2.capacity(), 4096);
    }

    #[test]
    fn test_buffer_pool_exhaustion() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 2);

        // Lazily allocate all pool-owned buffers.
        let buf1 = pool.acquire();
        let buf2 = pool.acquire();

        // Pool is exhausted, should create new buffer
        let buf3 = pool.acquire();
        assert_eq!(buf3.capacity(), 4096);

        // Drop buffers (automatically returned)
        drop(buf1);
        drop(buf2);
        drop(buf3);
    }

    #[test]
    fn test_try_acquire_reports_exhaustion_without_allocating() {
        let _guard = hot_path_metrics_test_guard();
        reset_hot_path_allocation_metrics();
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);

        assert!(pool.try_acquire().is_none());
        {
            let buffer = pool.acquire();
            assert_eq!(buffer.capacity(), 4096);
        }

        let _held = pool.try_acquire().expect("warmed buffer available");

        let before = hot_path_allocation_metrics_snapshot();

        assert!(pool.try_acquire().is_none());

        let after = hot_path_allocation_metrics_snapshot();
        assert_eq!(
            after.regular_pool_fallback_allocations,
            before.regular_pool_fallback_allocations
        );
        assert!(after.regular_pool_exhaustions > before.regular_pool_exhaustions);
        assert_eq!(pool.stats(), (0, 1, 1));
    }

    struct BufferHoldLogThresholdGuard(Option<Option<u64>>);

    impl BufferHoldLogThresholdGuard {
        fn set(threshold_micros: Option<u64>) -> Self {
            let previous = TEST_BUFFER_HOLD_LOG_THRESHOLD_MICROS
                .with(|cell| cell.replace(Some(threshold_micros)));
            Self(previous)
        }
    }

    impl Drop for BufferHoldLogThresholdGuard {
        fn drop(&mut self) {
            TEST_BUFFER_HOLD_LOG_THRESHOLD_MICROS.with(|cell| cell.set(self.0));
        }
    }

    #[test]
    fn pooled_buffer_size_stays_compact() {
        let size = std::mem::size_of::<PooledBuffer>();
        assert!(
            size <= 80,
            "PooledBuffer grew to {size} bytes; keep pooled buffer handle compact"
        );
    }

    #[test]
    fn test_buffer_hold_metrics_record_regular_and_capture_drops() {
        let _guard = hot_path_metrics_test_guard();
        let _threshold = BufferHoldLogThresholdGuard::set(None);
        reset_hot_path_allocation_metrics();
        let pool =
            BufferPool::new(BufferSize::try_new(1024).unwrap(), 1).with_capture_pool(8192, 1);
        let before = hot_path_allocation_metrics_snapshot();

        for _ in 0..128 {
            drop(pool.acquire());
        }
        for _ in 0..64 {
            drop(pool.acquire_capture());
        }

        let after = hot_path_allocation_metrics_snapshot();
        assert_eq!(
            after.regular_pool_buffer_holds - before.regular_pool_buffer_holds,
            128
        );
        assert_eq!(
            after.regular_pool_buffer_hold_samples - before.regular_pool_buffer_hold_samples,
            2
        );
        assert_eq!(
            after.capture_pool_buffer_holds - before.capture_pool_buffer_holds,
            64
        );
        assert_eq!(
            after.capture_pool_buffer_hold_samples - before.capture_pool_buffer_hold_samples,
            1
        );
    }

    #[test]
    fn test_buffer_hold_samples_equal_holds_when_hold_logging_threshold_is_enabled() {
        let _guard = hot_path_metrics_test_guard();
        let threshold = super::parse_buffer_hold_log_threshold_micros("1");
        assert_eq!(threshold, Some(1000));
        let _threshold = BufferHoldLogThresholdGuard::set(threshold);
        reset_hot_path_allocation_metrics();
        let pool =
            BufferPool::new(BufferSize::try_new(1024).unwrap(), 1).with_capture_pool(8192, 1);
        let before = hot_path_allocation_metrics_snapshot();

        for _ in 0..10 {
            drop(pool.acquire());
            drop(pool.acquire_capture());
        }

        let after = hot_path_allocation_metrics_snapshot();
        assert_eq!(
            after.regular_pool_buffer_holds - before.regular_pool_buffer_holds,
            10
        );
        assert_eq!(
            after.regular_pool_buffer_hold_samples - before.regular_pool_buffer_hold_samples,
            10
        );
        assert_eq!(
            after.capture_pool_buffer_holds - before.capture_pool_buffer_holds,
            10
        );
        assert_eq!(
            after.capture_pool_buffer_hold_samples - before.capture_pool_buffer_hold_samples,
            10
        );
    }

    #[test]
    fn test_set_response_write_metrics_enabled_toggles_flag() {
        let _guard = response_write_metrics_test_guard();
        let was_enabled = super::response_write_metrics_enabled();

        super::set_response_write_metrics_enabled(!was_enabled);
        assert_eq!(super::response_write_metrics_enabled(), !was_enabled);

        super::set_response_write_metrics_enabled(was_enabled);
    }

    #[test]
    fn test_oversized_capture_buffer_is_not_reused() {
        let pool =
            BufferPool::new(BufferSize::try_new(1024).unwrap(), 1).with_capture_pool(8192, 1);

        let mut capture = pool.acquire_capture();
        capture.extend_from_slice(&vec![b'X'; 8193]);
        assert!(capture.capacity() > 8192);
        drop(capture);

        let capture2 = pool.acquire_capture();
        assert_eq!(capture2.capacity(), 8192);
    }

    #[test]
    fn test_capture_pool_lazily_allocates_configured_count() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1).with_capture_pool(8, 4);

        assert_eq!(pool.capture.available(), 0);
        assert_eq!(pool.capture.allocated(), 0);

        let buffers = [
            pool.acquire_capture(),
            pool.acquire_capture(),
            pool.acquire_capture(),
            pool.acquire_capture(),
        ];

        assert_eq!(pool.capture.available(), 0);
        assert_eq!(pool.capture.allocated(), 4);
        assert!(buffers.iter().all(|buffer| buffer.capacity() == 8));
        drop(buffers);

        assert_eq!(pool.capture.available(), 4);
    }

    #[test]
    fn test_chunked_response_helpers_without_flattening() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1).with_capture_pool(8, 4);
        let mut response = ChunkedResponse::default();
        response.extend_from_slice(&pool, b"220 0 <id>\r\nBody\r\n.\r\n");

        let chunks: Vec<&[u8]> = response.iter_chunks().collect();
        assert!(chunks.len() > 1, "test requires multi-chunk buffering");
        assert_eq!(chunks.concat(), b"220 0 <id>\r\nBody\r\n.\r\n");

        let mut prefix = SmallVec::<[u8; 128]>::new();
        response.copy_prefix_into(12, &mut prefix);
        assert_eq!(&prefix[..], b"220 0 <id>\r\n");
    }

    #[test]
    fn test_chunked_response_uses_more_capture_buffers_instead_of_growing_one() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1).with_capture_pool(8, 4);
        let mut response = ChunkedResponse::default();

        response.extend_from_slice(&pool, b"123456789abcdefghi");

        let chunks: Vec<&[u8]> = response.iter_chunks().collect();
        assert_eq!(
            chunks.iter().map(|chunk| chunk.len()).collect::<Vec<_>>(),
            vec![8, 8, 2]
        );
    }

    #[test]
    fn test_chunked_response_copy_prefix_clamps_to_length() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1).with_capture_pool(8, 4);
        let mut response = ChunkedResponse::default();
        response.extend_from_slice(&pool, b"430\r\n");

        let mut prefix = SmallVec::<[u8; 128]>::new();
        response.copy_prefix_into(64, &mut prefix);
        assert_eq!(&prefix[..], b"430\r\n");
    }

    #[test]
    fn test_chunked_response_can_own_range_without_copying() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 2);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"xx220 0 <id>\r\nBody\r\n.\r\nyy");
        let expected_ptr = buffer.as_ref()[2..].as_ptr();

        let mut response = ChunkedResponse::default();
        response.push_buffer_range(buffer, 2..23);

        let first = response.first_chunk().expect("range chunk");
        assert_eq!(first.as_ptr(), expected_ptr);
        assert_eq!(first, b"220 0 <id>\r\nBody\r\n.\r\n");
    }

    #[test]
    fn test_chunked_response_can_share_pooled_range_without_copying() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 2);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"xx220 0 <id>\r\nBody\r\n.\r\nyy");
        let shared = std::sync::Arc::new(buffer);
        let expected_ptr = shared.as_ref()[2..].as_ptr();

        let mut response = ChunkedResponse::default();
        response.push_shared_pooled_range(std::sync::Arc::clone(&shared), 2..23);

        let first = response.first_chunk().expect("shared pooled range chunk");
        assert_eq!(first.as_ptr(), expected_ptr);
        assert_eq!(first, b"220 0 <id>\r\nBody\r\n.\r\n");
        drop(response);
        drop(shared);
        assert_eq!(pool.available_buffers(), 1);
    }

    #[test]
    fn test_freeze_detaches_bytes_from_pool_ownership() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 1);
        let mut buffer = pool.acquire();
        buffer.copy_from_slice(b"223 0 <id>\r\n");
        assert_eq!(pool.available_buffers(), 0);

        let bytes = buffer.freeze();
        assert_eq!(&bytes[..], b"223 0 <id>\r\n");

        drop(bytes);

        assert_eq!(
            pool.available_buffers(),
            0,
            "dropping frozen bytes must not return the detached allocation to the pool"
        );
    }

    #[tokio::test]
    async fn test_buffer_pool_concurrent_access() {
        let pool = BufferPool::new(BufferSize::try_new(2048).unwrap(), 10);

        // Spawn multiple tasks accessing the pool concurrently
        let mut handles = vec![];

        for _ in 0..20 {
            let pool_clone = pool.clone();
            let handle = tokio::spawn(async move {
                let buffer = pool_clone.acquire();
                assert_eq!(buffer.capacity(), 4096);
                // Simulate some work
                tokio::time::sleep(tokio::time::Duration::from_millis(1)).await;
            });
            handles.push(handle);
        }

        // Wait for all tasks to complete
        for handle in handles {
            handle.await.unwrap();
        }
    }

    #[test]
    fn test_buffer_alignment() {
        let pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 1);
        let buffer = pool.acquire();

        // Buffer capacity should be aligned to page boundaries (4KB)
        assert!(buffer.capacity() >= 8192);
        // Should be page-aligned (multiple of 4096)
        assert_eq!(buffer.capacity() % 4096, 0);
    }

    #[test]
    fn test_buffer_clear_and_resize() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 2);

        let mut buffer = pool.acquire();

        // Write data using copy_from_slice
        let data = vec![42u8; 101];
        buffer.copy_from_slice(&data);
        assert_eq!(buffer.initialized(), 101);

        // Drop returns it to pool
        drop(buffer);

        // Get it again - may contain old data (performance optimization)
        let buffer2 = pool.acquire();
        assert_eq!(buffer2.capacity(), 4096);
        // Note: buffer may contain previous bytes outside the initialized range.
    }

    #[test]
    fn test_buffer_pool_max_size_enforcement() {
        let pool = BufferPool::new(BufferSize::try_new(512).unwrap(), 3);

        // Get all buffers
        let buf1 = pool.acquire();
        let buf2 = pool.acquire();
        let buf3 = pool.acquire();

        // Get one more (should create new)
        let buf4 = pool.acquire();

        // Drop all buffers (automatically returned)
        drop(buf1);
        drop(buf2);
        drop(buf3);
        drop(buf4);

        // Pool should not exceed max size
        // (We can't directly test pool size, but the implementation handles it)
    }

    #[test]
    fn test_buffer_wrong_size_not_returned() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 2);

        let buffer = pool.acquire();
        assert_eq!(buffer.capacity(), 4096);

        // PooledBuffer auto-returns on drop with correct size enforcement in Drop impl
        drop(buffer);
    }

    #[test]
    fn test_buffer_pool_multiple_get_return_cycles() {
        let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 5);

        // Do multiple get/return cycles
        for i in 0u8..20 {
            let mut buffer = pool.acquire();
            assert_eq!(buffer.capacity(), 4096);

            // Write some data using copy_from_slice
            let data = vec![i; 1];
            buffer.copy_from_slice(&data);
            assert_eq!(buffer.initialized(), 1);
        }
    }

    #[test]
    fn test_buffer_pool_clone() {
        let pool1 = BufferPool::new(BufferSize::try_new(1024).unwrap(), 5);
        let _pool2 = pool1;

        // Both should share the same underlying pool
        // (Arc ensures shared ownership)
    }

    #[test]
    fn test_different_buffer_sizes() {
        let small_pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 5);
        let medium_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 5);
        let large_pool = BufferPool::new(BufferSize::try_new(65536).unwrap(), 5);

        let small_buf = small_pool.acquire();
        let medium_buf = medium_pool.acquire();
        let large_buf = large_pool.acquire();

        assert_eq!(small_buf.capacity(), 4096);
        assert_eq!(medium_buf.capacity(), 8192);
        assert_eq!(large_buf.capacity(), 65536);

        // Buffers auto-return on drop
    }

    #[tokio::test]
    async fn test_buffer_pool_stress() {
        let pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 10);

        // Stress test with many concurrent operations
        let mut handles = vec![];

        for _ in 0..100 {
            let pool_clone = pool.clone();
            let handle = tokio::spawn(async move {
                for _ in 0..10 {
                    let buffer = pool_clone.acquire();
                    assert_eq!(buffer.capacity(), 4096);
                }
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.await.unwrap();
        }
    }

    #[test]
    fn test_pooled_buffer_deref() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 5);
        let mut buffer = pool.acquire();

        // Initially no initialized bytes
        assert_eq!(buffer.len(), 0);

        // Write data
        buffer.copy_from_slice(b"Hello");

        // Deref should return only initialized portion
        assert_eq!(buffer.len(), 5);
        assert_eq!(&*buffer, b"Hello");
    }

    #[test]
    fn test_pooled_buffer_as_ref() {
        let pool = BufferPool::new(BufferSize::try_new(512).unwrap(), 5);
        let mut buffer = pool.acquire();

        buffer.copy_from_slice(b"Test data");

        // AsRef should return initialized portion
        let slice: &[u8] = buffer.as_ref();
        assert_eq!(slice, b"Test data");
        assert_eq!(slice.len(), 9);
    }

    #[test]
    fn test_copy_from_slice_updates_initialized() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 5);
        let mut buffer = pool.acquire();

        assert_eq!(buffer.initialized(), 0);

        buffer.copy_from_slice(b"abc");
        assert_eq!(buffer.initialized(), 3);

        buffer.copy_from_slice(b"longer text");
        assert_eq!(buffer.initialized(), 11);
    }

    #[test]
    #[should_panic(expected = "data exceeds buffer capacity")]
    fn test_copy_from_slice_panic_on_overflow() {
        let pool = BufferPool::new(BufferSize::try_new(10).unwrap(), 5);
        let mut buffer = pool.acquire();

        let too_large = vec![0u8; buffer.capacity() + 1];
        buffer.copy_from_slice(&too_large); // Should panic
    }

    #[test]
    fn test_buffer_pool_debug() {
        let pool = BufferPool::new(BufferSize::try_new(2048).unwrap(), 5);
        let debug_str = format!("{pool:?}");
        assert!(debug_str.contains("BufferPool"));
    }

    #[test]
    fn test_buffer_initialized_tracking() {
        let pool = BufferPool::new(BufferSize::try_new(1024).unwrap(), 5);
        let mut buffer = pool.acquire();

        // Test multiple writes update initialized correctly
        buffer.copy_from_slice(b"First");
        assert_eq!(buffer.initialized(), 5);
        assert_eq!(&*buffer, b"First");

        buffer.copy_from_slice(b"Second write");
        assert_eq!(buffer.initialized(), 12);
        assert_eq!(&*buffer, b"Second write");
    }

    #[test]
    fn test_buffer_capacity_vs_initialized() {
        let pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 5);
        let mut buffer = pool.acquire();

        // Capacity is full buffer size
        assert_eq!(buffer.capacity(), 8192);

        // Initialized is what we've written
        assert_eq!(buffer.initialized(), 0);

        buffer.copy_from_slice(b"Small");
        assert_eq!(buffer.capacity(), 8192);
        assert_eq!(buffer.initialized(), 5);
    }

    #[test]
    fn test_empty_slice_copy() {
        let pool = BufferPool::new(BufferSize::try_new(512).unwrap(), 5);
        let mut buffer = pool.acquire();

        // Copying empty slice should work
        buffer.copy_from_slice(&[]);
        assert_eq!(buffer.initialized(), 0);
        assert_eq!(&*buffer, b"");
    }

    #[test]
    fn test_buffer_reuse_preserves_capacity() {
        let pool = BufferPool::new(BufferSize::try_new(2048).unwrap(), 5);

        {
            let mut buffer = pool.acquire();
            buffer.copy_from_slice(b"test");
            assert_eq!(buffer.capacity(), 4096);
        } // Drop returns to pool

        let buffer2 = pool.acquire();
        // Should have same capacity when reused
        assert_eq!(buffer2.capacity(), 4096);
    }

    #[test]
    fn test_buffer_size_alignment() {
        // Test that create_aligned_buffer aligns both size and pointer to 4096-byte pages
        let buffer = BufferPool::create_aligned_buffer(1000);
        assert_eq!(buffer.len(), 0);
        assert_eq!(buffer.capacity() % 4096, 0);
        assert_eq!((buffer.as_ptr() as usize) % 4096, 0);

        let buffer2 = BufferPool::create_aligned_buffer(8192);
        assert_eq!(buffer2.len(), 0);
        assert_eq!(buffer2.capacity() % 4096, 0);
        assert_eq!((buffer2.as_ptr() as usize) % 4096, 0);

        // Large (>128 KiB) buffers are served by glibc mmap() at +0x10 unless aligned.
        let large = BufferPool::create_aligned_buffer(1024 * 1024);
        assert_eq!(large.len(), 0);
        assert_eq!(large.capacity(), 1024 * 1024);
        assert_eq!((large.as_ptr() as usize) % 4096, 0);
    }

    #[test]
    fn test_pool_regular_and_capture_buffers_stay_page_aligned_after_reuse() {
        let pool = BufferPool::new(BufferSize::try_new(1024 * 1024).unwrap(), 2)
            .with_capture_pool(1024 * 1024, 2);

        let mut reg = pool.acquire();
        let reg_ptr = reg.allocation_ptr();
        assert_eq!((reg_ptr as usize) % 4096, 0);
        reg.copy_from_slice(b"hello");
        drop(reg);

        let reg_reused = pool.acquire();
        assert_eq!(reg_reused.allocation_ptr(), reg_ptr);
        assert_eq!((reg_reused.allocation_ptr() as usize) % 4096, 0);

        let mut cap = pool.acquire_capture();
        let cap_ptr = cap.allocation_ptr();
        assert_eq!((cap_ptr as usize) % 4096, 0);
        cap.copy_from_slice(b"world");
        drop(cap);

        let cap_reused = pool.acquire_capture();
        assert_eq!(cap_reused.allocation_ptr(), cap_ptr);
        assert_eq!((cap_reused.allocation_ptr() as usize) % 4096, 0);

        // Non-page-multiple capture capacities stay exact while remaining page-aligned.
        let odd_cap_pool =
            BufferPool::new(BufferSize::try_new(4096).unwrap(), 1).with_capture_pool(4097, 1);
        let odd_cap = odd_cap_pool.acquire_capture();
        assert_eq!((odd_cap.allocation_ptr() as usize) % 4096, 0);
        assert_eq!(odd_cap.capacity(), 4097);
    }

    #[test]
    fn test_buffer_pool_recycles_lifo_order() {
        let pool =
            BufferPool::new(BufferSize::try_new(4096).unwrap(), 4).with_capture_pool(4096, 4);

        let buf_a = pool.acquire();
        let buf_b = pool.acquire();
        let ptr_a = buf_a.allocation_ptr();
        let ptr_b = buf_b.allocation_ptr();
        assert_ne!(ptr_a, ptr_b);

        drop(buf_a);
        drop(buf_b);

        let reacquired_first = pool.acquire();
        assert_eq!(reacquired_first.allocation_ptr(), ptr_b);
        let reacquired_second = pool.acquire();
        assert_eq!(reacquired_second.allocation_ptr(), ptr_a);

        drop(reacquired_first);
        drop(reacquired_second);

        let cap_a = pool.acquire_capture();
        let cap_b = pool.acquire_capture();
        let cap_ptr_a = cap_a.allocation_ptr();
        let cap_ptr_b = cap_b.allocation_ptr();
        assert_ne!(cap_ptr_a, cap_ptr_b);

        drop(cap_a);
        drop(cap_b);

        let cap_first = pool.acquire_capture();
        assert_eq!(cap_first.allocation_ptr(), cap_ptr_b);
        let cap_second = pool.acquire_capture();
        assert_eq!(cap_second.allocation_ptr(), cap_ptr_a);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        #[test]
        fn prop_buffer_pool_preserves_capacity_lifo_and_retained_bytes(
            pool_size in 1usize..=6usize,
            page_mult in 1usize..=4usize,
            ops in proptest::collection::vec(
                (0u8..6u8, 0usize..16usize, proptest::collection::vec(proptest::prelude::any::<u8>(), 0..=256)),
                1..=48,
            ),
        ) {
            let buf_bytes = page_mult * 4096;
            let pool = BufferPool::new(BufferSize::try_new(buf_bytes).unwrap(), pool_size)
                .with_capture_pool(buf_bytes, pool_size);
            let mut live_regular: Vec<PooledBuffer> = Vec::new();
            let mut live_capture: Vec<PooledBuffer> = Vec::new();

            for (op, idx_seed, payload) in ops {
                match op {
                    // Acquire regular buffer (pooled or fallback when exhausted).
                    0 => {
                        let buf = pool.acquire();
                        proptest::prop_assert_eq!(buf.initialized(), 0);
                        proptest::prop_assert_eq!(buf.capacity() % 4096, 0);
                        proptest::prop_assert!(buf.capacity() >= buf_bytes);
                        live_regular.push(buf);
                    }
                    // Acquire capture buffer (pooled or fallback when exhausted).
                    1 => {
                        let buf = pool.acquire_capture();
                        proptest::prop_assert_eq!(buf.initialized(), 0);
                        proptest::prop_assert!(buf.capacity() >= buf_bytes);
                        live_capture.push(buf);
                    }
                    // Write payload into a live regular buffer and verify byte fidelity.
                    2 => {
                        if !live_regular.is_empty() {
                            let idx = idx_seed % live_regular.len();
                            let buf = &mut live_regular[idx];
                            buf.copy_from_slice(&payload);
                            proptest::prop_assert_eq!(&buf[..buf.initialized()], payload.as_slice());
                        }
                    }
                    // Write payload into a live capture buffer and grow beyond initial bytes.
                    3 => {
                        if !live_capture.is_empty() {
                            let idx = idx_seed % live_capture.len();
                            let buf = &mut live_capture[idx];
                            buf.copy_from_slice(&payload);
                            proptest::prop_assert_eq!(&buf[..buf.initialized()], payload.as_slice());
                        }
                    }
                    // Drop a regular buffer.
                    4 => {
                        if !live_regular.is_empty() {
                            let idx = idx_seed % live_regular.len();
                            drop(live_regular.remove(idx));
                        }
                    }
                    // Drop a capture buffer.
                    _ => {
                        if !live_capture.is_empty() {
                            let idx = idx_seed % live_capture.len();
                            drop(live_capture.remove(idx));
                        }
                    }
                }

                let (available, _in_use, max) = pool.stats();
                proptest::prop_assert_eq!(max, pool_size);
                proptest::prop_assert!(available <= pool_size);
            }

            // Dropping all live buffers must leave pool bounded by pool_size and
            // subsequent acquisitions must always start cleanly at initialized == 0.
            live_regular.clear();
            live_capture.clear();
            let (available, in_use, max) = pool.stats();
            proptest::prop_assert_eq!(max, pool_size);
            proptest::prop_assert_eq!(in_use, 0);
            proptest::prop_assert!(available <= pool_size);

            for _ in 0..pool_size {
                let reg = pool.acquire();
                proptest::prop_assert_eq!(reg.initialized(), 0);
                let cap = pool.acquire_capture();
                proptest::prop_assert_eq!(cap.initialized(), 0);
            }
        }
    }
}

// These snippets compile against the actual private capabilities, not public
// stand-ins. The script checks a successful control and precise error codes.
#[cfg(response_contract)]
#[allow(dead_code)]
mod contracts {
    use super::*;

    async fn append_permission(buffer: &mut PooledBuffer, reader: &mut (impl AsyncRead + Unpin)) {
        let permit = buffer
            .retained_append_permit()
            .expect("retained writable input");
        let outcome = permit.read(reader).await.expect("read");
        #[cfg(response_contract = "append_twice")]
        let _ = permit.read(reader).await;
        if let AppendOutcome::Data(appended) = outcome {
            #[cfg(response_contract = "append_alias")]
            buffer.copy_from_slice(b"changed");
            std::hint::black_box(appended.as_new_bytes());
        }
    }
}
