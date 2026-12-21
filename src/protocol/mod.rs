//! NNTP protocol types and wire-format helpers.
//!
//! Types for NNTP requests, status codes, article views, and local responses.
//! Use [`RequestContext::has_response_body`] to determine response shape: the
//! same status code can be single-line or multiline depending on the request.
//!
//! Framing checks response boundaries; article parsing checks article structure.
//! The pooled client represents these stages with [`crate::client::FramedArticle`]
//! and [`crate::client::ValidatedArticle`].

use anyhow::Result;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tracing::debug;

mod article;
pub(crate) mod byte_scan;
pub mod codes;
mod commands;
mod request;
mod response;
mod responses;
pub(crate) mod single_line;

// Re-export article parsing types
pub(crate) use article::state::{
    Article as ArticleState, ContentEnd, Framed as FramedArticleState, StatusLineEnd,
    Validated as ValidatedArticleState,
};
pub use article::{Article, ArticleView, HeaderIter, Headers, ParseError, YencValidation, yenc};

// Re-export response types and utilities
pub(crate) use request::{
    MAX_COMMAND_LINE_OCTETS, RequestCacheAvailability, RequestCacheEntryMetadata,
    RequestCachePayloadKind, RequestCacheStatus, RequestCacheTier, RequestCacheTimestampMillis,
    RequestLine, RequestResponseMetadata, request_kind_has_response_body,
};
pub use request::{
    RequestContext, RequestKind, RequestRouteClass, RequestWireLen, ResponseWireLen,
};
pub use response::StatusCode;

/// Exclusive end of a complete response in its accumulated logical window.
///
/// The coordinate does not identify an allocation; the framer operation that
/// carries it also owns the corresponding buffer and continuation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameEnd(usize);

impl FrameEnd {
    pub(crate) const fn new(value: usize) -> Self {
        Self(value)
    }

    pub(crate) const fn get(self) -> usize {
        self.0
    }
}

// This sibling module deliberately sits outside `article` so the negative
// contract proves that layout fields cannot be constructed or rebound by a
// caller that can name the crate-private state type but not its representation.
#[cfg(response_contract)]
#[allow(dead_code)]
mod response_contracts {
    #[cfg(response_contract = "article_layout_rebind")]
    fn article_layout_rebind(
        original: super::article::ArticleLayout,
        message_id: super::article::ArticleFrameRange,
    ) {
        let layout = crate::protocol::article::ArticleLayout {
            message_id,
            ..original
        };
        std::hint::black_box(layout);
    }

    #[cfg(response_contract = "article_layout_message_id_rebind")]
    fn article_layout_message_id_rebind(
        mut original: super::article::ArticleLayout,
        message_id: super::article::ArticleFrameRange,
    ) {
        original.message_id = message_id;
        std::hint::black_box(original);
    }
}

// Re-export command construction helpers
pub use commands::{
    COMPRESS_DEFLATE, QUIT, article_request, authinfo_pass, authinfo_user, body_request,
    date_request, head_request, stat_request,
};

// Re-export response constants and helpers
pub use responses::{
    AUTH_ACCEPTED, AUTH_ALREADY_AUTHENTICATED, AUTH_FAILED, AUTH_OUT_OF_SEQUENCE, AUTH_REQUIRED,
    AUTH_REQUIRED_FOR_COMMAND, AUTH_UNKNOWN_SUBCOMMAND, BACKEND_ERROR, BACKEND_UNAVAILABLE,
    COMMAND_SYNTAX_ERROR_RESPONSE, COMMAND_TOO_LONG, CONNECTION_CLOSING, CRLF, GOODBYE,
    MIN_RESPONSE_LENGTH, NO_SUCH_ARTICLE, POSTING_NOT_PERMITTED, PROXY_GREETING_PCR,
    error_response, greeting, greeting_readonly, ok_response, response,
};

/// Send NNTP proxy greeting to a client
///
/// Sends the "201 NNTP Proxy Ready" greeting message.
/// The greeting is flushed immediately to ensure the client receives it
/// before we start processing commands.
///
/// # Errors
/// Returns any socket write or flush error while sending the proxy greeting.
pub async fn send_proxy_greeting(
    client_stream: &mut TcpStream,
    client_addr: impl std::fmt::Display,
) -> Result<()> {
    let proxy_greeting = b"201 NNTP Proxy Ready\r\n";
    client_stream.write_all(proxy_greeting).await?;
    client_stream.flush().await?;
    debug!("Sent and flushed proxy greeting to client {}", client_addr);
    Ok(())
}
