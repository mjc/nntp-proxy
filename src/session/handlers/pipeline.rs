//! TCP command pipelining for per-command routing
//!
//! Commands received in one TCP buffer are processed as a batch, avoiding socket
//! reads between commands.
//!
//! Single-command batches fall through to the existing sequential path with zero overhead.

use crate::protocol::RequestContext;
use crate::session::ClientSession;
use anyhow::Result;
use futures::FutureExt;
use std::future::Future;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Maximum pipeline depth (number of commands read from client buffer at once)
const MAX_PIPELINE_DEPTH: usize = 32;
const COMMAND_LINE_CAPACITY: usize = crate::protocol::MAX_COMMAND_LINE_OCTETS;

/// A request admitted to a pipelined batch.
///
/// Construction stays with the batch reader so stateful commands cannot enter
/// the concurrent batch executor.
#[derive(Debug)]
pub(super) struct PipelineableRequest(Option<RequestContext>);

impl PipelineableRequest {
    #[expect(
        clippy::result_large_err,
        reason = "the trailing path retains the parsed request without allocating"
    )]
    fn partition(request: RequestContext) -> Result<Self, RequestContext> {
        if request.is_pipelineable() {
            Ok(Self(Some(request)))
        } else {
            Err(request)
        }
    }

    pub(super) fn request(&self) -> &RequestContext {
        self.0.as_ref().expect("pipelineable request was consumed")
    }

    pub(super) async fn with_request_mut<F, Fut, T>(
        &mut self,
        f: F,
    ) -> Result<T, PipelineInvariantError>
    where
        F: FnOnce(RequestContext) -> Fut,
        Fut: Future<Output = (RequestContext, T)>,
    {
        let request = self
            .0
            .take()
            .expect("pipelineable request was already consumed");
        let (request, result) = f(request).await;
        let pipelineable = request.is_pipelineable();
        self.0 = Some(request);
        if pipelineable {
            Ok(result)
        } else {
            Err(PipelineInvariantError)
        }
    }
}

#[derive(Debug)]
pub(super) struct PipelineInvariantError;

#[expect(
    clippy::large_enum_variant,
    reason = "retain inline request storage without per-command allocation"
)]
#[derive(Debug)]
enum CommandLine {
    Eof,
    Oversized { wire_len: usize },
    Invalid,
    Parsed(RequestContext),
}

impl CommandLine {
    const fn eof() -> Self {
        Self::Eof
    }

    const fn oversized(wire_len: usize) -> Self {
        Self::Oversized { wire_len }
    }

    fn parsed(request: Option<RequestContext>) -> Self {
        request.map_or(Self::Invalid, Self::Parsed)
    }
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
/// The session owns one `RequestBatch` and clears it between reads so the
/// pipelineable request vector keeps its heap capacity across batches without
/// moving large inline arrays by value.
#[derive(Debug)]
pub(super) struct RequestBatch {
    contexts: Vec<PipelineableRequest>,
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
            first_rejection: None,
            trailing: BatchTail::None,
        }
    }

    /// Clear batch state while retaining the underlying vector allocation.
    pub(super) fn clear(&mut self) {
        self.contexts.clear();
        self.first_rejection = None;
        self.trailing = BatchTail::None;
    }

    fn set_first_oversized(&mut self, wire_len: usize) {
        debug_assert!(self.contexts.is_empty());
        self.first_rejection = Some(RequestRejection::Oversized { wire_len });
    }

    fn set_first_invalid(&mut self) {
        debug_assert!(self.contexts.is_empty());
        self.first_rejection = Some(RequestRejection::Invalid);
    }

    fn push_context(&mut self, request: PipelineableRequest) {
        debug_assert!(self.first_rejection.is_none());
        self.contexts.push(request);
    }

    fn set_trailing_context(&mut self, context: RequestContext) {
        debug_assert!(self.first_rejection.is_none());
        self.trailing = BatchTail::Context(context);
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
        self.contexts.is_empty()
            && self.first_rejection.is_none()
            && matches!(self.trailing, BatchTail::None)
    }

    /// Get a pipelineable request by index.
    pub(super) fn context(&self, i: usize) -> &PipelineableRequest {
        &self.contexts[i]
    }
    /// Mutably access a pipelineable request while preserving its admission invariant.
    pub(super) async fn with_context_mut<F, Fut, T>(
        &mut self,
        i: usize,
        f: F,
    ) -> Result<T, PipelineInvariantError>
    where
        F: FnOnce(RequestContext) -> Fut,
        Fut: Future<Output = (RequestContext, T)>,
    {
        self.contexts[i].with_request_mut(f).await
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
        self.contexts.len()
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
    async fn read_command_line<R>(
        reader: &mut tokio::io::BufReader<R>,
        line_buf: &mut [u8; COMMAND_LINE_CAPACITY],
    ) -> std::io::Result<CommandLine>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(CommandLine::eof());
        }
        if let Some(pos) = memchr::memchr(b'\n', available) {
            let wire_len = pos + 1;
            if wire_len > crate::protocol::MAX_COMMAND_LINE_OCTETS {
                reader.consume(wire_len);
                return Ok(CommandLine::oversized(wire_len));
            }
            let request = RequestContext::parse(&available[..wire_len]);
            reader.consume(wire_len);
            return Ok(CommandLine::parsed(request));
        }

        let mut len = 0usize;
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(if len == 0 {
                    CommandLine::eof()
                } else {
                    CommandLine::parsed(RequestContext::parse(&line_buf[..len]))
                });
            }

            let newline = memchr::memchr(b'\n', available);
            let take = newline.map_or(available.len(), |pos| pos + 1);
            if len + take > crate::protocol::MAX_COMMAND_LINE_OCTETS {
                reader.consume(take);
                if newline.is_some() {
                    return Ok(CommandLine::oversized(len + take));
                }
                return Self::drain_oversized_command_line(reader, len + take).await;
            }

            line_buf[len..len + take].copy_from_slice(&available[..take]);
            reader.consume(take);
            len += take;

            if newline.is_some() {
                return Ok(CommandLine::parsed(RequestContext::parse(&line_buf[..len])));
            }
        }
    }

    async fn drain_oversized_command_line<R>(
        reader: &mut tokio::io::BufReader<R>,
        mut wire_len: usize,
    ) -> std::io::Result<CommandLine>
    where
        R: tokio::io::AsyncRead + Unpin,
    {
        loop {
            let available = reader.fill_buf().await?;
            if available.is_empty() {
                return Ok(CommandLine::oversized(wire_len));
            }

            let newline = memchr::memchr(b'\n', available);
            let take = newline.map_or(available.len(), |pos| pos + 1);
            reader.consume(take);
            wire_len += take;

            if newline.is_some() {
                return Ok(CommandLine::oversized(wire_len));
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
        let line = Self::read_command_line(reader, line_buf).await?;
        let request = match line {
            CommandLine::Eof => return Ok(()),
            CommandLine::Invalid => {
                batch.set_first_invalid();
                return Ok(());
            }
            CommandLine::Oversized { wire_len } => {
                batch.set_first_oversized(wire_len);
                return Ok(());
            }
            CommandLine::Parsed(request) => request,
        };
        match PipelineableRequest::partition(request) {
            Ok(request) => batch.push_context(request),
            Err(request) => {
                batch.set_trailing_context(request);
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

            let line = Self::read_command_line(reader, line_buf).await?;
            match line {
                CommandLine::Eof => break,
                CommandLine::Oversized { wire_len } => {
                    batch.set_trailing_oversized(wire_len);
                    return Ok(());
                }
                CommandLine::Invalid => {
                    batch.set_trailing_invalid();
                    return Ok(());
                }
                CommandLine::Parsed(request) => match PipelineableRequest::partition(request) {
                    Ok(request) => batch.push_context(request),
                    Err(request) => {
                        batch.set_trailing_context(request);
                        return Ok(());
                    }
                },
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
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
}
