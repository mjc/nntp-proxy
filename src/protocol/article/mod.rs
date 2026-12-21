//! Article parsing and semantic validation.
//!
//! Provides zero-copy views over complete NNTP article-family responses
//! (`ARTICLE`, `HEAD`, `BODY`, and `STAT`). Parsing validates the response shape
//! and retains borrowed ranges; it does not allocate an owned article or decode
//! yEnc payload bytes.

mod error;
mod headers;
pub(crate) mod state;
pub mod yenc;

pub use error::ParseError;
pub use headers::{HeaderIter, Headers};

use crate::types::protocol::MessageId;
use std::ops::Range;

/// Parsed NNTP article response as borrowed views into a framed response.
///
/// The fields present depend on the request-scoped response shape. A complete
/// `ARTICLE` response has both headers and a body, `HEAD` has headers only,
/// `BODY` has a body only, and `STAT` has neither. The view borrows the framed
/// bytes; it does not own or mutate them.
///
/// Different response codes populate different fields:
/// - 220 ARTICLE: headers + body
/// - 221 HEAD: headers only
/// - 222 BODY: body only
/// - 223 STAT: neither (just metadata)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Article<'a> {
    /// Message ID returned by the server.
    pub message_id: MessageId<'a>,
    /// Article number returned by the server, when the response supplied one.
    pub article_number: Option<u64>,
    /// Parsed headers for `ARTICLE` and `HEAD` responses.
    pub headers: Option<Headers<'a>>,
    /// Article body bytes for `ARTICLE` and `BODY` responses.
    pub body: Option<&'a [u8]>,
}

/// Borrowed view of a framed and validated article.
///
/// This alias for [`Article`] describes the result of
/// [`crate::client::ValidatedArticle::article`]. Obtaining the view borrows
/// existing bytes without allocating, copying, or repeating validation.
pub type ArticleView<'a> = Article<'a>;

/// Optional yEnc policy applied after NNTP article structure is validated.
///
/// Enabling this policy checks yEnc structure when the framed response is
/// consumed. It does not decode the body; call [`Article::decode`] or
/// [`Article::decode_into`] when decoded bytes are required.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YencValidation {
    /// Validate NNTP structure without inspecting yEnc payload syntax.
    Disabled,
    /// Validate any yEnc blocks present in the body.
    Enabled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArticleLayout {
    message_id: ArticleFrameRange,
    article_number: Option<u64>,
    content: ArticleContent,
}

/// A byte range inside the one immutable response owner that produced it.
///
/// Keeping article layout ranges opaque prevents a message-id range from being
/// accidentally supplied where a header/body range is expected. Conversion to
/// `Range<usize>` stays inside this module, at the byte-slicing boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ArticleFrameRange {
    start: usize,
    end: usize,
}

impl ArticleFrameRange {
    fn new(range: Range<usize>) -> Result<Self, ParseError> {
        if range.start > range.end {
            return Err(ParseError::BufferTooShort);
        }
        Ok(Self {
            start: range.start,
            end: range.end,
        })
    }

    fn range(self) -> Range<usize> {
        self.start..self.end
    }

    fn slice(self, buffer: &[u8]) -> Result<&[u8], ParseError> {
        buffer.get(self.range()).ok_or(ParseError::BufferTooShort)
    }
}

/// Article-family response shape. Keeping the alternatives explicit prevents
/// impossible header/body combinations while preserving the proxy's raw-wire
/// representation and lenient article-number policy.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ArticleContent {
    Article {
        headers: ArticleFrameRange,
        header_transformation: HeaderTransformation,
        body: ArticleFrameRange,
    },
    Head {
        headers: ArticleFrameRange,
        header_transformation: HeaderTransformation,
    },
    Body {
        body: ArticleFrameRange,
    },
    Stat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeaderTransformation {
    None,
    Unfold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValidationSource {
    Standalone,
    FramedResponse,
}

impl ArticleLayout {
    pub(crate) fn parse(buf: &[u8]) -> Result<Self, ParseError> {
        let status =
            crate::protocol::StatusCode::parse(buf).ok_or(ParseError::InvalidStatusCode(0))?;
        let status_code = status.as_u16();
        if !matches!(status_code, 220..=223) {
            return Err(ParseError::InvalidStatusCode(status_code));
        }
        let first_line_end = crate::protocol::single_line::status_line_len(buf)
            .ok_or(ParseError::BufferTooShort)?
            - crate::protocol::CRLF.len();
        let (message_id, article_number) = parse_first_line_layout(&buf[..first_line_end])?;
        Self::from_first_line(
            buf,
            status,
            first_line_end,
            message_id,
            article_number,
            buf.len(),
            ValidationSource::Standalone,
        )
    }

    /// Parse article semantics using the status-line boundary already proven
    /// by the response framer. The boundary and bytes remain in one framed
    /// state, so this transition does not rediscover the first CRLF.
    pub(crate) fn parse_framed(
        buf: &[u8],
        status: crate::protocol::StatusCode,
        status_line_end: state::StatusLineEnd,
        content_end: state::ContentEnd,
    ) -> Result<Self, ParseError> {
        let status_code = status.as_u16();
        if !matches!(status_code, 220..=223) {
            return Err(ParseError::InvalidStatusCode(status_code));
        }
        let line_end = status_line_end.get();
        let content_end = content_end.get();
        let first_line_end = line_end
            .checked_sub(crate::protocol::CRLF.len())
            .ok_or(ParseError::BufferTooShort)?;
        if line_end > content_end
            || content_end > buf.len()
            || buf.get(first_line_end..line_end) != Some(crate::protocol::CRLF)
        {
            return Err(ParseError::BufferTooShort);
        }
        let (message_id, article_number) = parse_first_line_layout(&buf[..first_line_end])?;
        Self::from_first_line(
            buf,
            status,
            first_line_end,
            message_id,
            article_number,
            content_end,
            ValidationSource::FramedResponse,
        )
    }

    fn from_first_line(
        buf: &[u8],
        status: crate::protocol::StatusCode,
        first_line_end: usize,
        message_id: ArticleFrameRange,
        article_number: Option<u64>,
        content_end: usize,
        validation_source: ValidationSource,
    ) -> Result<Self, ParseError> {
        let framed = buf.get(..content_end).ok_or(ParseError::BufferTooShort)?;
        let content_start = first_line_end
            .checked_add(crate::protocol::CRLF.len())
            .ok_or(ParseError::BufferTooShort)?;

        let content = match status.as_u16() {
            220 => {
                let (headers_range, body_start) =
                    if matches!(framed.get(content_start..), Some([b'\r', b'\n', ..])) {
                        (
                            ArticleFrameRange::new(content_start..content_start)?,
                            content_start + crate::protocol::CRLF.len(),
                        )
                    } else {
                        let separator_pos = find_blank_line(framed, content_start)?;
                        (
                            ArticleFrameRange::new(content_start..separator_pos)?,
                            separator_pos + 4,
                        )
                    };
                if validation_source == ValidationSource::FramedResponse
                    && framed[headers_range.range()].contains(&b'\0')
                {
                    return Err(ParseError::InvalidHeader(
                        "NUL byte in framed header".to_owned(),
                    ));
                }
                let header_transformation = Headers::validate(&framed[headers_range.range()])?;
                let body_range = ArticleFrameRange::new(body_start..content_end)?;
                if validation_source == ValidationSource::FramedResponse
                    && framed[body_range.range()].contains(&b'\0')
                {
                    return Err(ParseError::InvalidBody);
                }
                ArticleContent::Article {
                    headers: headers_range,
                    header_transformation,
                    body: body_range,
                }
            }
            221 => {
                if matches!(framed.get(content_start..), Some([b'\r', b'\n', ..]))
                    || find_blank_line(framed, content_start).is_ok()
                {
                    return Err(ParseError::UnexpectedBody);
                }
                let headers_range = ArticleFrameRange::new(content_start..content_end)?;
                if validation_source == ValidationSource::FramedResponse
                    && framed[headers_range.range()].contains(&b'\0')
                {
                    return Err(ParseError::InvalidHeader(
                        "NUL byte in framed header".to_owned(),
                    ));
                }
                let header_transformation = Headers::validate(&framed[headers_range.range()])?;
                ArticleContent::Head {
                    headers: headers_range,
                    header_transformation,
                }
            }
            222 => {
                let body_range = ArticleFrameRange::new(content_start..content_end)?;
                if validation_source == ValidationSource::FramedResponse
                    && framed[body_range.range()].contains(&b'\0')
                {
                    return Err(ParseError::InvalidBody);
                }
                ArticleContent::Body { body: body_range }
            }
            223 => {
                if content_start < content_end {
                    return Err(ParseError::UnexpectedBody);
                }
                ArticleContent::Stat
            }
            _ => unreachable!("article status was checked above"),
        };

        Ok(Self {
            message_id,
            article_number,
            content,
        })
    }

    /// Apply the optional encoding policy after NNTP structure is validated.
    ///
    /// The validated article state therefore proves protocol semantics only;
    /// callers choose whether yEnc is relevant to their operation.
    pub(crate) fn validate_yenc(&self, buf: &[u8]) -> Result<(), ParseError> {
        let body = match &self.content {
            ArticleContent::Article { body, .. } | ArticleContent::Body { body } => {
                &buf[body.range()]
            }
            ArticleContent::Head { .. } | ArticleContent::Stat => return Ok(()),
        };
        yenc::validate_optional_yenc(body)
    }

    pub(crate) fn view<'a>(&self, buf: &'a [u8]) -> Article<'a> {
        let message_id = std::str::from_utf8(
            self.message_id
                .slice(buf)
                .expect("validated message ID remains within its owner"),
        )
        .expect("validated message ID remains UTF-8");
        let (headers, body) = match &self.content {
            ArticleContent::Article {
                headers,
                header_transformation,
                body,
            } => (
                Some(Headers::from_validated(
                    &buf[headers.range()],
                    *header_transformation,
                )),
                Some(&buf[body.range()]),
            ),
            ArticleContent::Head {
                headers,
                header_transformation,
            } => (
                Some(Headers::from_validated(
                    &buf[headers.range()],
                    *header_transformation,
                )),
                None,
            ),
            ArticleContent::Body { body } => (
                None,
                Some(
                    body.slice(buf)
                        .expect("validated body remains within its owner"),
                ),
            ),
            ArticleContent::Stat => (None, None),
        };
        Article {
            message_id: MessageId::from_validated(message_id),
            article_number: self.article_number,
            headers,
            body,
        }
    }
}

impl<'a> TryFrom<&'a [u8]> for Article<'a> {
    type Error = ParseError;

    /// Parse article with yEnc validation enabled by default
    /// Use `Article::parse(buf, false)` to disable validation
    fn try_from(buf: &'a [u8]) -> Result<Self, Self::Error> {
        Self::parse(buf, true)
    }
}

impl<'a> Article<'a> {
    /// Parse NNTP article response with optional yEnc validation
    ///
    /// # Arguments
    /// * `buf` - Complete framed response bytes from the session response
    ///   reader. The framer has already consumed the multiline terminator.
    /// * `validate_yenc` - Whether to validate yEnc structure/checksums
    ///
    /// # Errors
    /// Returns `ParseError` when the NNTP response status line, message metadata,
    /// headers, body structure, or optional yEnc validation fails.
    pub fn parse(buf: &'a [u8], validate_yenc: bool) -> Result<Self, ParseError> {
        let policy = match validate_yenc {
            true => YencValidation::Enabled,
            false => YencValidation::Disabled,
        };
        Self::parse_with_yenc(buf, policy)
    }

    /// Parse NNTP structure and apply the selected optional yEnc policy.
    pub fn parse_with_yenc(buf: &'a [u8], policy: YencValidation) -> Result<Self, ParseError> {
        let layout = ArticleLayout::parse(buf)?;
        match policy {
            YencValidation::Disabled => {}
            YencValidation::Enabled => layout.validate_yenc(buf)?,
        }
        Ok(layout.view(buf))
    }

    /// Decode yEnc-encoded body to raw bytes
    ///
    /// This method allocates a new `Vec<u8>` for each call. For hot paths where
    /// articles are frequently decoded, prefer [`Article::decode_into`] to
    /// reuse a caller-provided buffer and avoid per-call allocations.
    ///
    /// # Returns
    /// Decoded bytes, or `None` if body is not yEnc-encoded
    #[must_use]
    pub fn decode(&self) -> Option<Vec<u8>> {
        // Allocate once and delegate decoding to the zero-allocation helper
        let mut decoded = Vec::with_capacity(self.body?.len());
        if !self.decode_into(&mut decoded) {
            return None;
        }
        Some(decoded)
    }

    /// Decode all yEnc-encoded blocks in the body, returning each block's
    /// header metadata and decoded payload separately.
    ///
    /// # Returns
    /// Decoded blocks in wire order, or `None` if the article has no body or
    /// does not contain structurally valid yEnc blocks.
    #[must_use]
    pub fn decode_blocks(&self) -> Option<Vec<yenc::DecodedYencBlock>> {
        let body = self.body?;
        yenc::decode_yenc_blocks(body).ok()
    }

    /// Decode yEnc-encoded body into the provided buffer
    ///
    /// This method reuses the capacity of `output` and performs no allocations
    /// if the buffer is already large enough, making it suitable for hot paths.
    ///
    /// # Behavior
    /// - Returns `false` if:
    ///   - The article has no body, or
    ///   - The body is not a structurally valid yEnc body (malformed leading
    ///     metadata, repeated `=ypart`, a dangling escape, invalid raw bytes,
    ///     or a missing `=yend`).
    /// - Returns `true` and writes the decoded bytes into `output` otherwise.
    ///
    /// On success, `output` is cleared before writing the decoded bytes.
    /// On failure, `output` is left empty.
    #[must_use]
    pub fn decode_into(&self, output: &mut Vec<u8>) -> bool {
        output.clear();
        let Some(body) = self.body else {
            return false;
        };
        if yenc::decode_body(body, |chunk| output.extend_from_slice(chunk)).is_err() {
            output.clear();
            return false;
        }
        true
    }
}

/// Parse status code from buffer
#[cfg(test)]
fn parse_status_code(buf: &[u8]) -> Result<u16, ParseError> {
    crate::protocol::StatusCode::parse(buf)
        .map(|sc| sc.as_u16())
        .ok_or(ParseError::InvalidStatusCode(0))
}

/// Parse first line to extract the message-ID range and optional article number.
fn parse_first_line_layout(line: &[u8]) -> Result<(ArticleFrameRange, Option<u64>), ParseError> {
    // Format: "220 <number> <message-id> ..." or "220 0 <message-id> ..."
    let first_space = crate::protocol::byte_scan::find_byte(b' ', line)
        .ok_or_else(|| ParseError::InvalidMessageId("No space after status code".to_string()))?;

    // Find second space (after article number)
    let second_space = crate::protocol::byte_scan::find_byte(b' ', &line[first_space + 1..])
        .map(|pos| first_space + 1 + pos)
        .ok_or_else(|| ParseError::InvalidMessageId("No article number".to_string()))?;

    // Extract article number
    let number_bytes = &line[first_space + 1..second_space];
    let article_number = std::str::from_utf8(number_bytes)
        .ok()
        .and_then(|s| s.parse::<u64>().ok());

    // Message-ID must start immediately after the article number separator.
    let msg_id_start = second_space + 1;
    if line.get(msg_id_start) != Some(&b'<') {
        return Err(ParseError::InvalidMessageId(
            "Expected '<' immediately after article number".to_string(),
        ));
    }

    // Find end of message-id (ends with '>')
    let msg_id_end = crate::protocol::byte_scan::find_byte(b'>', &line[msg_id_start..])
        .map(|pos| msg_id_start + pos + 1)
        .ok_or_else(|| ParseError::InvalidMessageId("No '>' found".to_string()))?;

    // Extract message-id
    let msg_id_bytes = &line[msg_id_start..msg_id_end];
    let msg_id_str = std::str::from_utf8(msg_id_bytes)
        .map_err(|_| ParseError::InvalidMessageId("Invalid UTF-8 in message-id".to_string()))?;
    MessageId::from_borrowed(msg_id_str)?;

    // Only free-form response text after a separator may follow the ID.
    match line.get(msg_id_end..) {
        Some([]) | Some([b' ', ..]) => {}
        _ => {
            return Err(ParseError::InvalidMessageId(
                "Unexpected bytes after message-ID".to_string(),
            ));
        }
    }

    Ok((
        ArticleFrameRange::new(msg_id_start..msg_id_end)?,
        article_number,
    ))
}

/// Find blank line separator (\r\n\r\n)
fn find_blank_line(buf: &[u8], start: usize) -> Result<usize, ParseError> {
    // Look for \r\n\r\n pattern
    for i in start..buf.len().saturating_sub(3) {
        if &buf[i..i + 4] == b"\r\n\r\n" {
            return Ok(i);
        }
    }
    Err(ParseError::MissingSeparator)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_yenc_preserves_escaped_and_dot_stuffed_data() {
        let wire = b"222 0 <sample@example.com> body\r\n=ybegin part=1 total=2 line=128 size=4 name=sample.bin\r\n=ypart begin=1 end=2\r\n..=@\r\n=yend size=2 part=1\r\n";
        let article = Article::parse(wire, true).unwrap();
        assert_eq!(article.decode().unwrap(), [4, 214]);
    }

    #[test]
    fn multipart_yenc_decodes_after_part_header() {
        let wire = b"222 0 <sample@example.com> body follows\r\n=ybegin part=1 total=2 line=128 size=12 name=sample.bin\r\n=ypart begin=1 end=6\r\nklmnop\r\n=yend size=6 part=1\r\n";
        let article = Article::parse(wire, false).unwrap();
        assert_eq!(article.decode().unwrap(), b"ABCDEF");
        let mut output = vec![0xff; 100];
        assert!(article.decode_into(&mut output));
        assert_eq!(output, b"ABCDEF");
    }

    #[test]
    fn test_parse_status_code() {
        assert_eq!(parse_status_code(b"220 OK"), Ok(220));
        assert_eq!(parse_status_code(b"221 OK"), Ok(221));
        assert!(parse_status_code(b"X").is_err());
    }

    #[test]
    fn test_find_blank_line() {
        let buf = b"220 0 <msg>\r\nSubject: Test\r\n\r\nBody";
        let pos = find_blank_line(buf, 12).unwrap();
        assert_eq!(&buf[pos..pos + 4], b"\r\n\r\n");
    }

    #[test]
    fn test_parse_article_220() {
        let buf = b"220 100 <test@example.com> article\r\n\
                    Subject: Test\r\n\
                    \r\n\
                    Body content\r\n";

        let article = Article::try_from(&buf[..]).unwrap();
        assert_eq!(article.message_id.as_str(), "<test@example.com>");
        assert_eq!(article.article_number, Some(100));
        assert!(article.headers.is_some());
        assert!(article.body.is_some());
    }

    #[test]
    fn framed_article_checks_metadata_before_validating_the_body() {
        let status = b"220 0 <a@example>\r\n";
        let data = [status.as_slice(), b"Subject: test\r\n\r\na\0b"].concat();
        let parse = |line, end| {
            ArticleLayout::parse_framed(
                &data,
                crate::protocol::StatusCode::new(220),
                state::StatusLineEnd::new(line),
                state::ContentEnd::new(end),
            )
        };
        for (line, end) in [
            (1, data.len()),
            (status.len(), status.len() - 1),
            (status.len(), data.len() + 1),
        ] {
            assert_eq!(parse(line, end), Err(ParseError::BufferTooShort));
        }
        assert_eq!(
            parse(status.len(), data.len()),
            Err(ParseError::InvalidBody)
        );
        // A decoder must never leave data from a previous article on failure.
        let head = Article::parse(b"221 0 <a@example>\r\nSubject: test\r\n", false).unwrap();
        let mut output = vec![0xff; 8];
        assert!(!head.decode_into(&mut output));
        assert!(output.is_empty());
    }

    #[test]
    fn framed_layout_reuses_the_proven_status_line_end() {
        let buf = b"222 100 <test@example.com> body\r\nBody content\r\n";
        let status_line_end = b"222 100 <test@example.com> body\r\n".len();
        let parsed = ArticleLayout::parse(buf).unwrap();
        let framed = ArticleLayout::parse_framed(
            buf,
            crate::protocol::StatusCode::new(222),
            state::StatusLineEnd::new(status_line_end),
            state::ContentEnd::new(buf.len()),
        )
        .unwrap();

        assert_eq!(framed, parsed);
        assert!(
            ArticleLayout::parse_framed(
                buf,
                crate::protocol::StatusCode::new(222),
                state::StatusLineEnd::new(status_line_end - 1),
                state::ContentEnd::new(buf.len()),
            )
            .is_err()
        );
        assert_eq!(
            ArticleLayout::parse_framed(
                buf,
                crate::protocol::StatusCode::new(430),
                state::StatusLineEnd::new(status_line_end),
                state::ContentEnd::new(buf.len()),
            ),
            Err(ParseError::InvalidStatusCode(430))
        );
    }

    #[test]
    fn article_frame_range_rejects_reversed_bounds() {
        let start = 8;
        let end = 7;
        assert_eq!(
            ArticleFrameRange::new(start..end),
            Err(ParseError::BufferTooShort)
        );
    }

    #[test]
    fn framed_layout_excludes_packed_response_suffix() {
        let frame = b"222 100 <test@example.com> body\r\nBody content\r\n";
        let suffix = b"223 1 <next@example.com>\r\n";
        let packed = [frame.as_slice(), suffix.as_slice()].concat();
        let status_line_end = b"222 100 <test@example.com> body\r\n".len();

        let layout = ArticleLayout::parse_framed(
            &packed,
            crate::protocol::StatusCode::new(222),
            state::StatusLineEnd::new(status_line_end),
            state::ContentEnd::new(frame.len()),
        )
        .unwrap();

        assert_eq!(
            layout.content,
            ArticleContent::Body {
                body: ArticleFrameRange::new(status_line_end..frame.len()).unwrap(),
            }
        );
    }

    #[test]
    fn test_decode_yenc_body() {
        // Valid yenc example from the validation tests
        let buf = b"222 100 <test@example.com> body\r\n\
                    =ybegin line=128 size=12 name=test.txt\r\n\
                    r\x8f\x96\x96\x99VJ\xa3o\x98\x8dK\r\n\
                    =yend size=12 crc32=0337ab3d\r\n";

        let article = Article::parse(&buf[..], true).unwrap();
        let decoded = article.decode();

        assert!(decoded.is_some());
        let data = decoded.unwrap();
        // The decoded data should be the yenc-decoded version
        assert!(!data.is_empty());
    }

    #[test]
    fn test_decode_non_yenc_returns_none() {
        let buf = b"222 100 <test@example.com> body\r\n\
                    This is plain text, not yenc\r\n";

        let article = Article::parse(&buf[..], false).unwrap();
        let decoded = article.decode();

        assert!(decoded.is_none());
    }

    #[test]
    fn yenc_policy_is_separate_from_article_validation() {
        let buf = b"222 100 <test@example.com> body\r\n\
=ybegin line=128 size=1 name=test.bin\r\n\
not-a-complete-yenc-body\r\n";

        assert!(Article::parse_with_yenc(buf, YencValidation::Disabled).is_ok());
        assert!(matches!(
            Article::parse_with_yenc(buf, YencValidation::Enabled),
            Err(ParseError::InvalidYenc(_))
        ));
    }

    #[test]
    fn test_decode_no_body_returns_none() {
        let buf = b"223 100 <test@example.com>\r\n";

        let article = Article::parse(&buf[..], false).unwrap();
        let decoded = article.decode();

        assert!(decoded.is_none());
    }

    #[test]
    fn compatibility_fixture_matrix_records_proxy_wire_contract() {
        let fixtures = [
            (
                b"220 0 <article@example.com>\r\nSubject: fixture\r\n\r\nbody\r\n".as_slice(),
                Some(0),
                true,
                true,
            ),
            (
                b"221 0 <head@example.com>\r\nSubject: fixture\r\nFrom: test@example.com\r\n"
                    .as_slice(),
                Some(0),
                true,
                false,
            ),
            (
                b"222 0 <body@example.com>\r\nbody\r\n".as_slice(),
                Some(0),
                false,
                true,
            ),
            (
                b"223 0 <stat@example.com>\r\n".as_slice(),
                Some(0),
                false,
                false,
            ),
            (
                b"222 0 <empty@example.com>\r\n".as_slice(),
                Some(0),
                false,
                true,
            ),
        ];

        for (wire, article_number, has_headers, has_body) in fixtures {
            let article = Article::parse(wire, false).expect("proxy fixture remains accepted");
            assert_eq!(article.article_number, article_number);
            assert_eq!(article.headers.is_some(), has_headers);
            assert_eq!(article.body.is_some(), has_body);
        }
    }

    #[test]
    fn compatibility_fixture_matrix_keeps_lenient_article_number_behavior() {
        for number in [b"not-a-number".as_slice(), b"18446744073709551616"] {
            let wire = [
                b"220 ".as_slice(),
                number,
                b" <fixture@example.com>\r\nSubject: fixture\r\n\r\nbody\r\n",
            ]
            .concat();

            let article = Article::parse(&wire, false).expect("proxy parser is permissive here");
            assert_eq!(article.article_number, None);
            assert_eq!(article.message_id.as_str(), "<fixture@example.com>");
        }
    }

    #[test]
    fn compatibility_fixture_matrix_preserves_proxy_wire_sections() {
        let folded = b"220 0 <folded@example.com>\r\nSubject: first\r\n second\r\n\r\nbody\r\n";
        let folded_article = Article::parse(folded, false).unwrap();
        let headers = folded_article.headers.unwrap();
        assert_eq!(headers.as_bytes(), b"Subject: first\r\n second");
        assert_eq!(headers.get("Subject"), Some(&b"first\r\n second"[..]));
        assert_eq!(headers.unfolded_bytes().as_ref(), b"Subject: first second");

        let stuffed = b"222 0 <stuffed@example.com>\r\n..wire-dot\r\n";
        let stuffed_article = Article::parse(stuffed, false).unwrap();
        assert_eq!(stuffed_article.body, Some(&b"..wire-dot\r\n"[..]));

        let binary = b"222 0 <binary@example.com>\r\nbinary\0body\r\n";
        assert!(Article::parse(binary, false).is_ok());

        let bare_lf = b"222 0 <bare@example.com>\r\nbody\nnext\r\n";
        assert!(Article::parse(bare_lf, false).is_ok());
    }

    #[test]
    fn article_220_accepts_empty_headers() {
        for (wire, expected_body) in [
            (
                b"220 0 <empty-hdr@example.com>\r\n\r\nbody\r\n".as_slice(),
                b"body\r\n".as_slice(),
            ),
            (
                b"220 0 <empty-hdr@example.com>\r\n\r\npara1\r\n\r\npara2\r\n".as_slice(),
                b"para1\r\n\r\npara2\r\n".as_slice(),
            ),
            (
                b"220 0 <empty-hdr@example.com>\r\n\r\n".as_slice(),
                b"".as_slice(),
            ),
        ] {
            let article = Article::parse(wire, false).unwrap();
            let headers = article.headers.unwrap();
            assert_eq!(headers.as_bytes(), b"");
            assert_eq!(headers.get("Subject"), None);
            assert_eq!(headers.iter().next(), None);
            assert_eq!(headers.unfolded_bytes().as_ref(), b"");
            assert_eq!(article.body, Some(expected_body));
        }
    }

    #[test]
    fn head_221_rejects_leading_blank_line() {
        for wire in [
            b"221 0 <lead@example.com>\r\n\r\n".as_slice(),
            b"221 0 <lead@example.com>\r\n\r\nbody\r\n".as_slice(),
        ] {
            assert_eq!(Article::parse(wire, false), Err(ParseError::UnexpectedBody));
        }
    }

    #[test]
    fn article_validates_and_decodes_yenc_after_preamble_text_or_blank_lines() {
        let valid = b"220 0 <embedded@example.com>\r\nSubject: embedded\r\n\r\n\r\nHello world\r\n=ybegin line=128 size=6 name=embedded.bin\r\nklmnop\r\n=yend size=6\r\n";
        let article = Article::try_from(valid.as_slice()).expect("valid embedded yEnc");
        assert_eq!(article.decode().as_deref(), Some(b"ABCDEF".as_slice()));

        let invalid = b"220 0 <embedded-bad@example.com>\r\nSubject: embedded\r\n\r\nHello world\r\n=ybegin line=128 size=6 name=embedded.bin\r\nklmnop\r\n=yend size=6 crc32=00000000\r\n";
        assert!(matches!(
            Article::try_from(invalid.as_slice()),
            Err(ParseError::InvalidYenc(_))
        ));
    }

    #[test]
    fn plain_text_starting_with_ybegin_prefix_passes_as_non_yenc() {
        for wire in [
            b"222 0 <prose1@example.com>\r\n=ybeginning of a discussion\r\n".as_slice(),
            b"222 0 <prose2@example.com>\r\n=ybegin is a yEnc keyword\r\n".as_slice(),
            b"222 0 <prose3@example.com>\r\n=ybegin\r\nMore text\r\n".as_slice(),
        ] {
            let article = Article::try_from(wire).expect("plain text should not fail yEnc parsing");
            assert_eq!(article.decode(), None);
        }
    }

    #[test]
    fn article_and_head_accept_whitespace_only_folded_continuations() {
        let article_wire =
            b"220 0 <ws-fold@example.com>\r\nSubject: first\r\n \r\n second\r\n\r\nbody\r\n";
        let article = Article::try_from(article_wire.as_slice()).expect("ARTICLE accepts ws fold");
        assert_eq!(
            article.headers.unwrap().get("Subject"),
            Some(&b"first\r\n \r\n second"[..])
        );

        let head_wire = b"221 0 <ws-head@example.com>\r\nSubject: first\r\n\t\r\n";
        let head = Article::try_from(head_wire.as_slice()).expect("HEAD accepts ws fold");
        assert_eq!(
            head.headers.unwrap().get("Subject"),
            Some(&b"first\r\n\t"[..])
        );
    }

    #[test]
    fn article_decode_blocks_returns_all_blocks_and_clears_on_partial_failure() {
        let valid_multi = b"222 0 <multi@example.com> body\r\n\
            Intro\r\n\
            =ybegin line=128 size=6 name= first.bin\r\n\
            klmnop\r\n\
            =yend size=6\r\n\
            =ybegin line=128 size=4 name=second.bin\r\n\
            qrst\r\n\
            =yend size=4\r\n";
        let article = Article::try_from(valid_multi.as_slice()).expect("multi-block valid");
        assert_eq!(article.decode().as_deref(), Some(b"ABCDEFGHIJ".as_slice()));
        let blocks = article.decode_blocks().expect("two decoded blocks");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].name, b" first.bin");
        assert_eq!(blocks[0].data, b"ABCDEF");
        assert_eq!(blocks[1].name, b"second.bin");
        assert_eq!(blocks[1].data, b"GHIJ");

        let bad_second = b"222 0 <multi-bad@example.com> body\r\n\
            =ybegin line=128 size=6 name=first.bin\r\n\
            klmnop\r\n\
            =yend size=6\r\n\
            =ybegin line=128 size=4 name=second.bin\r\n\
            qrst\r\n\
            =yend size=4 crc32=00000000\r\n";
        assert!(matches!(
            Article::try_from(bad_second.as_slice()),
            Err(ParseError::InvalidYenc(_))
        ));
        let unvalidated = Article::parse(bad_second.as_slice(), false).unwrap();
        let mut out = vec![0xAA; 16];
        assert!(!unvalidated.decode_into(&mut out));
        assert!(out.is_empty());
        assert_eq!(unvalidated.decode_blocks(), None);
    }

    proptest::proptest! {
        // Guards RFC 3977 §3.6/§3.2/§3.1 status-line bugs:
        // - junk or inner `>` after `<message-id>` was silently truncated
        // - bare `\r` or `\n` inside the status line was skipped over
        // - garbage before `<message-id>` must fail with InvalidMessageId
        #[test]
        fn prop_article_first_line_enforces_message_id_delimiter_and_crlf(
            id in "[a-zA-Z0-9.+_-]{1,12}@[a-zA-Z0-9.-]{1,12}",
            suffix_kind in 0u8..5,
            bare_ctrl in 0u8..3,
            before_junk in proptest::prelude::any::<bool>(),
        ) {
            let mut line = b"220 0 ".to_vec();
            if before_junk {
                line.extend_from_slice(b"junk ");
            }
            line.extend_from_slice(b"<");
            line.extend_from_slice(id.as_bytes());
            if bare_ctrl == 1 {
                line.push(b'\r');
            } else if bare_ctrl == 2 {
                line.push(b'\n');
            }
            line.push(b'>');
            match suffix_kind {
                0 => {}
                1 => line.extend_from_slice(b" article follows"),
                2 => line.extend_from_slice(b"junk"),
                3 => line.extend_from_slice(b">"),
                _ => line.extend_from_slice(b"\ttext"),
            }
            line.extend_from_slice(b"\r\nSubject: x\r\n\r\nbody\r\n");

            let result = Article::parse(&line, false);
            if bare_ctrl != 0 {
                proptest::prop_assert!(
                    matches!(result, Err(ParseError::BufferTooShort)),
                    "bare CR/LF accepted: {line:?} -> {result:?}"
                );
            } else if before_junk || suffix_kind >= 2 {
                proptest::prop_assert!(
                    matches!(result, Err(ParseError::InvalidMessageId(_))),
                    "malformed message-id line accepted: {line:?} -> {result:?}"
                );
            } else {
                let article = result.expect("valid article status line");
                let expected = format!("<{id}>");
                proptest::prop_assert_eq!(article.message_id.as_str(), expected.as_str());
            }
        }
    }
}
