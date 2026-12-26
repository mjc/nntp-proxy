//! TCP command pipelining for per-command routing
//!
//! Commands received in one TCP buffer are processed as a batch, avoiding socket
//! reads between commands.
//!
//! Single-command batches fall through to the existing sequential path with zero overhead.

use crate::protocol::{RequestContext, RequestLine};
use crate::session::ClientSession;
use anyhow::Result;
use futures::FutureExt;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Maximum pipeline depth (number of commands read from client buffer at once)
const MAX_PIPELINE_DEPTH: usize = 32;
const COMMAND_LINE_CAPACITY: usize = crate::protocol::MAX_COMMAND_LINE_OCTETS;

/// A request admitted to a pipelined batch.
///
/// Construction stays with the batch reader so stateful commands cannot enter
/// the concurrent batch executor.
#[derive(Debug)]
pub(super) struct PipelineableRequest(RequestContext);

impl PipelineableRequest {
    #[cfg(test)]
    #[expect(
        clippy::result_large_err,
        reason = "the trailing path retains the parsed request without allocating"
    )]
    fn partition(request: RequestContext) -> Result<Self, RequestContext> {
        if request.is_pipelineable() {
            Ok(Self(request))
        } else {
            Err(request)
        }
    }

    pub(super) const fn request(&self) -> &RequestContext {
        &self.0
    }

    pub(super) const fn request_mut(&mut self) -> &mut RequestContext {
        &mut self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadLineOutcome {
    Eof,
    Pipelineable,
    Trailing,
    Invalid,
    Oversized { wire_len: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestRejection {
    Oversized { wire_len: usize },
    Invalid,
}

#[expect(
    clippy::large_enum_variant,
    reason = "retain inline trailing request storage"
)]
#[derive(Debug)]
enum BatchTail {
    None,
    Context(RequestContext),
    Rejection(RequestRejection),
}

/// Reusable batch of requests read from the client's TCP buffer.
///
/// The session owns one `RequestBatch` and resets only `len` between reads so
/// allocated `PipelineableRequest` slots (and any spilled argument buffers) are
/// reused in place across batches without constructing or moving large contexts.
#[derive(Debug)]
pub(super) struct RequestBatch {
    contexts: Vec<PipelineableRequest>,
    len: usize,
    first_rejection: Option<RequestRejection>,
    trailing: BatchTail,
}

impl Default for RequestBatch {
    fn default() -> Self {
        Self::new()
    }
}

impl RequestBatch {
    /// Allocate a reusable batch buffer sized for a full pipeline burst.
    pub(super) fn new() -> Self {
        Self {
            contexts: Vec::with_capacity(MAX_PIPELINE_DEPTH),
            len: 0,
            first_rejection: None,
            trailing: BatchTail::None,
        }
    }

    /// Reset active batch state while retaining allocated `PipelineableRequest` slots.
    pub(super) fn clear(&mut self) {
        self.len = 0;
        self.first_rejection = None;
        self.trailing = BatchTail::None;
    }

    fn set_first_oversized(&mut self, wire_len: usize) {
        debug_assert_eq!(self.len, 0);
        self.first_rejection = Some(RequestRejection::Oversized { wire_len });
    }

    fn set_first_invalid(&mut self) {
        debug_assert_eq!(self.len, 0);
        self.first_rejection = Some(RequestRejection::Invalid);
    }

    fn push_raw_line(&mut self, line: &[u8]) -> ReadLineOutcome {
        if line.len() > COMMAND_LINE_CAPACITY {
            return ReadLineOutcome::Oversized {
                wire_len: line.len(),
            };
        }

        let parsed = RequestLine::parse_wire(line);
        if parsed.verb().is_empty() {
            return ReadLineOutcome::Invalid;
        }

        debug_assert!(self.first_rejection.is_none());
        if parsed.is_pipelineable() {
            if self.len < self.contexts.len() {
                self.contexts[self.len].0.reset_from_parsed_line(parsed);
            } else {
                self.contexts
                    .push(PipelineableRequest(RequestContext::from_request_line(
                        parsed,
                    )));
            }
            self.len += 1;
            ReadLineOutcome::Pipelineable
        } else {
            self.trailing = BatchTail::Context(RequestContext::from_request_line(parsed));
            ReadLineOutcome::Trailing
        }
    }

    fn set_trailing_oversized(&mut self, wire_len: usize) {
        debug_assert!(self.first_rejection.is_none());
        self.trailing = BatchTail::Rejection(RequestRejection::Oversized { wire_len });
    }

    fn set_trailing_invalid(&mut self) {
        debug_assert!(self.first_rejection.is_none());
        self.trailing = BatchTail::Rejection(RequestRejection::Invalid);
    }

    /// Whether this batch is empty (client disconnected)
    pub(super) fn is_empty(&self) -> bool {
        self.len == 0 && self.first_rejection.is_none() && matches!(self.trailing, BatchTail::None)
    }

    /// Get a pipelineable request by index.
    pub(super) fn context(&self, i: usize) -> &PipelineableRequest {
        assert!(
            i < self.len,
            "request index {i} out of bounds for batch len {}",
            self.len
        );
        &self.contexts[i]
    }

    /// Mutably access a pipelineable request in-place.
    pub(super) fn request_mut(&mut self, i: usize) -> &mut RequestContext {
        assert!(
            i < self.len,
            "request index {i} out of bounds for batch len {}",
            self.len
        );
        self.contexts[i].request_mut()
    }

    #[cfg(test)]
    pub(super) fn push_for_test(&mut self, request: RequestContext) {
        let wrapped =
            PipelineableRequest::partition(request).expect("test request must be pipelineable");
        if self.len < self.contexts.len() {
            self.contexts[self.len] = wrapped;
        } else {
            self.contexts.push(wrapped);
        }
        self.len += 1;
    }
    /// Get the trailing typed context if present.
    #[cfg(test)]
    pub(super) fn trailing_context(&self) -> Option<&RequestContext> {
        match &self.trailing {
            BatchTail::Context(context) => Some(context),
            BatchTail::None | BatchTail::Rejection(_) => None,
        }
    }

    /// Take the trailing non-pipelineable request for single-command handling.
    pub(super) fn take_trailing_context(&mut self) -> Option<RequestContext> {
        let trailing = std::mem::replace(&mut self.trailing, BatchTail::None);
        match trailing {
            BatchTail::Context(context) => Some(context),
            BatchTail::None | BatchTail::Rejection(_) => None,
        }
    }

    /// Number of pipelineable commands
    pub(super) fn len(&self) -> usize {
        self.len
    }

    /// Whether the trailing command exceeded the 512-byte RFC 3977 limit
    pub const fn is_trailing_oversized(&self) -> bool {
        matches!(
            self.trailing,
            BatchTail::Rejection(RequestRejection::Oversized { .. })
        )
    }

    /// Whether the trailing command was syntactically invalid.
    pub const fn is_trailing_invalid(&self) -> bool {
        matches!(
            self.trailing,
            BatchTail::Rejection(RequestRejection::Invalid)
        )
    }

    /// Wire length for the trailing oversized command, if any.
    pub const fn trailing_wire_len(&self) -> usize {
        match self.trailing {
            BatchTail::Rejection(RequestRejection::Oversized { wire_len }) => wire_len,
            BatchTail::None
            | BatchTail::Context(_)
            | BatchTail::Rejection(RequestRejection::Invalid) => 0,
        }
    }

    /// Whether the *first* command (blocking read) exceeded the 512-byte limit.
    /// When true, the batch is otherwise empty — caller should send 501 and continue.
    pub const fn is_first_oversized(&self) -> bool {
        matches!(
            self.first_rejection,
            Some(RequestRejection::Oversized { .. })
        )
    }

    /// Whether the first command was syntactically invalid.
    pub const fn is_first_invalid(&self) -> bool {
        matches!(self.first_rejection, Some(RequestRejection::Invalid))
    }
}

impl ClientSession {
    async fn read_command_line_into_batch<R>(
        reader: &mut tokio::io::BufReader<R>,
        line_buf: &mut [u8; COMMAND_LINE_CAPACITY],
        batch: &mut RequestBatch,
    ) -> std::io::Result<ReadLineOutcome>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(ReadLineOutcome::Eof);
        }
        if let Some(pos) = memchr::memchr(b'\n', available) {
            let wire_len = pos + 1;
            if wire_len > crate::protocol::MAX_COMMAND_LINE_OCTETS {
                reader.consume(wire_len);
                return Ok(ReadLineOutcome::Oversized { wire_len });
            }
            let outcome = batch.push_raw_line(&available[..wire_len]);
            reader.consume(wire_len);
            return Ok(outcome);
        }

        let mut len = 0usize;
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                // RFC 3977 §3.1: discard incomplete unterminated commands at EOF.
                return Ok(ReadLineOutcome::Eof);
            }

            let newline = memchr::memchr(b'\n', available);
            let take = newline.map_or(available.len(), |pos| pos + 1);
            if len + take > crate::protocol::MAX_COMMAND_LINE_OCTETS {
                reader.consume(take);
                if newline.is_some() {
                    return Ok(ReadLineOutcome::Oversized {
                        wire_len: len + take,
                    });
                }
                return Self::drain_oversized_command_line(reader, len + take).await;
            }

            line_buf[len..len + take].copy_from_slice(&available[..take]);
            reader.consume(take);
            len += take;

            if newline.is_some() {
                return Ok(batch.push_raw_line(&line_buf[..len]));
            }
        }
    }

    async fn drain_oversized_command_line<R>(
        reader: &mut tokio::io::BufReader<R>,
        mut wire_len: usize,
    ) -> std::io::Result<ReadLineOutcome>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(ReadLineOutcome::Oversized { wire_len });
            }

            let newline = memchr::memchr(b'\n', available);
            let take = newline.map_or(available.len(), |pos| pos + 1);
            reader.consume(take);
            wire_len += take;

            if newline.is_some() {
                return Ok(ReadLineOutcome::Oversized { wire_len });
            }
        }
    }

    pub(super) fn queued_complete_command_line<R>(reader: &tokio::io::BufReader<R>) -> bool
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        memchr::memchr(b'\n', reader.buffer()).is_some()
    }

    pub(super) fn refill_available_client_bytes<R>(
        reader: &mut tokio::io::BufReader<R>,
    ) -> std::io::Result<bool>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        if !reader.buffer().is_empty() {
            return Ok(false);
        }

        std::future::poll_fn(
            |cx| match std::pin::Pin::new(&mut *reader).poll_fill_buf(cx) {
                std::task::Poll::Ready(Ok(buf)) => std::task::Poll::Ready(Ok(!buf.is_empty())),
                std::task::Poll::Ready(Err(error)) => std::task::Poll::Ready(Err(error)),
                std::task::Poll::Pending => std::task::Poll::Pending,
            },
        )
        .now_or_never()
        .unwrap_or(Ok(false))
    }

    /// Read a batch of commands from the client's buffered reader.
    ///
    /// The first command always blocks (waiting for client input). Subsequent
    /// commands are read non-blocking from the `BufReader`'s userspace buffer —
    /// if data is already available, it's consumed; otherwise the batch ends.
    ///
    /// Returns empty batch on client disconnect.
    ///
    pub(super) async fn read_command_batch<R>(
        &self,
        reader: &mut tokio::io::BufReader<R>,
        line_buf: &mut [u8; COMMAND_LINE_CAPACITY],
        batch: &mut RequestBatch,
    ) -> Result<()>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        batch.clear();

        // First command: blocking read (must wait for client)
        match Self::read_command_line_into_batch(reader, line_buf, batch).await? {
            ReadLineOutcome::Eof | ReadLineOutcome::Trailing => return Ok(()),
            ReadLineOutcome::Pipelineable => {}
            ReadLineOutcome::Invalid => {
                batch.set_first_invalid();
                return Ok(());
            }
            ReadLineOutcome::Oversized { wire_len } => {
                batch.set_first_oversized(wire_len);
                return Ok(());
            }
        }

        // Read more commands from the buffer (non-blocking)
        while batch.len() < MAX_PIPELINE_DEPTH {
            if !Self::queued_complete_command_line(reader)
                && !Self::refill_available_client_bytes(reader)?
            {
                break;
            }
            // Only proceed if the buffer has a complete line. If a nonblocking
            // refill found only a partial command, stop the batch so the next
            // outer-loop read can wait for the command to complete.
            if !Self::queued_complete_command_line(reader) {
                break;
            }

            match Self::read_command_line_into_batch(reader, line_buf, batch).await? {
                ReadLineOutcome::Eof => break,
                ReadLineOutcome::Pipelineable => {}
                ReadLineOutcome::Trailing => return Ok(()),
                ReadLineOutcome::Oversized { wire_len } => {
                    batch.set_trailing_oversized(wire_len);
                    return Ok(());
                }
                ReadLineOutcome::Invalid => {
                    batch.set_trailing_invalid();
                    return Ok(());
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn oversized_drain_at_eof_cannot_replay_a_previous_request() {
        use super::{COMMAND_LINE_CAPACITY, PipelineableRequest, ReadLineOutcome, RequestContext};
        let mut batch = RequestBatch::new();
        let group = RequestContext::parse(b"GROUP example\r\n").unwrap();
        assert!(PipelineableRequest::partition(group).is_err());
        batch.push_for_test(RequestContext::parse(b"BODY <old@example>\r\n").unwrap());
        batch.clear();
        let oversized = [b'x'; COMMAND_LINE_CAPACITY + 17];
        assert_eq!(
            batch.push_raw_line(&oversized),
            ReadLineOutcome::Oversized {
                wire_len: oversized.len()
            }
        );
        let mut reader = BufReader::with_capacity(7, oversized.as_slice());
        let session = test_session();
        let mut scratch = command_line_buf();
        session
            .read_command_batch(&mut reader, &mut scratch, &mut batch)
            .await
            .unwrap();
        assert!(batch.is_first_oversized());
        assert_eq!(batch.len(), 0);
        session
            .read_command_batch(&mut reader, &mut scratch, &mut batch)
            .await
            .unwrap();
        assert!(batch.is_empty());
        batch.push_for_test(RequestContext::parse(b"HEAD <new@example>\r\n").unwrap());
        assert_eq!(
            batch.context(0).request().message_id(),
            Some("<new@example>")
        );
    }

    #[tokio::test]
    async fn fragmented_oversize_drains_exactly_one_command() {
        use super::{COMMAND_LINE_CAPACITY, ReadLineOutcome};
        for capacity in [1, 7, 256, 511, 512, 1024] {
            for size in [513, 1025, 2048] {
                let mut commands = vec![b'x'; size - 2];
                commands.extend_from_slice(b"\r\nBODY <next@example>\r\n");
                let mut reader = BufReader::with_capacity(capacity, commands.as_slice());
                let mut scratch = [0; COMMAND_LINE_CAPACITY];
                let mut batch = RequestBatch::new();
                for expected in [
                    ReadLineOutcome::Oversized { wire_len: size },
                    ReadLineOutcome::Pipelineable,
                    ReadLineOutcome::Eof,
                ] {
                    assert_eq!(
                        ClientSession::read_command_line_into_batch(
                            &mut reader,
                            &mut scratch,
                            &mut batch
                        )
                        .await
                        .unwrap(),
                        expected
                    );
                }
            }
        }
    }

    use std::sync::Arc;

    use super::{BatchTail, MAX_PIPELINE_DEPTH, RequestBatch};
    use tokio::io::{AsyncWriteExt, BufReader};

    use crate::auth::AuthHandler;
    use crate::metrics::MetricsCollector;
    use crate::pool::BufferPool;
    use crate::protocol::{RequestKind, RequestRouteClass};
    use crate::session::ClientSession;
    use crate::types::{BufferSize, ClientAddress};

    fn test_session() -> ClientSession {
        let addr: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(8192).unwrap(), 4);
        let auth_handler = Arc::new(AuthHandler::new(None, None).unwrap());
        let metrics = MetricsCollector::new(1);
        ClientSession::builder(
            ClientAddress::from(addr),
            buffer_pool,
            auth_handler,
            metrics,
        )
        .build()
    }

    const fn command_line_buf() -> [u8; super::COMMAND_LINE_CAPACITY] {
        [0; super::COMMAND_LINE_CAPACITY]
    }

    #[tokio::test]
    async fn nonblocking_refill_defers_only_the_incomplete_command() {
        let session = test_session();
        let first = b"BODY <one@example>\r\n";
        let second = b"HEAD <two@example>\r\n";
        for split in 1..=second.len() {
            let mut batch = RequestBatch::new();
            let mut scratch = command_line_buf();
            // A read boundary falls exactly after the first request.
            let (mut tx, rx) = tokio::io::duplex(first.len() + second.len());
            tx.write_all(first).await.unwrap();
            tx.write_all(&second[..split]).await.unwrap();
            let mut fragmented = BufReader::with_capacity(first.len(), rx);
            session
                .read_command_batch(&mut fragmented, &mut scratch, &mut batch)
                .await
                .unwrap();
            let complete = split == second.len();
            assert_eq!(batch.len(), if complete { 2 } else { 1 });
            assert_eq!(
                batch.context(0).request().message_id(),
                Some("<one@example>")
            );
            if !complete {
                tx.write_all(&second[split..]).await.unwrap();
                session
                    .read_command_batch(&mut fragmented, &mut scratch, &mut batch)
                    .await
                    .unwrap();
                assert_eq!(batch.len(), 1);
            }
            assert_eq!(
                batch.context(usize::from(complete)).request().message_id(),
                Some("<two@example>")
            );
        }
    }

    #[tokio::test]
    async fn read_command_batch_preserves_non_utf8_trailing_command_bytes() {
        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(b"ARTICLE <a@b>\r\nXFOO \xff\r\n")
            .await
            .unwrap();
        drop(client);

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();

        assert_eq!(batch.len(), 1);
        assert_eq!(batch.context(0).request().kind(), RequestKind::Article);
        let trailing = batch
            .trailing_context()
            .expect("non-pipelineable command trails the ARTICLE batch");
        assert_eq!(trailing.kind(), RequestKind::Unknown);
        assert_eq!(trailing.args(), b"\xff");
        assert_eq!(trailing.route_class(), RequestRouteClass::Stateful);
    }

    #[tokio::test]
    async fn read_command_batch_rejects_oversized_trailing_before_context_creation() {
        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        let oversized_arg = vec![b'a'; 520];

        client.write_all(b"STAT <a@b>\r\nXOVER ").await.unwrap();
        client.write_all(&oversized_arg).await.unwrap();
        client.write_all(b"\r\n").await.unwrap();
        drop(client);

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();

        assert_eq!(batch.len(), 1);
        assert_eq!(batch.context(0).request().kind(), RequestKind::Stat);
        assert!(batch.is_trailing_oversized());
        assert!(batch.trailing_context().is_none());
        assert!(batch.trailing_wire_len() > 512);
    }

    #[tokio::test]
    async fn read_command_batch_rejects_empty_first_line_before_context_creation() {
        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        client.write_all(b"\r\n").await.unwrap();
        drop(client);

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();

        assert!(batch.is_first_invalid());
        assert_eq!(batch.len(), 0);
        assert!(batch.trailing_context().is_none());
    }

    #[tokio::test]
    async fn read_command_batch_rejects_empty_trailing_line_before_context_creation() {
        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        client.write_all(b"STAT <a@b>\r\n\r\n").await.unwrap();
        drop(client);

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();

        assert_eq!(batch.len(), 1);
        assert_eq!(batch.context(0).request().kind(), RequestKind::Stat);
        assert!(batch.is_trailing_invalid());
        assert!(batch.trailing_context().is_none());
    }

    #[tokio::test]
    async fn read_command_batch_ignores_unterminated_command_on_eof() {
        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        client.write_all(b"STAT <a@b>").await.unwrap();
        drop(client);

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();

        assert!(batch.is_empty());
        assert_eq!(batch.len(), 0);
        assert!(batch.trailing_context().is_none());
    }

    #[tokio::test]
    async fn read_command_batch_rejects_bare_lf_embedded_cr_and_nul() {
        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(b"DATE\nDATE\rFOO\r\nDATE\0\r\nSTAT <a@b>\r\n")
            .await
            .unwrap();
        drop(client);

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();

        for expected in ["bare LF", "embedded CR", "embedded NUL"] {
            session
                .read_command_batch(&mut reader, &mut command_buf, &mut batch)
                .await
                .unwrap();
            assert!(
                batch.is_first_invalid(),
                "expected invalid batch for {expected}"
            );
            assert_eq!(batch.len(), 0);
        }

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.context(0).request().kind(), RequestKind::Stat);
        assert_eq!(batch.context(0).request().args(), b"<a@b>");
    }

    #[tokio::test]
    async fn read_command_batch_preserves_trailing_group_after_four_body_commands() {
        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(
                concat!(
                    "BODY <body-1@example>\r\n",
                    "BODY <body-2@example>\r\n",
                    "BODY <body-3@example>\r\n",
                    "BODY <body-4@example>\r\n",
                    "GROUP alt.test\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        drop(client);

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();

        assert_eq!(batch.len(), 4);
        for idx in 0..4 {
            assert_eq!(batch.context(idx).request().kind(), RequestKind::Body);
        }
        let trailing = batch
            .trailing_context()
            .expect("GROUP should be preserved as the trailing stateful command");
        assert_eq!(trailing.kind(), RequestKind::Group);
        assert_eq!(trailing.args(), b"alt.test");
        assert_eq!(trailing.route_class(), RequestRouteClass::Stateful);
    }

    #[tokio::test]
    async fn read_command_batch_reads_second_queued_body_burst_after_first_batch() {
        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(
                concat!(
                    "BODY <body-1@example>\r\n",
                    "BODY <body-2@example>\r\n",
                    "BODY <body-3@example>\r\n",
                    "BODY <body-4@example>\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();
        let initial_cap = batch.contexts.capacity();
        let initial_ptr = batch.contexts.as_ptr();

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();
        assert_eq!(batch.len(), 4);
        for idx in 0..4 {
            assert_eq!(batch.context(idx).request().kind(), RequestKind::Body);
            assert_eq!(
                batch.context(idx).request().args(),
                format!("<body-{}@example>", idx + 1).as_bytes()
            );
        }
        assert!(batch.trailing_context().is_none());

        client
            .write_all(
                concat!(
                    "BODY <body-5@example>\r\n",
                    "BODY <body-6@example>\r\n",
                    "BODY <body-7@example>\r\n",
                    "BODY <body-8@example>\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        drop(client);

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();
        assert_eq!(batch.contexts.capacity(), initial_cap);
        assert_eq!(batch.contexts.as_ptr(), initial_ptr);
        assert_eq!(batch.len(), 4);
        for idx in 0..4 {
            assert_eq!(batch.context(idx).request().kind(), RequestKind::Body);
            assert_eq!(
                batch.context(idx).request().args(),
                format!("<body-{}@example>", idx + 5).as_bytes()
            );
        }
        assert!(batch.trailing_context().is_none());
    }

    #[tokio::test]
    async fn read_command_batch_resumes_partial_second_body_burst_before_trailing_group() {
        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(
                concat!(
                    "BODY <body-1@example>\r\n",
                    "BODY <body-2@example>\r\n",
                    "BODY <body-3@example>\r\n",
                    "BODY <body-4@example>\r\n",
                    "BODY <body-5@examp",
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();
        assert_eq!(batch.len(), 4);
        for idx in 0..4 {
            assert_eq!(batch.context(idx).request().kind(), RequestKind::Body);
            assert_eq!(
                batch.context(idx).request().args(),
                format!("<body-{}@example>", idx + 1).as_bytes()
            );
        }
        assert!(batch.trailing_context().is_none());

        client
            .write_all(b"le>\r\nGROUP alt.test\r\n")
            .await
            .unwrap();
        drop(client);

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.context(0).request().kind(), RequestKind::Body);
        assert_eq!(batch.context(0).request().args(), b"<body-5@example>");

        let trailing = batch
            .trailing_context()
            .expect("GROUP should remain trailing after resuming the partial BODY");
        assert_eq!(trailing.kind(), RequestKind::Group);
        assert_eq!(trailing.args(), b"alt.test");
        assert_eq!(trailing.route_class(), RequestRouteClass::Stateful);
    }

    #[tokio::test]
    async fn read_command_batch_reads_second_queued_article_burst_with_trailing_group() {
        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(
                concat!(
                    "ARTICLE <article-1@example>\r\n",
                    "ARTICLE <article-2@example>\r\n",
                    "ARTICLE <article-3@example>\r\n",
                    "ARTICLE <article-4@example>\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();
        assert_eq!(batch.len(), 4);
        for idx in 0..4 {
            assert_eq!(batch.context(idx).request().kind(), RequestKind::Article);
            assert_eq!(
                batch.context(idx).request().args(),
                format!("<article-{}@example>", idx + 1).as_bytes()
            );
        }
        assert!(batch.trailing_context().is_none());

        client
            .write_all(
                concat!(
                    "ARTICLE <article-5@example>\r\n",
                    "ARTICLE <article-6@example>\r\n",
                    "ARTICLE <article-7@example>\r\n",
                    "ARTICLE <article-8@example>\r\n",
                    "GROUP alt.test\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        drop(client);

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();
        assert_eq!(batch.len(), 4);
        for idx in 0..4 {
            assert_eq!(batch.context(idx).request().kind(), RequestKind::Article);
            assert_eq!(
                batch.context(idx).request().args(),
                format!("<article-{}@example>", idx + 5).as_bytes()
            );
        }
        let trailing = batch
            .trailing_context()
            .expect("GROUP should remain trailing after the second ARTICLE burst");
        assert_eq!(trailing.kind(), RequestKind::Group);
        assert_eq!(trailing.args(), b"alt.test");
        assert_eq!(trailing.route_class(), RequestRouteClass::Stateful);
    }
    #[test]
    fn pipeline_products_keep_compact_reused_batch_storage() {
        let batch_size = std::mem::size_of::<RequestBatch>();
        let tail_size = std::mem::size_of::<BatchTail>();
        assert_eq!(MAX_PIPELINE_DEPTH, 32);
        assert!(
            batch_size <= 384,
            "RequestBatch grew to {batch_size} bytes; pipelineable requests must stay heap-reused"
        );
        assert!(
            tail_size <= 320,
            "BatchTail grew to {tail_size} bytes; keep trailing RequestContext compact"
        );

        let mut batch = RequestBatch::new();
        let initial_cap = batch.contexts.capacity();
        assert!(initial_cap >= MAX_PIPELINE_DEPTH);
        batch.clear();
        assert_eq!(batch.contexts.capacity(), initial_cap);
        assert!(batch.is_empty());
    }

    #[tokio::test]
    async fn reused_request_batch_slots_never_leak_stale_metadata_across_batches() {
        use crate::protocol::{
            RequestCacheAvailability, RequestCacheEntryMetadata, RequestCachePayloadKind,
            RequestCacheStatus, RequestCacheTier, RequestCacheTimestampMillis,
            RequestResponseMetadata, StatusCode,
        };
        use crate::types::BackendId;

        let session = test_session();
        let (mut client, server) = tokio::io::duplex(4096);
        client
            .write_all(
                concat!(
                    "ARTICLE <first-0@example>\r\n",
                    "BODY <first-1@example>\r\n",
                    "HEAD <first-2@example>\r\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        let mut reader = BufReader::new(server);
        let mut command_buf = command_line_buf();
        let mut batch = RequestBatch::new();

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();
        assert_eq!(batch.len(), 3);
        let ptr_after_first = batch.contexts.as_ptr();
        let cap_after_first = batch.contexts.capacity();

        for idx in 0..3 {
            let req = batch.request_mut(idx);
            req.record_cache_status(RequestCacheStatus::PartialHit);
            req.record_cache_entry_metadata(RequestCacheEntryMetadata::new(
                StatusCode::try_new(220).unwrap(),
                RequestCacheAvailability::from_bits(1, 0),
                RequestCacheTier::new(2),
                RequestCacheTimestampMillis::new(999),
                RequestCachePayloadKind::Article,
            ));
            req.record_backend_response(
                BackendId::from_index(0),
                RequestResponseMetadata::new(StatusCode::try_new(220).unwrap(), 64usize.into()),
            );
        }

        client
            .write_all(b"STAT <second-0@example>\r\nGROUP alt.test\r\n")
            .await
            .unwrap();
        drop(client);

        session
            .read_command_batch(&mut reader, &mut command_buf, &mut batch)
            .await
            .unwrap();

        assert_eq!(batch.contexts.as_ptr(), ptr_after_first);
        assert_eq!(batch.contexts.capacity(), cap_after_first);
        assert_eq!(batch.contexts.len(), 3);
        assert_eq!(batch.len(), 1);

        let reused = batch.context(0).request();
        assert_eq!(reused.kind(), RequestKind::Stat);
        assert_eq!(reused.verb(), b"STAT");
        assert_eq!(reused.args(), b"<second-0@example>");
        assert_eq!(reused.message_id(), Some("<second-0@example>"));
        assert_eq!(
            reused.message_id_value().as_ref().map(|m| m.as_str()),
            Some("<second-0@example>")
        );
        assert_eq!(reused.cache_status(), None);
        assert_eq!(reused.cache_entry_metadata(), None);
        assert_eq!(reused.response_metadata(), None);

        let trailing = batch.trailing_context().expect("trailing GROUP present");
        assert_eq!(trailing.kind(), RequestKind::Group);
        assert_eq!(trailing.args(), b"alt.test");
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]

        #[test]
        fn prop_read_command_batch_preserves_order_wire_bytes_and_tail_classification(
            cmds in proptest::collection::vec(0u8..9u8, 1..=24),
            chunk_sizes in proptest::collection::vec(1usize..=64usize, 1..=16),
        ) {
            #[derive(Debug, Clone, PartialEq, Eq)]
            enum ExpectedItem {
                Valid(RequestKind, usize),
                Invalid,
                Oversized,
            }

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");

            rt.block_on(async move {
                let session = test_session();
                let mut wire = Vec::new();
                let mut expected = Vec::with_capacity(cmds.len());

                for (idx, tag) in cmds.into_iter().enumerate() {
                    match tag {
                        0 => {
                            let line = format!("ARTICLE <a{idx}@example>\r\n");
                            expected.push(ExpectedItem::Valid(RequestKind::Article, line.len()));
                            wire.extend_from_slice(line.as_bytes());
                        }
                        1 => {
                            let line = format!("BODY <b{idx}@example>\r\n");
                            expected.push(ExpectedItem::Valid(RequestKind::Body, line.len()));
                            wire.extend_from_slice(line.as_bytes());
                        }
                        2 => {
                            let line = format!("HEAD <h{idx}@example>\r\n");
                            expected.push(ExpectedItem::Valid(RequestKind::Head, line.len()));
                            wire.extend_from_slice(line.as_bytes());
                        }
                        3 => {
                            let line = format!("STAT <s{idx}@example>\r\n");
                            expected.push(ExpectedItem::Valid(RequestKind::Stat, line.len()));
                            wire.extend_from_slice(line.as_bytes());
                        }
                        4 => {
                            let line = format!("GROUP alt.test.{idx}\r\n");
                            expected.push(ExpectedItem::Valid(RequestKind::Group, line.len()));
                            wire.extend_from_slice(line.as_bytes());
                        }
                        5 => {
                            let line = b"DATE\r\n";
                            expected.push(ExpectedItem::Valid(RequestKind::Date, line.len()));
                            wire.extend_from_slice(line);
                        }
                        6 => {
                            let line = b"CAPABILITIES\r\n";
                            expected.push(ExpectedItem::Valid(RequestKind::Capabilities, line.len()));
                            wire.extend_from_slice(line);
                        }
                        7 => {
                            let line = b"\r\n";
                            expected.push(ExpectedItem::Invalid);
                            wire.extend_from_slice(line);
                        }
                        _ => {
                            let mut line = b"XOVER ".to_vec();
                            line.extend(std::iter::repeat_n(b'z', 520));
                            line.extend_from_slice(b"\r\n");
                            expected.push(ExpectedItem::Oversized);
                            wire.extend_from_slice(&line);
                        }
                    }
                }

                let (mut client, server) = tokio::io::duplex(4096);
                let writer_task = tokio::spawn(async move {
                    let mut pos = 0usize;
                    let mut cidx = 0usize;
                    while pos < wire.len() {
                        let step = chunk_sizes[cidx % chunk_sizes.len()];
                        cidx += 1;
                        let end = (pos + step).min(wire.len());
                        client.write_all(&wire[pos..end]).await.unwrap();
                        pos = end;
                    }
                    drop(client);
                });

                let mut reader = BufReader::new(server);
                let mut command_buf = command_line_buf();
                let mut batch = RequestBatch::new();
                let mut observed = Vec::new();

                loop {
                    session
                        .read_command_batch(&mut reader, &mut command_buf, &mut batch)
                        .await
                        .unwrap();

                    if batch.is_empty()
                        && batch.trailing_context().is_none()
                        && !batch.is_first_invalid()
                        && !batch.is_first_oversized()
                        && !batch.is_trailing_invalid()
                        && !batch.is_trailing_oversized()
                    {
                        break;
                    }

                    if batch.is_first_invalid() {
                        observed.push(ExpectedItem::Invalid);
                    } else if batch.is_first_oversized() {
                        observed.push(ExpectedItem::Oversized);
                    } else {
                        for idx in 0..batch.len() {
                            let req = batch.context(idx).request();
                            observed.push(ExpectedItem::Valid(
                                req.kind(),
                                req.request_wire_len().get(),
                            ));
                        }
                        if let Some(trailing) = batch.trailing_context() {
                            observed.push(ExpectedItem::Valid(
                                trailing.kind(),
                                trailing.request_wire_len().get(),
                            ));
                        } else if batch.is_trailing_invalid() {
                            observed.push(ExpectedItem::Invalid);
                        } else if batch.is_trailing_oversized() {
                            assert!(batch.trailing_wire_len() > 512);
                            observed.push(ExpectedItem::Oversized);
                        }
                    }
                }

                writer_task.await.unwrap();
                assert_eq!(observed, expected);
            });
        }
    }
}
