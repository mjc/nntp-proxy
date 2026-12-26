//! Standalone NNTP client for fetching and validating article responses.
//!
//! Fetch articles from NNTP servers using shared connection and buffer pools.
//! This API can be used independently of the proxy in applications, indexers,
//! and testing tools.
//!
//! A fetch returns a [`FramedArticle`] with known response boundaries. Consume
//! it with [`FramedArticle::validate`] or [`FramedArticle::validate_with_yenc`]
//! to check article structure and obtain a [`ValidatedArticle`]. Its borrowed
//! [`ArticleView`] can be requested repeatedly without reparsing the response.
//!
//! # Shared pools
//!
//! The caller provides a shared buffer pool. One pool can serve multiple clients:
//!
//! ```no_run
//! use nntp_proxy::client::NntpClient;
//! use nntp_proxy::pool::{BufferPool, DeadpoolConnectionProvider};
//! use nntp_proxy::protocol::{Article, YencValidation};
//! use nntp_proxy::types::{BufferSize, MessageId};
//!
//! # async fn example() -> anyhow::Result<()> {
//! // One buffer pool shared across all clients
//! let buffer_pool = BufferPool::new(BufferSize::try_new(256 * 1024)?, 8);
//!
//! let conn_pool = DeadpoolConnectionProvider::with_tls_auth(
//!     "news.example.com", 563, "user", "pass"
//! )?;
//! let client = NntpClient::new(conn_pool, buffer_pool.clone());
//!
//! # let message_ids: Vec<MessageId<'static>> = vec![];
//! for msg_id in message_ids {
//!     let framed = client.fetch_body(&msg_id).await?;
//!     let validated = framed.validate_with_yenc(YencValidation::Enabled)?;
//!     let article = validated.article();
//!     if let Some(decoded) = article.decode() {
//!         process(&decoded);
//!     }
//!     // Buffer returns to shared pool when dropped
//! }
//! # Ok(())
//! # }
//! # fn process(_: &[u8]) {}
//! ```

use crate::pool::{BufferPool, DeadpoolConnectionProvider, PooledBuffer};
use crate::protocol::{
    ArticleView, RequestContext, StatusCode, YencValidation, article_request, body_request,
    head_request, stat_request,
};
use crate::session::backend::execute_request_exchange;
use anyhow::{Context, Result};

/// Standalone NNTP client for fetching articles.
///
/// Multiple clients can share a caller-provided buffer pool. Each fetch returns
/// a [`FramedArticle`] that owns its pooled allocation and retains the boundaries
/// established by the framer. Consume it with [`FramedArticle::validate`] to
/// check article structure and obtain reusable [`ArticleView`] values.
#[derive(Clone)]
pub struct NntpClient {
    conn_pool: DeadpoolConnectionProvider,
    buffer_pool: BufferPool,
    max_response_bytes: usize,
}

impl NntpClient {
    /// Create a new client with connection and buffer pools.
    ///
    /// Uses [`crate::constants::buffer::STANDALONE_CAPTURE_MAX`] as the default
    /// maximum wire size captured per standalone fetch. Override with
    /// [`Self::with_max_response_bytes`] if callers expect larger or smaller
    /// articles.
    ///
    /// The buffer pool can be shared across multiple clients via `Clone`.
    #[must_use]
    pub const fn new(conn_pool: DeadpoolConnectionProvider, buffer_pool: BufferPool) -> Self {
        Self {
            conn_pool,
            buffer_pool,
            max_response_bytes: crate::constants::buffer::STANDALONE_CAPTURE_MAX,
        }
    }

    /// Override the maximum wire response size (in bytes) accepted by
    /// standalone multiline fetches before aborting and retiring the backend
    /// connection.
    #[must_use]
    pub const fn with_max_response_bytes(mut self, max_bytes: usize) -> Self {
        self.max_response_bytes = max_bytes;
        self
    }

    /// Return the configured maximum wire response size (in bytes) for
    /// standalone fetches.
    #[must_use]
    pub const fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    /// Fetch an article body (`BODY` command).
    ///
    /// The returned [`FramedArticle`] contains the status line and body bytes.
    /// The framer consumes the multiline terminator. Validate the body and
    /// decode yEnc separately if needed.
    ///
    /// # Arguments
    /// * `message_id` - Message-ID including angle brackets, e.g. `<abc@example.com>`
    ///
    /// # Errors
    /// Returns any connection, write, or backend-response error encountered while
    /// fetching the BODY response.
    #[inline]
    pub fn fetch_body(
        &self,
        message_id: &crate::types::MessageId<'_>,
    ) -> impl std::future::Future<Output = Result<FramedArticle>> + '_ {
        self.fetch_response(body_request(message_id))
    }

    /// Fetch article headers (`HEAD` command).
    ///
    /// The returned [`FramedArticle`] contains the status line and header bytes.
    /// The framer consumes the multiline terminator. Validate the headers
    /// separately if needed.
    ///
    /// # Arguments
    /// * `message_id` - Message-ID including angle brackets
    ///
    /// # Errors
    /// Returns any connection, write, or backend-response error encountered while
    /// fetching the HEAD response.
    #[inline]
    pub fn fetch_head(
        &self,
        message_id: &crate::types::MessageId<'_>,
    ) -> impl std::future::Future<Output = Result<FramedArticle>> + '_ {
        self.fetch_response(head_request(message_id))
    }

    /// Fetch a complete article (`ARTICLE` command).
    ///
    /// The returned [`FramedArticle`] contains the status line, headers, and body.
    /// The framer consumes the multiline terminator. Validate the article and
    /// decode yEnc separately if needed.
    ///
    /// # Arguments
    /// * `message_id` - Message-ID including angle brackets
    ///
    /// # Errors
    /// Returns any connection, write, or backend-response error encountered while
    /// fetching the ARTICLE response.
    #[inline]
    pub fn fetch_article(
        &self,
        message_id: &crate::types::MessageId<'_>,
    ) -> impl std::future::Future<Output = Result<FramedArticle>> + '_ {
        self.fetch_response(article_request(message_id))
    }

    /// Check whether an article exists using `STAT`.
    ///
    /// # Arguments
    /// * `message_id` - Message-ID including angle brackets
    ///
    /// # Returns
    /// Returns `true` for a `223` response and `false` for `430`.
    /// Other status codes are returned as errors.
    ///
    /// # Errors
    /// Returns any connection or protocol error while issuing `STAT`, including
    /// malformed or unexpected backend status codes.
    pub async fn stat(&self, message_id: &crate::types::MessageId<'_>) -> Result<bool> {
        let request = stat_request(message_id);
        let conn = self
            .conn_pool
            .checkout_connection_guard_for_request(&request)
            .await
            .context("Failed to get connection from pool")?
            .activate();
        let (exchange, _) = execute_request_exchange(
            conn,
            &request,
            &self.buffer_pool,
            crate::types::BackendId::from_index(0),
            Default::default(),
            false,
        )
        .await?;
        let Some(status_code) = exchange.status_code() else {
            exchange.fail_backend();
            anyhow::bail!("Invalid STAT response");
        };

        let result = Self::parse_stat_response(status_code);
        if result.is_ok() {
            exchange.capture_isolated_and_reuse().await?;
        } else {
            Self::finish_rejected_exchange(exchange, status_code).await;
        }
        result
    }

    /// Parse STAT response code into existence check
    #[inline]
    fn parse_stat_response(status_code: crate::protocol::StatusCode) -> Result<bool> {
        match status_code.as_u16() {
            223 => Ok(true),  // Article exists
            430 => Ok(false), // No such article
            code => anyhow::bail!("Unexpected STAT response: {code}"),
        }
    }

    /// Internal: fetch response into `PooledBuffer`
    ///
    /// # Errors
    /// Returns any connection, write, read, or backend-status validation error
    /// encountered while fetching the NNTP response.
    async fn fetch_response(&self, request: RequestContext) -> Result<FramedArticle> {
        let conn = self
            .conn_pool
            .checkout_connection_guard()
            .await
            .context("Failed to get connection from pool")?
            .activate();
        let (exchange, _) = execute_request_exchange(
            conn,
            &request,
            &self.buffer_pool,
            crate::types::BackendId::from_index(0),
            Default::default(),
            false,
        )
        .await?;
        let Some(status_code) = exchange.status_code() else {
            exchange.fail_backend();
            anyhow::bail!("Invalid response from server");
        };

        if !request.has_response_body(status_code) {
            Self::finish_rejected_exchange(exchange, status_code).await;
            return match status_code.as_u16() {
                430 => Err(anyhow::anyhow!("Article not found (430)")),
                code if code >= 400 => Err(anyhow::anyhow!("Server error: {code}")),
                code => Err(anyhow::anyhow!(
                    "Unexpected {:?} response status: {code}",
                    request.kind()
                )),
            };
        }

        let captured = exchange
            .capture_isolated_and_reuse_with_limit(self.max_response_bytes)
            .await?;
        Ok(FramedArticle::from_framed(captured))
    }

    async fn finish_rejected_exchange(
        exchange: crate::session::backend::BackendResponseExchange<'_>,
        status_code: crate::protocol::StatusCode,
    ) {
        if status_code.is_session_fatal() || status_code.is_continuation() {
            exchange.fail_backend();
            return;
        }
        if let Ok(mut observed) = exchange.observe_and_reuse().await {
            if observed.conn.has_pending_bytes() || observed.conn.has_tls_buffered_plaintext() {
                observed.conn.fail_client();
            } else {
                observed.conn.complete_success();
            }
        }
    }
}

/// An article-family response whose wire boundary has already been established.
///
/// The owner is the pooled allocation returned by the framing operation. The
/// multiline terminator is not part of the stored bytes, while the status line
/// and payload bytes are retained exactly as received. Framing and semantic
/// article validity are separate guarantees.
#[derive(Debug)]
pub struct FramedArticle {
    state: crate::protocol::ArticleState<crate::protocol::FramedArticleState<PooledBuffer>>,
}

impl FramedArticle {
    fn from_framed(
        state: crate::protocol::ArticleState<crate::protocol::FramedArticleState<PooledBuffer>>,
    ) -> Self {
        Self { state }
    }

    /// Request kind that produced this response.
    #[must_use]
    pub const fn kind(&self) -> crate::protocol::RequestKind {
        self.state.kind()
    }

    /// Parsed status code established by the response framer.
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.state.status()
    }

    /// Exact framed bytes, including the status line and excluding the
    /// multiline terminator.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.state.as_bytes()
    }

    /// Validate article structure and return a [`ValidatedArticle`].
    ///
    /// The boolean is retained for source compatibility. Prefer
    /// [`Self::validate_with_yenc`] to select yEnc validation with an enum.
    /// yEnc validation runs separately from NNTP framing.
    ///
    /// # Errors
    ///
    /// Returns an article parse error if the response does not match the
    /// request's article shape or fails the selected yEnc validation.
    pub fn validate(self, validate_yenc: bool) -> Result<ValidatedArticle> {
        let policy = match validate_yenc {
            true => YencValidation::Enabled,
            false => YencValidation::Disabled,
        };
        self.validate_with_yenc(policy)
    }

    /// Validate article structure, with optional yEnc validation.
    ///
    /// # Errors
    ///
    /// Returns an article parse error if the response does not match the
    /// request's article shape or fails the selected yEnc validation.
    pub fn validate_with_yenc(self, policy: YencValidation) -> Result<ValidatedArticle> {
        let state = self.state.validate(policy)?;
        Ok(ValidatedArticle { state })
    }

    /// Consume the framed owner and return its pooled storage.
    #[must_use]
    pub fn into_bytes(self) -> PooledBuffer {
        self.state.into_inner().into_bytes()
    }
}

/// An article with validated structure and a layout tied to its pooled bytes.
///
/// Calling [`Self::article`] repeatedly returns borrowed views without reparsing
/// the status line, headers, or body.
/// The view borrows this value, so the pooled bytes cannot be returned or
/// mutated while the view is alive.
#[derive(Debug)]
pub struct ValidatedArticle {
    state: crate::protocol::ArticleState<crate::protocol::ValidatedArticleState<PooledBuffer>>,
}

impl ValidatedArticle {
    /// Request kind that established this validated article state.
    #[must_use]
    pub const fn kind(&self) -> crate::protocol::RequestKind {
        self.state.kind()
    }

    /// Status code that established this validated article state.
    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.state.status()
    }

    /// Return a reusable zero-copy article view without repeating validation.
    #[must_use]
    pub fn article(&self) -> ArticleView<'_> {
        self.state.article()
    }

    /// Return the validated wire bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.state.as_bytes()
    }

    /// Consume the validated state and return its pooled storage.
    #[must_use]
    pub fn into_bytes(self) -> PooledBuffer {
        self.state.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_stat_response_success() {
        use crate::protocol::StatusCode;
        // Article exists (223)
        assert!(NntpClient::parse_stat_response(StatusCode::parse(b"223").unwrap()).unwrap());

        // Article not found (430)
        assert!(!NntpClient::parse_stat_response(StatusCode::parse(b"430").unwrap()).unwrap());
    }

    #[test]
    fn test_parse_stat_response_errors() {
        use crate::protocol::StatusCode;
        // Unexpected codes
        assert!(NntpClient::parse_stat_response(StatusCode::parse(b"500").unwrap()).is_err());
        assert!(NntpClient::parse_stat_response(StatusCode::parse(b"200").unwrap()).is_err());
        assert!(NntpClient::parse_stat_response(StatusCode::parse(b"400").unwrap()).is_err());
    }

    async fn spawn_fetch_test_server(
        expected_command: &'static str,
        response: &[u8],
    ) -> std::net::SocketAddr {
        spawn_fetch_test_server_with_chunk_size(expected_command, response, response.len()).await
    }

    async fn spawn_fetch_test_server_with_chunk_size(
        expected_command: &'static str,
        response: &[u8],
        chunk_size: usize,
    ) -> std::net::SocketAddr {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let response = std::sync::Arc::<[u8]>::from(response);
        tokio::spawn(async move {
            loop {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let response = response.clone();
                    tokio::spawn(async move {
                        let _ = stream.write_all(b"200 mock\r\n").await;
                        let mut cmd_buf = [0u8; 1024];
                        loop {
                            let Ok(n) = stream.read(&mut cmd_buf).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }

                            let command = std::str::from_utf8(&cmd_buf[..n]).unwrap();
                            if command.starts_with(expected_command) {
                                for chunk in response.chunks(chunk_size.max(1)) {
                                    let _ = stream.write_all(chunk).await;
                                    tokio::task::yield_now().await;
                                }
                                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                                return;
                            }

                            let _ = stream.write_all(b"200 OK\r\n").await;
                        }
                    });
                }
            }
        });

        addr
    }

    /// Spawn a minimal NNTP server that sends a greeting, then waits for
    /// `notify` before sending `article_data`. Returns (addr, notify).
    ///
    /// The caller calls `pool.get()` first (which consumes only the greeting),
    /// then fires the notify so the server sends article data into the established
    /// connection. This prevents `consume_greeting` from inadvertently consuming
    /// article bytes (both writes arriving in the same TCP segment).
    async fn spawn_test_server(
        article_data: &'static [u8],
    ) -> (std::net::SocketAddr, std::sync::Arc<tokio::sync::Notify>) {
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let notify = Arc::new(Notify::new());
        let n = Arc::clone(&notify);

        tokio::spawn(async move {
            loop {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let wake = Arc::clone(&n);
                    tokio::spawn(async move {
                        use tokio::io::AsyncReadExt;
                        let _ = stream.write_all(b"200 mock\r\n").await;
                        // Respond to negotiation commands (MODE READER, etc.) while
                        // waiting for the test to signal that pool.get() has returned.
                        let mut cmd_buf = vec![0u8; 256];
                        loop {
                            tokio::select! {
                                () = wake.notified() => break,
                                result = stream.read(&mut cmd_buf) => {
                                    match result {
                                        Ok(n) if n > 0 => { let _ = stream.write_all(b"200 OK\r\n").await; }
                                        _ => break,
                                    }
                                }
                            }
                        }
                        let _ = stream.write_all(article_data).await;
                        // Keep alive so recycle's try_read sees WouldBlock
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    });
                }
            }
        });

        (addr, notify)
    }

    async fn spawn_truncated_test_server(
        article_prefix: &'static [u8],
    ) -> (std::net::SocketAddr, std::sync::Arc<tokio::sync::Notify>) {
        use std::sync::Arc;
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        use tokio::sync::Notify;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let notify = Arc::new(Notify::new());
        let n = Arc::clone(&notify);

        tokio::spawn(async move {
            loop {
                if let Ok((mut stream, _)) = listener.accept().await {
                    let wake = Arc::clone(&n);
                    tokio::spawn(async move {
                        use tokio::io::AsyncReadExt;
                        let _ = stream.write_all(b"200 mock\r\n").await;
                        // Respond to negotiation commands (MODE READER, etc.) while
                        // waiting for the test to signal that pool.get() has returned.
                        let mut cmd_buf = vec![0u8; 256];
                        loop {
                            tokio::select! {
                                () = wake.notified() => break,
                                result = stream.read(&mut cmd_buf) => {
                                    match result {
                                        Ok(n) if n > 0 => { let _ = stream.write_all(b"200 OK\r\n").await; }
                                        _ => break,
                                    }
                                }
                            }
                        }
                        let _ = stream.write_all(article_prefix).await;
                        let _ = stream.shutdown().await;
                    });
                }
            }
        });

        (addr, notify)
    }

    fn make_test_pool(addr: std::net::SocketAddr) -> crate::pool::deadpool_connection::Pool {
        let manager = crate::pool::deadpool_connection::TcpManager::new(
            addr.ip().to_string(),
            addr.port(),
            "test".to_string(),
            crate::pool::deadpool_connection::TcpManagerOptions {
                compress: Some(false), // disable compression — mock doesn't handle it
                ..crate::pool::deadpool_connection::TcpManagerOptions::default()
            },
        )
        .unwrap();
        crate::pool::deadpool_connection::configured_pool(manager, 2)
    }

    fn make_test_client_with_buffer_size(
        addr: std::net::SocketAddr,
        buffer_size: usize,
    ) -> NntpClient {
        use crate::pool::BufferPool;
        use crate::types::BufferSize;

        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .name("test")
            .max_connections(2)
            .build()
            .unwrap();
        let buffer_pool = BufferPool::new(BufferSize::try_new(buffer_size).unwrap(), 2);
        NntpClient::new(provider, buffer_pool)
    }

    fn make_test_client(addr: std::net::SocketAddr) -> NntpClient {
        make_test_client_with_buffer_size(addr, 4096)
    }

    async fn capture_multiline_response_for_test(
        conn: &mut crate::stream::ConnectionStream,
        io_buffer: &mut PooledBuffer,
        capture: &mut PooledBuffer,
    ) -> Result<()> {
        crate::session::multiline_framing::capture_isolated_multiline_response(
            conn, io_buffer, capture,
        )
        .await
    }

    /// Verify the session response reader captures the complete response when it all
    /// arrives in the first pre-read buffer.
    #[tokio::test]
    async fn test_multiline_response_capture_single_read() {
        use crate::pool::BufferPool;
        use crate::types::BufferSize;

        let article = b"220 body follows\r\nHello world\r\n.\r\n";
        let (addr, notify) = spawn_test_server(article).await;
        let pool = make_test_pool(addr);
        let buffer_pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 2);

        let mut conn = pool.get().await.unwrap();
        // Signal server to send article data now that the greeting is consumed
        notify.notify_one();

        let mut io_buffer = buffer_pool.acquire();
        let mut capture = buffer_pool.acquire_capture();

        // Simulate send_request reading a complete response into the buffer.
        io_buffer.read_from(&mut *conn).await.unwrap();

        capture_multiline_response_for_test(&mut conn, &mut io_buffer, &mut capture)
            .await
            .unwrap();

        assert_eq!(&capture[..], article as &[u8]);
    }

    /// Verify response capture accumulates correctly across multiple reads,
    /// including when the response body completes across multiple reads.
    ///
    /// Uses an 8-byte I/O buffer against a 36-byte article, forcing 5 reads.
    /// Read 4 ends in the middle of the response body end, exercising response capture
    /// response-reader state.
    #[tokio::test]
    async fn test_multiline_response_capture_multi_read_spanning_body_end() {
        use crate::pool::BufferPool;
        use crate::types::BufferSize;

        // Build a 514-byte article so a 512-byte I/O buffer splits right across
        // the `\r\n.\r\n` terminator boundary, forcing multiple reads.
        let mut article_vec = b"220 article\r\n".to_vec();
        article_vec.resize(BufferPool::MIN_BUFFER_SIZE - 3, b'a');
        article_vec.extend_from_slice(b"\r\n.\r\n");
        assert_eq!(article_vec.len(), BufferPool::MIN_BUFFER_SIZE + 2);
        let article: &'static [u8] = Box::leak(article_vec.into_boxed_slice());

        let (addr, notify) = spawn_test_server(article).await;
        let pool = make_test_pool(addr);
        let buffer_pool =
            BufferPool::new(BufferSize::try_new(BufferPool::MIN_BUFFER_SIZE).unwrap(), 4);

        let mut conn = pool.get().await.unwrap();
        notify.notify_one();

        let mut io_buffer = buffer_pool.acquire();
        let mut capture = buffer_pool.acquire_capture();

        // No response bytes have been read into the buffer yet.
        capture_multiline_response_for_test(&mut conn, &mut io_buffer, &mut capture)
            .await
            .unwrap();

        assert_eq!(&capture[..], article);
    }

    #[tokio::test]
    async fn test_multiline_response_capture_errors_on_truncated_response() {
        use crate::pool::BufferPool;
        use crate::types::BufferSize;

        let article_prefix = b"220 body follows\r\npartial article";
        let (addr, notify) = spawn_truncated_test_server(article_prefix).await;
        let pool = make_test_pool(addr);
        let buffer_pool = BufferPool::new(BufferSize::try_new(8).unwrap(), 4);

        let mut conn = pool.get().await.unwrap();
        notify.notify_one();

        let mut io_buffer = buffer_pool.acquire();
        let mut capture = buffer_pool.acquire_capture();

        let err = capture_multiline_response_for_test(&mut conn, &mut io_buffer, &mut capture)
            .await
            .unwrap_err();

        assert!(
            matches!(err.downcast_ref::<crate::session::response_transfer::ResponseTransferError>(),
                Some(crate::session::response_transfer::ResponseTransferError::BackendEof { bytes_received, .. }) if *bytes_received == article_prefix.len() as u64),
            "unexpected error: {err:#}"
        );
    }

    #[tokio::test]
    async fn test_multiline_response_capture_errors_on_extra_response_bytes() {
        use crate::pool::BufferPool;
        use crate::types::BufferSize;

        let article = b"220 body follows\r\nHello world\r\n.\r\n";
        let extra_response = [article.as_slice(), b"430 No such article\r\n"].concat();
        let extra_response: &'static [u8] = Box::leak(extra_response.into_boxed_slice());
        let (addr, notify) = spawn_test_server(extra_response).await;
        let pool = make_test_pool(addr);
        let buffer_pool = BufferPool::new(BufferSize::try_new(4096).unwrap(), 2);

        let mut conn = pool.get().await.unwrap();
        notify.notify_one();

        let mut io_buffer = buffer_pool.acquire();
        let mut capture = buffer_pool.acquire_capture();
        io_buffer.read_from(&mut *conn).await.unwrap();

        let err = capture_multiline_response_for_test(&mut conn, &mut io_buffer, &mut capture)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("unexpected"));
    }

    #[tokio::test]
    async fn fetch_head_reads_multiline_response() {
        let response = b"221 0 <test@example.com>\r\nSubject: test\r\nFrom: tester\r\n\r\n.\r\n";
        let addr = spawn_fetch_test_server("HEAD <test@example.com>", response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<test@example.com>".to_string()).unwrap();

        let framed = client.fetch_head(&msg_id).await.unwrap();

        assert_eq!(
            framed.as_bytes(),
            b"221 0 <test@example.com>\r\nSubject: test\r\nFrom: tester\r\n"
        );
    }

    #[tokio::test]
    async fn captured_stat_survives_retiring_tls_with_an_unclaimed_reply() {
        let pool = BufferPool::new(crate::types::BufferSize::try_new(512).unwrap(), 1);
        let status = StatusCode::new(223);
        let (exchange, provider, _server) =
            crate::session::multiline_framing::test_buffered_tls_exchange(&pool, status).await;
        let captured = exchange.capture_isolated_and_reuse().await.unwrap();
        assert_eq!(FramedArticle::from_framed(captured).status(), status);
        assert_eq!(provider.status_counts().available, 0);
        assert_eq!(provider.slot_accounting().cooling, 0);
    }

    #[tokio::test]
    async fn rejected_stat_retires_tls_with_an_unclaimed_reply() {
        let pool = BufferPool::new(crate::types::BufferSize::try_new(512).unwrap(), 1);
        let refusal = StatusCode::new(403);
        let (exchange, provider, _server) =
            crate::session::multiline_framing::test_buffered_tls_exchange(&pool, refusal).await;
        NntpClient::finish_rejected_exchange(exchange, refusal).await;
        assert_eq!(provider.status_counts().available, 0);
        assert_eq!(provider.slot_accounting().cooling, 0);
    }

    #[tokio::test]
    async fn empty_article_body_still_validates_after_fragmented_capture() {
        let (_, reply) = crate::session::multiline_framing::framing_pipeline_fixture(0, 0);
        let id = crate::types::MessageId::new("<test@example.com>".to_string()).unwrap();
        for chunk in [1, reply.len()] {
            let addr = spawn_fetch_test_server_with_chunk_size(
                "ARTICLE <test@example.com>",
                &reply,
                chunk,
            )
            .await;
            let article = make_test_client(addr)
                .fetch_article(&id)
                .await
                .unwrap()
                .validate_with_yenc(YencValidation::Disabled)
                .unwrap();
            assert_eq!(article.article().body, Some(b"".as_slice()));
        }
    }

    #[tokio::test]
    async fn invalid_and_terminal_statuses_are_never_successful_downloads_or_missing_facts() {
        let id = crate::types::MessageId::new("<test@example.com>".to_string()).unwrap();
        for (reply, expected) in [
            (b"bad status\r\n".as_slice(), "Invalid"),
            (b"400 service discontinued\r\n", "400"),
            (b"403 internal fault\r\n", "403"),
            (b"340 unexpected continuation\r\n", "340"),
        ] {
            let addr = spawn_fetch_test_server("BODY <test@example.com>", reply).await;
            let error = make_test_client(addr).fetch_body(&id).await.unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
            let addr = spawn_fetch_test_server("STAT <test@example.com>", reply).await;
            let error = make_test_client(addr).stat(&id).await.unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }

    #[tokio::test]
    async fn fetch_body_reads_multiline_response() {
        let response = b"222 0 <test@example.com>\r\nhello world\r\n.\r\n";
        let addr = spawn_fetch_test_server("BODY <test@example.com>", response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<test@example.com>".to_string()).unwrap();

        let framed = client.fetch_body(&msg_id).await.unwrap();

        assert_eq!(
            framed.as_bytes(),
            b"222 0 <test@example.com>\r\nhello world"
        );
        let validated = framed.validate_with_yenc(YencValidation::Disabled).unwrap();
        assert_eq!(validated.kind(), crate::protocol::RequestKind::Body);
        assert_eq!(validated.status(), StatusCode::new(222));
        let article = validated.article();
        assert_eq!(article.body, Some(&b"hello world"[..]));
    }

    #[tokio::test]
    async fn fetch_body_rejects_article_success_status_for_body_request() {
        let response = b"220 0 <wrong-shape@example.com> article follows\r\nbody\r\n.\r\n";
        let addr = spawn_fetch_test_server("BODY <wrong-shape@example.com>", response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<wrong-shape@example.com>".to_string()).unwrap();

        let error = client.fetch_body(&msg_id).await.unwrap_err();

        assert!(
            error
                .to_string()
                .contains("Unexpected Body response status")
        );
    }

    #[tokio::test]
    async fn fetch_body_validates_after_fragmented_production_capture() {
        let response = b"222 0 <fragmented@example.com>\r\nfragmented body\r\n.\r\n";
        let addr =
            spawn_fetch_test_server_with_chunk_size("BODY <fragmented@example.com>", response, 1)
                .await;
        let client = make_test_client_with_buffer_size(addr, 4096);
        let msg_id = crate::types::MessageId::new("<fragmented@example.com>".to_string()).unwrap();

        let validated = client
            .fetch_body(&msg_id)
            .await
            .unwrap()
            .validate_with_yenc(YencValidation::Disabled)
            .unwrap();

        assert_eq!(validated.article().body, Some(&b"fragmented body"[..]));
    }

    #[tokio::test]
    async fn fetch_article_validates_after_fragmented_production_capture() {
        let response = b"220 7 <fragmented-article@example.com> article follows\r\n\
            Subject: fragmented\r\n\
            \r\n\
            article body\r\n\
            .\r\n";
        let addr = spawn_fetch_test_server_with_chunk_size(
            "ARTICLE <fragmented-article@example.com>",
            response,
            1,
        )
        .await;
        let client = make_test_client_with_buffer_size(addr, 4096);
        let msg_id =
            crate::types::MessageId::new("<fragmented-article@example.com>".to_string()).unwrap();

        let validated = client
            .fetch_article(&msg_id)
            .await
            .unwrap()
            .validate_with_yenc(YencValidation::Disabled)
            .unwrap();

        let article = validated.article();
        assert_eq!(article.article_number, Some(7));
        assert_eq!(article.body, Some(&b"article body"[..]));
        assert_eq!(
            article.headers.unwrap().get("Subject"),
            Some(&b"fragmented"[..])
        );
    }

    #[tokio::test]
    async fn fetch_head_validates_after_fragmented_production_capture() {
        let response = b"221 8 <fragmented-head@example.com>\r\n\
            Subject: fragmented\r\n\
            From: tester\r\n\
            .\r\n";
        let addr = spawn_fetch_test_server_with_chunk_size(
            "HEAD <fragmented-head@example.com>",
            response,
            1,
        )
        .await;
        let client = make_test_client_with_buffer_size(addr, 4096);
        let msg_id =
            crate::types::MessageId::new("<fragmented-head@example.com>".to_string()).unwrap();

        let validated = client
            .fetch_head(&msg_id)
            .await
            .unwrap()
            .validate_with_yenc(YencValidation::Disabled)
            .unwrap();

        let article = validated.article();
        assert_eq!(article.article_number, Some(8));
        assert_eq!(article.body, None);
        assert_eq!(
            article.headers.unwrap().get("Subject"),
            Some(&b"fragmented"[..])
        );
    }

    #[tokio::test]
    async fn fetch_article_returns_a_validated_article_view() {
        let response = b"220 42 <article@example.com> article follows\r\n\
            Subject: test\r\n\
            From: tester\r\n\
            \r\n\
            article body\r\n\
            .\r\n";
        let addr = spawn_fetch_test_server("ARTICLE <article@example.com>", response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<article@example.com>".to_string()).unwrap();

        let validated = client
            .fetch_article(&msg_id)
            .await
            .unwrap()
            .validate_with_yenc(YencValidation::Disabled)
            .unwrap();
        assert_eq!(validated.kind(), crate::protocol::RequestKind::Article);
        assert_eq!(validated.status(), StatusCode::new(220));
        let article = validated.article();

        assert_eq!(article.article_number, Some(42));
        assert_eq!(article.message_id.as_str(), "<article@example.com>");
        assert_eq!(article.headers.unwrap().get("Subject"), Some(&b"test"[..]));
        assert_eq!(article.body, Some(&b"article body"[..]));
    }

    #[tokio::test]
    async fn stat_consumes_a_complete_single_line_response() {
        let response = b"223 42 <stat@example.com> article exists\r\n";
        let addr = spawn_fetch_test_server("STAT <stat@example.com>", response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<stat@example.com>".to_string()).unwrap();

        assert!(client.stat(&msg_id).await.unwrap());
    }

    #[tokio::test]
    async fn stat_consumes_a_fragmented_single_line_response() {
        let response = b"223 42 <fragmented-stat@example.com> article exists\r\n";
        let addr = spawn_fetch_test_server_with_chunk_size(
            "STAT <fragmented-stat@example.com>",
            response,
            1,
        )
        .await;
        let client = make_test_client(addr);
        let msg_id =
            crate::types::MessageId::new("<fragmented-stat@example.com>".to_string()).unwrap();

        assert!(client.stat(&msg_id).await.unwrap());
    }

    #[tokio::test]
    async fn stat_capture_failure_retires_packed_response_without_panicking() {
        let response = b"223 42 <packed-stat@example.com> article exists\r\n\
            223 43 <next-stat@example.com> article exists\r\n";
        let addr = spawn_fetch_test_server("STAT <packed-stat@example.com>", response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<packed-stat@example.com>".to_string()).unwrap();

        let error = client.stat(&msg_id).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unexpected bytes after isolated single-line response")
        );
    }

    #[tokio::test]
    async fn fetch_head_uses_the_canonical_validated_article_view() {
        let response = b"221 0 <test@example.com>\r\nSubject: test\r\nFrom: tester\r\n.\r\n";
        let addr = spawn_fetch_test_server("HEAD <test@example.com>", response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<test@example.com>".to_string()).unwrap();

        let framed = client.fetch_head(&msg_id).await.unwrap();
        let validated = framed.validate_with_yenc(YencValidation::Disabled).unwrap();
        let article = validated.article();
        assert_eq!(article.body, None);
        assert_eq!(article.headers.unwrap().get("Subject"), Some(&b"test"[..]));
    }

    #[tokio::test]
    async fn fetch_body_preserves_wire_dot_stuffing_for_the_article_decoder() {
        let response = b"222 0 <dotted@example.com>\r\n..wire-dot\r\n.\r\n";
        let addr = spawn_fetch_test_server("BODY <dotted@example.com>", response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<dotted@example.com>".to_string()).unwrap();

        let framed = client.fetch_body(&msg_id).await.unwrap();
        assert_eq!(
            framed.as_bytes(),
            b"222 0 <dotted@example.com>\r\n..wire-dot"
        );
        let validated = framed.validate_with_yenc(YencValidation::Disabled).unwrap();
        let article = validated.article();
        assert_eq!(article.body, Some(&b"..wire-dot"[..]));
    }

    #[tokio::test]
    async fn validated_article_view_is_reusable_without_revalidation() {
        let response = b"222 0 <repeat@example.com>\r\nhello world\r\n.\r\n";
        let addr = spawn_fetch_test_server("BODY <repeat@example.com>", response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<repeat@example.com>".to_string()).unwrap();

        let validated = client
            .fetch_body(&msg_id)
            .await
            .unwrap()
            .validate_with_yenc(YencValidation::Disabled)
            .unwrap();
        let first = validated.article();
        let second = validated.article();

        assert_eq!(first, second);
        assert_eq!(first.body, Some(&b"hello world"[..]));
    }

    #[tokio::test]
    async fn fetch_body_and_article_validate_captured_yenc_without_final_crlf() {
        let body_response = b"222 0 <yenc-body@example.com>\r\n=ybegin line=128 size=6 name=x\r\nklmnop\r\n=yend size=6\r\n.\r\n";
        let addr = spawn_fetch_test_server("BODY <yenc-body@example.com>", body_response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<yenc-body@example.com>".to_string()).unwrap();

        let validated = client
            .fetch_body(&msg_id)
            .await
            .unwrap()
            .validate_with_yenc(YencValidation::Enabled)
            .unwrap();
        assert_eq!(validated.article().decode().unwrap().len(), 6);

        let article_response = b"220 0 <yenc-art@example.com>\r\nSubject: test\r\n\r\n=ybegin line=128 size=6 name=x\r\nklmnop\r\n=yend size=6\r\n.\r\n";
        let addr =
            spawn_fetch_test_server("ARTICLE <yenc-art@example.com>", article_response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<yenc-art@example.com>".to_string()).unwrap();

        let validated = client
            .fetch_article(&msg_id)
            .await
            .unwrap()
            .validate_with_yenc(YencValidation::Enabled)
            .unwrap();
        assert_eq!(validated.article().decode().unwrap().len(), 6);
    }

    #[tokio::test]
    async fn fetch_body_reads_multiline_response_above_retention_limit() {
        let mut expected = Vec::with_capacity((4 * 1024 * 1024) + 64);
        expected.extend_from_slice(b"222 0 <large@example.com>\r\n");
        expected.extend(std::iter::repeat_n(b'x', 4 * 1024 * 1024));
        let mut response = expected.clone();
        response.extend_from_slice(b"\r\n.\r\n");
        let response: &'static [u8] = Box::leak(response.into_boxed_slice());
        let addr = spawn_fetch_test_server("BODY <large@example.com>", response).await;
        let client = make_test_client(addr);
        let msg_id = crate::types::MessageId::new("<large@example.com>".to_string()).unwrap();

        let framed = client.fetch_body(&msg_id).await.unwrap();

        assert_eq!(framed.as_bytes(), expected.as_slice());
    }

    #[tokio::test]
    async fn fetch_body_rejects_unbounded_response_exceeding_default_cap_and_retires_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts = std::sync::Arc::clone(&accept_count);
        tokio::spawn(async move {
            let chunk = vec![b'x'; 64 * 1024];
            while let Ok((mut stream, _)) = listener.accept().await {
                accepts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let chunk = chunk.clone();
                tokio::spawn(async move {
                    if stream.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut buf = [0u8; 256];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let parsed = RequestContext::parse(&buf[..n]);
                        match parsed.as_ref().map(|ctx| (ctx.kind(), ctx.args())) {
                            Some((crate::protocol::RequestKind::Body, b"<huge@example.com>")) => {
                                if stream
                                    .write_all(b"222 0 <huge@example.com>\r\n")
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                // Stream 40 MiB (> 32 MiB default cap) unless client closes first.
                                for _ in 0..640 {
                                    if stream.write_all(&chunk).await.is_err() {
                                        return;
                                    }
                                }
                                let _ = stream.write_all(b"\r\n.\r\n").await;
                                return;
                            }
                            Some((crate::protocol::RequestKind::Body, b"<small@example.com>")) => {
                                let _ = stream
                                    .write_all(b"222 0 <small@example.com>\r\nok\r\n.\r\n")
                                    .await;
                                continue;
                            }
                            _ => {
                                if stream.write_all(b"200 OK\r\n").await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .name("test")
            .max_connections(1)
            .build()
            .unwrap();
        let buffer_pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(64 * 1024).unwrap(), 2);
        let client = NntpClient::new(provider.clone(), buffer_pool);
        let huge_id = crate::types::MessageId::new("<huge@example.com>".to_string()).unwrap();
        let small_id = crate::types::MessageId::new("<small@example.com>".to_string()).unwrap();

        let err = client
            .fetch_body(&huge_id)
            .await
            .expect_err("response exceeding default standalone capture cap must fail");
        assert!(
            err.to_string().contains("exceeded"),
            "expected size-cap error, got: {err:#}"
        );
        assert_eq!(provider.status_counts().available, 0);

        // Next fetch must get a fresh connection and succeed cleanly.
        let framed = client.fetch_body(&small_id).await.unwrap();
        assert_eq!(framed.as_bytes(), b"222 0 <small@example.com>\r\nok");
        assert_eq!(
            accept_count.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "oversized standalone capture must retire the dirty backend connection"
        );
    }

    #[tokio::test]
    async fn fetch_body_respects_custom_max_response_bytes_boundary_and_retires_without_cooldown() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let exact_response = b"222 0 <exact@example.com>\r\n12345678\r\n.\r\n";
        let over_response = b"222 0 <exact@example.com>\r\n123456789\r\n.\r\n";
        let limit = exact_response.len();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts = std::sync::Arc::clone(&accept_count);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    if stream.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut buf = [0u8; 256];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let parsed = RequestContext::parse(&buf[..n]);
                        let reply: &[u8] = match parsed.as_ref().map(|ctx| (ctx.kind(), ctx.args()))
                        {
                            Some((crate::protocol::RequestKind::Body, b"<exact@example.com>")) => {
                                exact_response
                            }
                            Some((crate::protocol::RequestKind::Body, b"<over@example.com>")) => {
                                over_response
                            }
                            _ => b"200 OK\r\n",
                        };
                        if stream.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .name("test")
            .max_connections(1)
            .build()
            .unwrap();
        let buffer_pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(4096).unwrap(), 2);
        let default_client = NntpClient::new(provider.clone(), buffer_pool.clone());
        assert_eq!(
            default_client.max_response_bytes(),
            crate::constants::buffer::STANDALONE_CAPTURE_MAX
        );

        let client = default_client.with_max_response_bytes(limit);
        assert_eq!(client.max_response_bytes(), limit);

        let exact_id = crate::types::MessageId::new("<exact@example.com>".to_string()).unwrap();
        let over_id = crate::types::MessageId::new("<over@example.com>".to_string()).unwrap();

        // Exact boundary succeeds and reuses the connection.
        let framed = client.fetch_body(&exact_id).await.unwrap();
        assert_eq!(framed.as_bytes(), b"222 0 <exact@example.com>\r\n12345678");
        assert_eq!(provider.status_counts().available, 1);

        // One byte over the limit fails and retires the dirty connection without cooldown.
        let err = client
            .fetch_body(&over_id)
            .await
            .expect_err("response 1 byte over cap must fail");
        assert!(err.to_string().contains("exceeded"), "got: {err:#}");
        assert_eq!(provider.status_counts().available, 0);
        assert_eq!(provider.slot_accounting().cooling, 0);

        // Subsequent exact-sized fetch opens a fresh connection immediately.
        let framed = client.fetch_body(&exact_id).await.unwrap();
        assert_eq!(framed.as_bytes(), b"222 0 <exact@example.com>\r\n12345678");
        assert_eq!(accept_count.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn fetch_430_and_unexpected_non_fatal_stat_reuse_connection_without_cooldown() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts = std::sync::Arc::clone(&accept_count);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                accepts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    if stream.write_all(b"200 Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut buf = [0u8; 256];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let resp: &[u8] =
                            match RequestContext::parse(&buf[..n]).map(|ctx| ctx.kind()) {
                                Some(crate::protocol::RequestKind::Article) => {
                                    b"430 No such article\r\n"
                                }
                                Some(crate::protocol::RequestKind::Stat) => {
                                    b"403 Temporary failure\r\n"
                                }
                                _ => b"200 OK\r\n",
                            };
                        if stream.write_all(resp).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let provider = DeadpoolConnectionProvider::builder(addr.ip().to_string(), addr.port())
            .name("test")
            .max_connections(2)
            .build()
            .unwrap();
        let buffer_pool =
            crate::pool::BufferPool::new(crate::types::BufferSize::try_new(4096).unwrap(), 2);
        let client = NntpClient::new(provider.clone(), buffer_pool);
        let msg_id = crate::types::MessageId::new("<missing@example.com>".to_string()).unwrap();

        assert!(client.fetch_article(&msg_id).await.is_err());
        assert!(client.stat(&msg_id).await.is_err());

        assert_eq!(
            accept_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "430 and non-fatal STAT status must reuse the healthy connection"
        );
        assert_eq!(provider.status_counts().max_size, provider.max_size());
    }
}
