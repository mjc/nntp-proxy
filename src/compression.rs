//! Compression support for wire compression (RFC 8054)
//!
//! This module provides the `DecompressStream` wrapper type used by
//! `ConnectionStream::CompressedPlain` and `ConnectionStream::CompressedTls`.
//!
//! Implements bidirectional deflate compression using raw DEFLATE (no zlib header)
//! as specified in RFC 8054 §2.2.2.

use std::fmt;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const COMPRESSED_BUF_SIZE: usize = 8192;
const WRITE_BUF_SIZE: usize = 16384; // Pre-allocated for poll_write compressed output
const DEFAULT_COMPRESS_LEVEL: u32 = 1; // Fast compression (latency > ratio for a proxy)

fn counter_delta_to_usize(before: u64, after: u64) -> usize {
    let delta = after.saturating_sub(before);
    usize::try_from(delta).expect("flate2 byte counter delta is bounded by the caller buffer size")
}

/// Tracks whether a pre-allocated output buffer has pending data to drain.
#[derive(Debug, Clone, Copy)]
enum DrainState {
    Idle,
    Draining { pos: usize, len: usize },
}

/// Try to write pending bytes from `buf` to inner based on `state`.
/// Returns Ready(Ok(())) when fully drained or idle, Pending if inner isn't ready.
fn poll_drain_buf<S: AsyncWrite>(
    mut inner: Pin<&mut S>,
    cx: &mut Context<'_>,
    buf: &[u8],
    state: &mut DrainState,
) -> Poll<io::Result<()>> {
    let DrainState::Draining { pos, len } = state else {
        return Poll::Ready(Ok(()));
    };
    while *pos < *len {
        let n = ready!(inner.as_mut().poll_write(cx, &buf[*pos..*len]))?;
        if n == 0 {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "inner stream write returned 0",
            )));
        }
        *pos += n;
    }
    *state = DrainState::Idle;
    Poll::Ready(Ok(()))
}

/// Drain the compressor with the given flush mode, writing all output to the inner stream.
fn poll_compress_drain<S: AsyncWrite>(
    compressor: &mut flate2::Compress,
    mut inner: Pin<&mut S>,
    cx: &mut Context<'_>,
    buf: &mut [u8],
    state: &mut DrainState,
    flush: flate2::FlushCompress,
) -> Poll<io::Result<()>> {
    loop {
        ready!(poll_drain_buf(inner.as_mut(), cx, buf, state))?;

        let before_out = compressor.total_out();
        compressor
            .compress(&[], buf, flush)
            .map_err(io::Error::other)?;
        let produced = counter_delta_to_usize(before_out, compressor.total_out());

        if produced > 0 {
            *state = DrainState::Draining {
                pos: 0,
                len: produced,
            };
        }

        if produced < buf.len() {
            ready!(poll_drain_buf(inner.as_mut(), cx, buf, state))?;
            return Poll::Ready(Ok(()));
        }
    }
}

/// Decompress `input` into `buf`, returning `(consumed, done)`.
/// `done` is true if output was produced or the stream ended.
fn try_decompress(
    decompressor: &mut flate2::Decompress,
    input: &[u8],
    buf: &mut ReadBuf<'_>,
    stats: &mut u64,
) -> io::Result<(usize, bool)> {
    let out_slice = buf.initialize_unfilled();
    if out_slice.is_empty() {
        return Ok((0, true));
    }

    let before_in = decompressor.total_in();
    let before_out = decompressor.total_out();

    let decompress_status = decompressor
        .decompress(input, out_slice, flate2::FlushDecompress::None)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let consumed = counter_delta_to_usize(before_in, decompressor.total_in());
    let produced = counter_delta_to_usize(before_out, decompressor.total_out());

    if produced > 0 {
        *stats += produced as u64;
        buf.advance(produced);
    }

    Ok((
        consumed,
        produced > 0 || matches!(decompress_status, flate2::Status::StreamEnd),
    ))
}

pin_project_lite::pin_project! {
    /// Bidirectional deflate stream wrapper for RFC 8054 COMPRESS DEFLATE.
    ///
    /// Reads: decompresses data from the inner stream (network → decompress → caller).
    /// Writes: compresses data to the inner stream (caller → compress → network).
    pub struct DecompressStream<S> {
        #[pin]
        inner: S,
        // Read side: network → decompress → caller
        decompressor: flate2::Decompress,
        compressed_buf: Box<[u8]>,
        compressed_pos: usize,
        compressed_len: usize,
        pending_decoded: Option<u8>,
        // Write side: caller → compress → network
        compressor: flate2::Compress,
        write_buf: Box<[u8]>,
        flush_buf: Box<[u8]>,
        write_drain: DrainState,
        flush_drain: DrainState,
        // Stats
        bytes_compressed_in: u64,
        bytes_decompressed_out: u64,
    }
}

impl<S> DecompressStream<S> {
    /// Wrap a stream for bidirectional deflate compression with the default (fast) level.
    pub fn new(inner: S) -> Self {
        Self::with_level(inner, DEFAULT_COMPRESS_LEVEL)
    }

    /// Wrap a stream with a specific compression level (0-9).
    pub fn with_level(inner: S, level: u32) -> Self {
        let level = flate2::Compression::new(level.min(9));
        Self {
            inner,
            // Raw deflate, no zlib header (RFC 8054 §2.2.2)
            decompressor: flate2::Decompress::new(false),
            compressed_buf: vec![0u8; COMPRESSED_BUF_SIZE].into_boxed_slice(),
            compressed_pos: 0,
            compressed_len: 0,
            pending_decoded: None,
            compressor: flate2::Compress::new(level, false),
            write_buf: vec![0u8; WRITE_BUF_SIZE].into_boxed_slice(),
            flush_buf: vec![0u8; WRITE_BUF_SIZE].into_boxed_slice(),
            write_drain: DrainState::Idle,
            flush_drain: DrainState::Idle,
            bytes_compressed_in: 0,
            bytes_decompressed_out: 0,
        }
    }

    /// Get a reference to the inner stream.
    #[inline]
    pub const fn get_ref(&self) -> &S {
        &self.inner
    }

    pub const fn get_mut(&mut self) -> &mut S {
        &mut self.inner
    }

    /// Returns `true` if the decoder holds unread application data, has reached
    /// stream end, or failed decoding buffered bytes. Pure DEFLATE flush padding
    /// that produces no application bytes is consumed without tainting reuse.
    #[must_use]
    pub fn has_pending_output(&mut self) -> bool {
        if self.pending_decoded.is_some() {
            return true;
        }
        let mut probe = [0u8; 1];
        loop {
            let input = &self.compressed_buf[self.compressed_pos..self.compressed_len];
            let before_in = self.decompressor.total_in();
            let before_out = self.decompressor.total_out();
            let status =
                match self
                    .decompressor
                    .decompress(input, &mut probe, flate2::FlushDecompress::None)
                {
                    Ok(status) => status,
                    Err(_) => return true,
                };
            let consumed = counter_delta_to_usize(before_in, self.decompressor.total_in());
            let produced = counter_delta_to_usize(before_out, self.decompressor.total_out());
            self.compressed_pos += consumed;
            if produced > 0 {
                self.pending_decoded = Some(probe[0]);
                return true;
            }
            if matches!(status, flate2::Status::StreamEnd) {
                return true;
            }
            if consumed == 0 {
                return false;
            }
        }
    }
}

impl<S: fmt::Debug> fmt::Debug for DecompressStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecompressStream")
            .field("inner", &self.inner)
            .field("compressed_pos", &self.compressed_pos)
            .field("compressed_len", &self.compressed_len)
            .field("bytes_compressed_in", &self.bytes_compressed_in)
            .field("bytes_decompressed_out", &self.bytes_decompressed_out)
            .finish_non_exhaustive()
    }
}

impl<S: AsyncRead> AsyncRead for DecompressStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut this = self.project();
        if let Some(byte) = this.pending_decoded.take() {
            if buf.remaining() == 0 {
                *this.pending_decoded = Some(byte);
                return Poll::Ready(Ok(()));
            }
            buf.put_slice(&[byte]);
            *this.bytes_decompressed_out += 1;
            return Poll::Ready(Ok(()));
        }
        loop {
            if *this.compressed_pos < *this.compressed_len {
                let input = &this.compressed_buf[*this.compressed_pos..*this.compressed_len];
                let (consumed, done) =
                    try_decompress(this.decompressor, input, buf, this.bytes_decompressed_out)?;
                *this.compressed_pos += consumed;
                if done {
                    return Poll::Ready(Ok(()));
                }
                continue;
            }

            let (_, done) =
                try_decompress(this.decompressor, &[], buf, this.bytes_decompressed_out)?;
            if done {
                return Poll::Ready(Ok(()));
            }

            // Inline poll_fill_buffer (can't call &mut self methods from projection)
            *this.compressed_pos = 0;
            *this.compressed_len = 0;
            let mut read_buf = ReadBuf::new(this.compressed_buf);
            ready!(this.inner.as_mut().poll_read(cx, &mut read_buf))?;
            let n = read_buf.filled().len();
            if n == 0 {
                return Poll::Ready(Ok(()));
            }
            *this.compressed_len = n;
            *this.bytes_compressed_in += n as u64;
        }
    }
}

impl<S: AsyncWrite> AsyncWrite for DecompressStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut this = self.project();

        loop {
            ready!(poll_drain_buf(
                this.inner.as_mut(),
                cx,
                this.write_buf,
                this.write_drain,
            ))?;

            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }

            let before_in = this.compressor.total_in();
            let before_out = this.compressor.total_out();

            this.compressor
                .compress(buf, this.write_buf, flate2::FlushCompress::None)
                .map_err(io::Error::other)?;

            let consumed = counter_delta_to_usize(before_in, this.compressor.total_in());
            let produced = counter_delta_to_usize(before_out, this.compressor.total_out());

            if produced > 0 {
                *this.write_drain = DrainState::Draining {
                    pos: 0,
                    len: produced,
                };
            }

            if consumed > 0 {
                if produced > 0
                    && let Poll::Ready(Err(err)) =
                        poll_drain_buf(this.inner.as_mut(), cx, this.write_buf, this.write_drain)
                {
                    return Poll::Ready(Err(err));
                }
                return Poll::Ready(Ok(consumed));
            }

            if produced == 0 {
                return Poll::Ready(Err(io::Error::other(
                    "deflate compressor stalled with zero input consumed and zero output produced",
                )));
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut this = self.project();
        ready!(poll_drain_buf(
            this.inner.as_mut(),
            cx,
            this.write_buf,
            this.write_drain
        ))?;
        ready!(poll_compress_drain(
            this.compressor,
            this.inner.as_mut(),
            cx,
            this.flush_buf,
            this.flush_drain,
            flate2::FlushCompress::Sync,
        ))?;
        this.inner.poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut this = self.project();
        ready!(poll_drain_buf(
            this.inner.as_mut(),
            cx,
            this.write_buf,
            this.write_drain
        ))?;
        ready!(poll_compress_drain(
            this.compressor,
            this.inner.as_mut(),
            cx,
            this.flush_buf,
            this.flush_drain,
            flate2::FlushCompress::Finish,
        ))?;
        this.inner.poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn deflate_compress(data: &[u8]) -> Vec<u8> {
        use flate2::write::DeflateEncoder;
        use std::io::Write;
        let mut enc = DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    async fn feed_compressed(
        data: &[u8],
    ) -> (
        tokio::io::DuplexStream,
        DecompressStream<tokio::io::DuplexStream>,
    ) {
        let compressed = deflate_compress(data);
        let (mut tx, rx) = tokio::io::duplex(4096);
        tx.write_all(&compressed).await.unwrap();
        tx.shutdown().await.unwrap();
        (tx, DecompressStream::new(rx))
    }

    #[tokio::test]
    async fn test_roundtrip_read() {
        let original = b"Hello, NNTP world! COMPRESS DEFLATE test data.\r\n";
        let (_tx, mut stream) = feed_compressed(original).await;

        let mut output = Vec::new();
        stream.read_to_end(&mut output).await.unwrap();

        assert_eq!(output, original);
    }

    #[tokio::test]
    async fn test_roundtrip_write_flush() {
        // Write plaintext to DecompressStream, read compressed output, decompress, verify
        use flate2::read::DeflateDecoder;
        use std::io::Read;

        let original = b"GROUP alt.test\r\n";

        let (reader, writer_side) = tokio::io::duplex(4096);
        let mut stream = DecompressStream::new(writer_side);

        stream.write_all(original).await.unwrap();
        stream.flush().await.unwrap();
        stream.shutdown().await.unwrap();

        drop(stream);

        // Read all compressed output from the other end
        let mut compressed_output = Vec::new();
        let mut reader = reader;
        reader.read_to_end(&mut compressed_output).await.unwrap();

        // Decompress and verify
        let mut decoder = DeflateDecoder::new(&compressed_output[..]);
        let mut decompressed = Vec::new();
        decoder.read_to_end(&mut decompressed).unwrap();

        assert_eq!(decompressed, original);
    }

    #[tokio::test]
    async fn test_large_data_roundtrip() {
        // 1MB of data
        let mut original = Vec::with_capacity(1024 * 1024);
        for i in 0..1024 * 64 {
            original.extend_from_slice(
                format!("Line {i}: Some NNTP article content here\r\n").as_bytes(),
            );
        }

        let compressed = deflate_compress(&original);

        let (mut writer, reader) = tokio::io::duplex(16384);

        tokio::spawn(async move {
            writer.write_all(&compressed).await.unwrap();
            writer.shutdown().await.unwrap();
        });

        let mut stream = DecompressStream::new(reader);
        let mut output = Vec::new();
        stream.read_to_end(&mut output).await.unwrap();

        assert_eq!(output.len(), original.len());
        assert_eq!(output, original);
    }

    #[test]
    fn test_debug_impl() {
        let stream = DecompressStream::new(std::io::Cursor::new(Vec::<u8>::new()));
        let debug_str = format!("{stream:?}");
        assert!(debug_str.contains("DecompressStream"));
        assert!(debug_str.contains("compressed_pos"));
        assert!(debug_str.contains("bytes_compressed_in"));
    }

    #[tokio::test]
    async fn poll_write_incompressible_data_across_bounded_duplex_matches_input() {
        use flate2::read::DeflateDecoder;
        use std::io::Read;

        // Deterministic PRNG (> 1 MiB) so deflate hits 16 KiB output saturation
        // and emitted-without-consumed states across small duplex backpressure.
        let total_len = 1_536 * 1024;
        let mut original = Vec::with_capacity(total_len);
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        while original.len() < total_len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            original.extend_from_slice(&state.to_le_bytes());
        }
        original.truncate(total_len);

        // Smaller than WRITE_BUF_SIZE so inner poll_write returns Pending mid-drain.
        let (mut reader, writer_side) = tokio::io::duplex(4096);
        let read_task = tokio::spawn(async move {
            let mut compressed = Vec::new();
            reader.read_to_end(&mut compressed).await.unwrap();
            compressed
        });

        let mut stream = DecompressStream::new(writer_side);
        let mut offset = 0usize;
        let mut chunk_sizes = [37usize, 4096, 17389, 65537, 131072].into_iter().cycle();
        while offset < original.len() {
            let step = chunk_sizes.next().unwrap().min(original.len() - offset);
            stream
                .write_all(&original[offset..offset + step])
                .await
                .unwrap();
            offset += step;
        }
        stream.flush().await.unwrap();
        stream.shutdown().await.unwrap();
        drop(stream);

        let compressed = read_task.await.unwrap();
        let mut decoder = DeflateDecoder::new(&compressed[..]);
        let mut inflated = Vec::with_capacity(original.len());
        decoder.read_to_end(&mut inflated).unwrap();
        assert_eq!(inflated.len(), original.len());
        assert_eq!(inflated, original);
    }

    #[tokio::test]
    async fn poll_write_reports_error_instead_of_fabricating_one_on_stalled_compressor() {
        use std::future::poll_fn;

        let (_reader, writer_side) = tokio::io::duplex(16384);
        let mut stream = DecompressStream::new(writer_side);
        // Shutdown finishes the raw deflate stream so subsequent compress() emits
        // StreamEnd with 0 input consumed and 0 output produced on non-empty input.
        stream.shutdown().await.unwrap();

        let err = poll_fn(|cx| Pin::new(&mut stream).poll_write(cx, b"unconsumed"))
            .await
            .expect_err("zero consumed and zero produced on non-empty write must fail");
        assert_eq!(err.kind(), io::ErrorKind::Other);

        let zero = poll_fn(|cx| Pin::new(&mut stream).poll_write(cx, b""))
            .await
            .expect("empty write after drain still returns Ok(0)");
        assert_eq!(zero, 0);
    }

    mod properties {
        use super::*;
        use flate2::read::DeflateDecoder;
        use proptest::prelude::*;
        use std::future::poll_fn;
        use std::io::Read;

        struct BackpressureWriter {
            written: Vec<u8>,
            schedule: Vec<(u8, usize)>,
            step_idx: usize,
            pending_writes: u8,
            pending_flushes: u8,
            pending_shutdowns: u8,
        }

        impl BackpressureWriter {
            fn new(schedule: Vec<(u8, usize)>, pending_flushes: u8, pending_shutdowns: u8) -> Self {
                let pending_writes = schedule
                    .first()
                    .map_or(0, |(pending_before, _)| *pending_before);
                Self {
                    written: Vec::new(),
                    schedule,
                    step_idx: 0,
                    pending_writes,
                    pending_flushes,
                    pending_shutdowns,
                }
            }
        }

        impl AsyncWrite for BackpressureWriter {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.pending_writes > 0 {
                    self.pending_writes -= 1;
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                if buf.is_empty() {
                    return Poll::Ready(Ok(0));
                }

                let idx = self.step_idx % self.schedule.len();
                let max_bytes = self.schedule[idx].1.max(1);
                self.step_idx += 1;
                let next_idx = self.step_idx % self.schedule.len();
                self.pending_writes = self.schedule[next_idx].0;

                let n = buf.len().min(max_bytes);
                self.written.extend_from_slice(&buf[..n]);
                Poll::Ready(Ok(n))
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                if self.pending_flushes > 0 {
                    self.pending_flushes -= 1;
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(()))
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                if self.pending_shutdowns > 0 {
                    self.pending_shutdowns -= 1;
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                Poll::Ready(Ok(()))
            }
        }

        fn prng_bytes(seed: u64, len: usize) -> Vec<u8> {
            let mut out = Vec::with_capacity(len);
            let mut state = seed | 1;
            while out.len() < len {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                out.extend_from_slice(&state.to_le_bytes());
            }
            out.truncate(len);
            out
        }

        fn drive_stream_roundtrip(
            original: &[u8],
            chunk_sizes: &[usize],
            schedule: Vec<(u8, usize)>,
            pending_flushes: u8,
            pending_shutdowns: u8,
            do_flush: bool,
            level: u32,
        ) -> Result<(), TestCaseError> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            rt.block_on(async {
                let inner = BackpressureWriter::new(schedule, pending_flushes, pending_shutdowns);
                let mut stream = DecompressStream::with_level(inner, level);

                let mut offset = 0usize;
                let mut chunk_idx = 0usize;
                while offset < original.len() {
                    let step = chunk_sizes[chunk_idx % chunk_sizes.len()].max(1);
                    let end = (offset + step).min(original.len());
                    chunk_idx += 1;

                    let mut chunk_offset = offset;
                    while chunk_offset < end {
                        let before_in = stream.compressor.total_in();
                        let remaining = &original[chunk_offset..end];
                        let poll_res = poll_fn(|cx| {
                            Poll::Ready(Pin::new(&mut stream).poll_write(cx, remaining))
                        })
                        .await;

                        match poll_res {
                            Poll::Pending => {
                                prop_assert_eq!(
                                    stream.compressor.total_in(),
                                    before_in,
                                    "Pending poll_write must not advance compressor total_in"
                                );
                            }
                            Poll::Ready(Ok(n)) => {
                                prop_assert!(n > 0, "non-empty poll_write must not return Ok(0)");
                                prop_assert!(
                                    n <= remaining.len(),
                                    "poll_write consumed {n} > remaining {}",
                                    remaining.len()
                                );
                                let actual_consumed = stream.compressor.total_in() - before_in;
                                prop_assert_eq!(
                                    n as u64,
                                    actual_consumed,
                                    "poll_write return count must equal compressor bytes consumed"
                                );
                                chunk_offset += n;
                            }
                            Poll::Ready(Err(err)) => {
                                return Err(TestCaseError::fail(format!(
                                    "poll_write failed unexpectedly: {err}"
                                )));
                            }
                        }
                    }

                    offset = end;
                }

                prop_assert_eq!(
                    stream.compressor.total_in(),
                    original.len() as u64,
                    "total consumed bytes must equal input length"
                );

                if do_flush {
                    stream.flush().await.map_err(|err| {
                        TestCaseError::fail(format!("flush failed unexpectedly: {err}"))
                    })?;
                }
                stream.shutdown().await.map_err(|err| {
                    TestCaseError::fail(format!("shutdown failed unexpectedly: {err}"))
                })?;

                let compressed = &stream.get_ref().written;
                let mut decoder = DeflateDecoder::new(&compressed[..]);
                let mut inflated = Vec::with_capacity(original.len());
                decoder
                    .read_to_end(&mut inflated)
                    .map_err(|err| TestCaseError::fail(format!("inflate failed: {err}")))?;
                prop_assert_eq!(inflated.len(), original.len());
                prop_assert_eq!(inflated, original);

                Ok(())
            })
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn poll_write_roundtrips_arbitrary_payloads_under_backpressure(
                payload in prop::collection::vec(any::<u8>(), 0..32768),
                chunk_sizes in prop::collection::vec(1usize..=8192, 1..32),
                schedule in prop::collection::vec((0u8..=3, 1usize..=4096), 1..32),
                pending_flushes in 0u8..=3,
                pending_shutdowns in 0u8..=3,
                do_flush in any::<bool>(),
                level in prop::sample::select(vec![0u32, 1, 6, 9]),
            ) {
                drive_stream_roundtrip(
                    &payload,
                    &chunk_sizes,
                    schedule,
                    pending_flushes,
                    pending_shutdowns,
                    do_flush,
                    level,
                )?;
            }

            #[test]
            fn poll_write_roundtrips_large_incompressible_payloads_under_backpressure(
                seed in any::<u64>(),
                len in 1_048_576usize..=1_300_000usize,
                chunk_sizes in prop::collection::vec(1usize..=131_072, 1..32),
                schedule in prop::collection::vec((0u8..=2, 1usize..=8192), 1..32),
                pending_flushes in 0u8..=2,
                pending_shutdowns in 0u8..=2,
                do_flush in any::<bool>(),
            ) {
                let payload = prng_bytes(seed, len);
                drive_stream_roundtrip(
                    &payload,
                    &chunk_sizes,
                    schedule,
                    pending_flushes,
                    pending_shutdowns,
                    do_flush,
                    1,
                )?;
            }
        }

        #[tokio::test]
        async fn has_pending_output_distinguishes_flush_padding_from_buffered_data() {
            let mut encoder = flate2::Compress::new(flate2::Compression::fast(), false);
            let mut compressed = vec![0u8; 256];
            let first = b"223 0 <a@b>\r\n";
            encoder
                .compress(first, &mut compressed, flate2::FlushCompress::Sync)
                .unwrap();
            let first_len = usize::try_from(encoder.total_out()).unwrap();

            // Pure sync-flush padding with no trailing application bytes stays clean.
            let mut clean = DecompressStream::new(tokio::io::empty());
            clean.compressed_buf[..first_len].copy_from_slice(&compressed[..first_len]);
            clean.compressed_len = first_len;
            let mut out = vec![0u8; first.len()];
            clean.read_exact(&mut out).await.unwrap();
            assert_eq!(&out, first);
            // Append an empty sync-flush block to mimic leftover flush bytes.
            let empty_flush = [0x00, 0x00, 0xff, 0xff];
            clean.compressed_buf[..empty_flush.len()].copy_from_slice(&empty_flush);
            clean.compressed_pos = 0;
            clean.compressed_len = empty_flush.len();
            assert!(!clean.has_pending_output());

            // Buffered compressed application data reports pending without losing a byte.
            let second = b"220 0 <c@d>\r\n";
            let before = usize::try_from(encoder.total_out()).unwrap();
            encoder
                .compress(
                    second,
                    &mut compressed[before..],
                    flate2::FlushCompress::Sync,
                )
                .unwrap();
            let total = usize::try_from(encoder.total_out()).unwrap();

            let mut dirty = DecompressStream::new(tokio::io::empty());
            dirty.compressed_buf[..total].copy_from_slice(&compressed[..total]);
            dirty.compressed_len = total;
            let mut first_out = vec![0u8; first.len()];
            dirty.read_exact(&mut first_out).await.unwrap();
            assert_eq!(&first_out, first);
            assert!(dirty.has_pending_output());
            let mut second_out = vec![0u8; second.len()];
            dirty.read_exact(&mut second_out).await.unwrap();
            assert_eq!(&second_out, second);
            assert!(!dirty.has_pending_output());
        }
    }
}
