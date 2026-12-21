//! Typed NNTP request context.
//!
//! A `RequestContext` is created at the validated request boundary. It owns the
//! verb and argument bytes so it can move across backend worker queues without
//! carrying a redundant serialized command buffer.

use smallvec::SmallVec;

use super::{StatusCode, codes};
use crate::types::{BackendId, MessageId};

/// Maximum accepted length of an NNTP command line, including its terminator.
pub const MAX_COMMAND_LINE_OCTETS: usize = 512;

/// Maximum accepted length of command arguments per RFC 3977 §3.1.
///
/// Separator whitespace between the keyword and the first argument is not
/// part of an argument.
pub const MAX_COMMAND_ARG_OCTETS: usize = 497;

/// Inline byte capacity for parsed command arguments.
///
/// Typical NNTP message-IDs fit well within 128 bytes; unusually long
/// argument lists spill to the heap instead of inflating every `RequestContext`.
const REQUEST_ARGS_INLINE_CAPACITY: usize = 128;

/// Classified NNTP command verbs understood by the proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestKind {
    /// Fetch a complete article.
    Article,
    /// Fetch an article body.
    Body,
    /// Fetch article headers.
    Head,
    /// Check whether an article exists.
    Stat,
    /// Select a newsgroup and establish group context.
    Group,
    /// List article numbers in a group, optionally with a range.
    ListGroup,
    /// Select the previous article in the current group.
    Last,
    /// Select the next article in the current group.
    Next,
    /// List groups or active group information.
    List,
    /// Return the server date and time.
    Date,
    /// Request server help text.
    Help,
    /// Request server capability information.
    Capabilities,
    /// Change NNTP session mode.
    Mode,
    /// Close the NNTP session.
    Quit,
    /// Request overview data.
    Over,
    /// Request overview data using the XOVER extension.
    Xover,
    /// Request header data.
    Hdr,
    /// Request header data using the XHDR extension.
    Xhdr,
    /// Request groups created after a date.
    NewGroups,
    /// Request articles posted after a date.
    NewNews,
    /// Begin posting an article.
    Post,
    /// Begin an IHAVE transfer.
    Ihave,
    /// Begin a CHECK transfer.
    Check,
    /// Begin a TAKETHIS transfer.
    TakeThis,
    /// Authenticate with the server.
    AuthInfo,
    /// Begin a TLS upgrade.
    StartTls,
    /// Negotiate wire compression.
    Compress,
    /// An extension command not classified by the built-in parser.
    Unknown,
}

/// Routing category selected for a parsed request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestRouteClass {
    /// An article-family request addressed by message ID.
    ArticleByMessageId,
    /// A command that can be sent to any suitable backend independently.
    Stateless,
    /// A command that requires session state on one backend connection.
    Stateful,
    /// A command answered locally by the proxy.
    Local,
    /// A command rejected by the proxy.
    Reject,
}

/// Cache lookup result recorded for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestCacheStatus {
    /// The complete requested response came from cache.
    Hit,
    /// Some requested metadata came from cache, but a backend operation remains.
    PartialHit,
    /// No usable cache entry was found.
    Miss,
}

/// Number of bytes in a serialized NNTP request, including `CRLF`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct RequestWireLen(usize);

impl RequestWireLen {
    /// Construct a request wire length from a byte count.
    #[must_use]
    pub const fn new(value: usize) -> Self {
        Self(value)
    }

    /// Return the byte count as a `usize`.
    #[must_use]
    pub const fn get(self) -> usize {
        self.0
    }

    /// Return the byte count as a `u64` for metrics APIs.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0 as u64
    }
}

impl From<usize> for RequestWireLen {
    fn from(value: usize) -> Self {
        Self::new(value)
    }
}

/// Number of bytes in a complete serialized NNTP response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ResponseWireLen(usize);

impl ResponseWireLen {
    /// Construct a response wire length from a byte count.
    #[must_use]
    pub const fn new(value: usize) -> Self {
        Self(value)
    }

    /// Return the byte count as a `usize`.
    #[must_use]
    pub const fn get(self) -> usize {
        self.0
    }
}

impl From<usize> for ResponseWireLen {
    fn from(value: usize) -> Self {
        Self::new(value)
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ResponsePayloadLen(usize);

#[cfg(test)]
impl ResponsePayloadLen {
    #[must_use]
    pub(crate) const fn new(value: usize) -> Self {
        Self(value)
    }
}

#[cfg(test)]
impl From<usize> for ResponsePayloadLen {
    fn from(value: usize) -> Self {
        Self::new(value)
    }
}

/// Status and wire-size metadata recorded when a request completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestResponseMetadata {
    status: StatusCode,
    wire_len: ResponseWireLen,
}

impl RequestResponseMetadata {
    #[must_use]
    pub(crate) const fn new(status: StatusCode, wire_len: ResponseWireLen) -> Self {
        Self { status, wire_len }
    }

    #[must_use]
    pub(crate) const fn status(self) -> StatusCode {
        self.status
    }

    #[must_use]
    pub(crate) const fn wire_len(self) -> ResponseWireLen {
        self.wire_len
    }
}

/// Backend availability facts considered while routing one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RequestCacheAvailability {
    checked: usize,
    missing: usize,
}

impl RequestCacheAvailability {
    #[must_use]
    pub(crate) const fn from_bits(checked: usize, missing: usize) -> Self {
        Self { checked, missing }
    }

    #[must_use]
    pub(crate) const fn missing_bits(self) -> usize {
        self.missing
    }

    #[must_use]
    pub(crate) fn backend_has_article(self, backend_id: BackendId) -> bool {
        let mask = backend_id.availability_bit();
        self.checked & mask != 0 && self.missing & mask == 0
    }
}

/// Cache priority tier selected for a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct RequestCacheTier(u8);

impl RequestCacheTier {
    #[must_use]
    pub(crate) const fn new(value: u8) -> Self {
        Self(value)
    }
}

impl From<u8> for RequestCacheTier {
    fn from(value: u8) -> Self {
        Self::new(value)
    }
}

/// Cache timestamp represented as milliseconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct RequestCacheTimestampMillis(u64);

impl RequestCacheTimestampMillis {
    #[must_use]
    pub(crate) const fn new(value: u64) -> Self {
        Self(value)
    }
}

impl From<u64> for RequestCacheTimestampMillis {
    fn from(value: u64) -> Self {
        Self::new(value)
    }
}

/// Kind of cache entry associated with a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RequestCachePayloadKind {
    /// A known-missing article with no payload.
    Missing,
    /// Availability metadata without article bytes.
    AvailabilityOnly,
    /// A complete ARTICLE response payload.
    Article,
    /// A HEAD response payload.
    Head,
    /// A BODY response payload.
    Body,
    /// A STAT response with article metadata only.
    Stat,
}

#[derive(Debug)]
enum RequestCompletion {
    Local {
        response: RequestResponseMetadata,
    },
    Cache {
        response: RequestResponseMetadata,
    },
    Backend {
        backend_id: BackendId,
        response: RequestResponseMetadata,
        #[cfg_attr(not(test), allow(dead_code))]
        payload: Option<Box<crate::pool::ChunkedResponse>>,
    },
}

/// Owned, validated metadata for one client request and its response.
///
/// The context owns the parsed verb and arguments, so it can cross backend
/// worker boundaries without borrowing the client's input buffer. Response
/// status and wire length become available after the request is completed.
pub struct RequestContext {
    kind: RequestKind,
    verb: SmallVec<[u8; 16]>,
    args: SmallVec<[u8; REQUEST_ARGS_INLINE_CAPACITY]>,
    message_id: Option<(usize, usize)>,
    cache_status: Option<RequestCacheStatus>,
    cache_entry: Option<RequestCacheEntryMetadata>,
    completion: Option<RequestCompletion>,
}

impl std::fmt::Debug for RequestContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut dbg = f.debug_struct("RequestContext");
        dbg.field("kind", &self.kind).field("verb", &self.verb);
        if self.kind == RequestKind::AuthInfo {
            dbg.field("args", &"[redacted]");
        } else {
            dbg.field("args", &self.args);
        }
        dbg.field("message_id", &self.message_id)
            .field("cache_status", &self.cache_status)
            .field("cache_entry", &self.cache_entry)
            .field("completion", &self.completion)
            .finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RequestLine<'a> {
    kind: RequestKind,
    verb: &'a [u8],
    args: &'a [u8],
    message_id: Option<(usize, usize)>,
}

impl std::fmt::Debug for RequestLine<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut dbg = f.debug_struct("RequestLine");
        dbg.field("kind", &self.kind).field("verb", &self.verb);
        if self.kind == RequestKind::AuthInfo {
            dbg.field("args", &"[redacted]");
        } else {
            dbg.field("args", &self.args);
        }
        dbg.field("message_id", &self.message_id).finish()
    }
}

impl<'a> RequestLine<'a> {
    const fn empty() -> Self {
        Self {
            kind: RequestKind::Unknown,
            verb: &[],
            args: &[],
            message_id: None,
        }
    }

    #[must_use]
    fn parse_body(bytes: &'a [u8]) -> Self {
        let split = memchr::memchr2(b' ', b'\t', bytes).unwrap_or(bytes.len());
        Self::from_body_and_split(bytes, split)
    }

    #[must_use]
    fn from_body_and_split(bytes: &'a [u8], split: usize) -> Self {
        let verb = &bytes[..split];
        let args = if split < bytes.len() {
            &bytes[split + 1..]
        } else {
            &[]
        };
        let kind = classify_request_kind(verb, args);
        // A known keyword and a validated message-ID already exclude control
        // bytes. Only scan fields whose grammar has not established this yet.
        if kind == RequestKind::Unknown && verb.iter().copied().any(is_forbidden_argument_octet) {
            return Self::empty();
        }
        let start = argument_start(args);
        let arguments = &args[start..];
        if arguments.len() > MAX_COMMAND_ARG_OCTETS {
            return Self::empty();
        }
        let message_id = find_message_id(kind, args, start);
        if message_id.is_none_or(|(id_start, _)| id_start != start)
            && (bytes.last().is_some_and(|&byte| is_nntp_ws(byte))
                || has_forbidden_octet(arguments))
            && !valid_credential_arguments(kind, arguments)
        {
            return Self::empty();
        }
        Self {
            kind,
            verb,
            args,
            message_id,
        }
    }

    /// Parse a single wire line already split at its first `\n`, requiring its final CRLF.
    ///
    /// Because the line reader guarantees no earlier `\n` exists, this validates
    /// the trailing `\r\n`, rejects embedded `\r`/`\0`, and finds the verb
    /// separator in one pass.
    #[must_use]
    pub(crate) fn parse_wire(line: &'a [u8]) -> Self {
        let Some(bytes) = super::single_line::line_content(line) else {
            return Self::empty();
        };
        let Some(split) = super::byte_scan::scan_command_line(bytes) else {
            return Self::empty();
        };
        Self::from_body_and_split(bytes, split)
    }

    #[must_use]
    pub(crate) fn parse(line: &'a [u8]) -> Self {
        let bytes = super::single_line::line_content(line).unwrap_or(line);
        if bytes.len() > MAX_COMMAND_LINE_OCTETS - 2 {
            return Self::empty();
        }
        Self::parse_body(bytes)
    }

    #[must_use]
    pub(crate) const fn kind(&self) -> RequestKind {
        self.kind
    }

    #[must_use]
    pub(crate) const fn verb(&self) -> &'a [u8] {
        self.verb
    }

    #[must_use]
    pub(crate) const fn args(&self) -> &'a [u8] {
        self.args
    }

    #[must_use]
    #[cfg(test)]
    pub fn message_id(&self) -> Option<&str> {
        let (start, end) = self.message_id?;
        std::str::from_utf8(&self.args[start..end]).ok()
    }

    #[must_use]
    #[cfg(test)]
    pub fn message_id_value(&self) -> Option<MessageId<'a>> {
        let (start, end) = self.message_id?;
        MessageId::from_borrowed(std::str::from_utf8(&self.args[start..end]).ok()?).ok()
    }

    #[must_use]
    const fn message_id_span(&self) -> Option<(usize, usize)> {
        self.message_id
    }

    #[must_use]
    pub(crate) const fn is_pipelineable(&self) -> bool {
        matches!(
            route_class(self.kind, self.message_id.is_some()),
            RequestRouteClass::ArticleByMessageId
        )
    }

    #[must_use]
    #[cfg(test)]
    pub const fn route_class(&self) -> RequestRouteClass {
        route_class(self.kind, self.message_id.is_some())
    }
}

impl RequestContext {
    /// Copy a request before response completion for an independent background probe.
    ///
    /// Request contexts intentionally do not implement `Clone`: cloning a
    /// completed backend response used to silently discard its payload. The
    /// narrow operation below makes its pre-completion-only contract explicit.
    pub(crate) fn clone_for_background_probe(&self) -> Self {
        debug_assert!(
            self.completion.is_none(),
            "background probes must copy requests before response completion"
        );
        Self {
            kind: self.kind,
            verb: self.verb.clone(),
            args: self.args.clone(),
            message_id: self.message_id,
            cache_status: self.cache_status,
            cache_entry: self.cache_entry,
            completion: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestCacheEntryMetadata {
    status: StatusCode,
    availability: RequestCacheAvailability,
    tier: RequestCacheTier,
    timestamp: RequestCacheTimestampMillis,
    payload_kind: RequestCachePayloadKind,
}

impl RequestCacheEntryMetadata {
    #[must_use]
    pub(crate) const fn new(
        status: StatusCode,
        availability: RequestCacheAvailability,
        tier: RequestCacheTier,
        timestamp: RequestCacheTimestampMillis,
        payload_kind: RequestCachePayloadKind,
    ) -> Self {
        Self {
            status,
            availability,
            tier,
            timestamp,
            payload_kind,
        }
    }

    #[must_use]
    pub(crate) const fn status(self) -> StatusCode {
        self.status
    }

    #[must_use]
    pub(crate) const fn availability(self) -> RequestCacheAvailability {
        self.availability
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn tier(self) -> RequestCacheTier {
        self.tier
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn timestamp(self) -> RequestCacheTimestampMillis {
        self.timestamp
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn payload_kind(self) -> RequestCachePayloadKind {
        self.payload_kind
    }
}

impl RequestContext {
    /// Parse one complete client command line.
    ///
    /// Returns `None` for an empty line, one with embedded CR/LF/NUL or invalid
    /// trailing line endings, arguments exceeding `MAX_COMMAND_ARG_OCTETS`
    /// (separator whitespace after the keyword excluded), arguments that
    /// violate the command grammar (trailing whitespace, C0 controls other than
    /// TAB, or DEL, except for free-form `AUTHINFO USER`/`PASS` credentials), or
    /// a wire line exceeding `MAX_COMMAND_LINE_OCTETS` including CRLF. Command
    /// verbs are classified case-insensitively; unrecognized verbs become
    /// [`RequestKind::Unknown`].
    #[must_use]
    pub fn parse(line: &[u8]) -> Option<Self> {
        let line = RequestLine::parse(line);
        (!line.verb().is_empty()).then(|| Self::from_request_line(line))
    }

    #[must_use]
    pub(crate) fn from_request_line(line: RequestLine<'_>) -> Self {
        Self::from_parts(
            line.kind(),
            SmallVec::from_slice(line.verb()),
            SmallVec::from_slice(line.args()),
            line.message_id_span(),
        )
    }

    /// Reset this context in place from one complete client command line,
    /// reusing existing `SmallVec` allocations and clearing completion/cache state.
    ///
    /// Returns `false` when `line` is empty or exceeds `MAX_COMMAND_LINE_OCTETS`.
    #[cfg(test)]
    pub(crate) fn reset_from_line(&mut self, line: &[u8]) -> bool {
        let parsed = RequestLine::parse(line);
        if parsed.verb().is_empty() {
            return false;
        }

        self.reset_from_parsed_line(parsed);
        true
    }

    /// Reset this context in place from an already parsed [`RequestLine`],
    /// reusing existing `SmallVec` allocations and clearing completion/cache state.
    pub(crate) fn reset_from_parsed_line(&mut self, line: RequestLine<'_>) {
        self.kind = line.kind();
        self.verb.clear();
        self.verb.extend_from_slice(line.verb());
        self.args.clear();
        self.args.extend_from_slice(line.args());
        self.message_id = line.message_id_span();
        self.cache_status = None;
        self.cache_entry = None;
        self.completion = None;
    }

    #[must_use]
    pub(crate) fn from_verb_args(verb: &[u8], args: &[u8]) -> Self {
        let verb = SmallVec::from_slice(verb);
        let args = SmallVec::from_slice(args);
        let kind = classify_request_kind(&verb, &args);
        let message_id = find_message_id(kind, &args, argument_start(&args));

        Self::from_parts(kind, verb, args, message_id)
    }

    #[must_use]
    pub(crate) fn from_verb_arg_slices(verb: &[u8], args: &[&[u8]]) -> Self {
        let verb = SmallVec::from_slice(verb);
        let arg_len = args.iter().map(|part| part.len()).sum();
        let mut joined_args =
            SmallVec::<[u8; REQUEST_ARGS_INLINE_CAPACITY]>::with_capacity(arg_len);
        for part in args {
            joined_args.extend_from_slice(part);
        }
        let kind = classify_request_kind(&verb, &joined_args);
        let message_id = find_message_id(kind, &joined_args, argument_start(&joined_args));

        Self::from_parts(kind, verb, joined_args, message_id)
    }

    const fn from_parts(
        kind: RequestKind,
        verb: SmallVec<[u8; 16]>,
        args: SmallVec<[u8; REQUEST_ARGS_INLINE_CAPACITY]>,
        message_id: Option<(usize, usize)>,
    ) -> Self {
        Self {
            kind,
            verb,
            args,
            message_id,
            cache_status: None,
            cache_entry: None,
            completion: None,
        }
    }

    /// Return the classified command kind.
    #[inline]
    #[must_use]
    pub const fn kind(&self) -> RequestKind {
        self.kind
    }

    /// Return the backend that completed this request, if any.
    #[inline]
    #[must_use]
    pub const fn backend_id(&self) -> Option<BackendId> {
        match self.completion {
            Some(RequestCompletion::Backend { backend_id, .. }) => Some(backend_id),
            _ => None,
        }
    }

    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn cache_status(&self) -> Option<RequestCacheStatus> {
        self.cache_status
    }

    #[inline]
    #[must_use]
    pub(crate) const fn cache_availability(&self) -> Option<RequestCacheAvailability> {
        match self.cache_entry {
            Some(entry) => Some(entry.availability()),
            None => None,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn cache_records_backend_has_article(&self, backend_id: BackendId) -> bool {
        self.cache_availability()
            .is_some_and(|availability| availability.backend_has_article(backend_id))
    }

    /// Return the cached response status, if cache metadata was recorded.
    #[inline]
    #[must_use]
    pub const fn cache_entry_status(&self) -> Option<StatusCode> {
        match self.cache_entry {
            Some(entry) => Some(entry.status()),
            None => None,
        }
    }

    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn cache_entry_tier(&self) -> Option<RequestCacheTier> {
        match self.cache_entry {
            Some(entry) => Some(entry.tier()),
            None => None,
        }
    }

    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn cache_entry_timestamp(&self) -> Option<RequestCacheTimestampMillis> {
        match self.cache_entry {
            Some(entry) => Some(entry.timestamp()),
            None => None,
        }
    }

    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn cache_payload_kind(&self) -> Option<RequestCachePayloadKind> {
        match self.cache_entry {
            Some(entry) => Some(entry.payload_kind()),
            None => None,
        }
    }

    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn cache_entry_metadata(&self) -> Option<RequestCacheEntryMetadata> {
        self.cache_entry
    }

    #[inline]
    pub(crate) const fn record_cache_status(&mut self, status: RequestCacheStatus) {
        self.cache_status = Some(status);
    }

    #[inline]
    pub(crate) const fn record_cache_entry_metadata(
        &mut self,
        metadata: RequestCacheEntryMetadata,
    ) {
        self.cache_entry = Some(metadata);
    }

    /// Return the response status recorded at completion, if any.
    #[inline]
    #[must_use]
    pub const fn response_status(&self) -> Option<StatusCode> {
        match self.completion {
            Some(RequestCompletion::Local { response })
            | Some(RequestCompletion::Cache { response })
            | Some(RequestCompletion::Backend { response, .. }) => Some(response.status),
            None => None,
        }
    }

    /// Return the complete response length recorded at completion, if any.
    #[inline]
    #[must_use]
    pub const fn response_wire_len(&self) -> Option<ResponseWireLen> {
        match self.completion {
            Some(RequestCompletion::Local { response })
            | Some(RequestCompletion::Cache { response })
            | Some(RequestCompletion::Backend { response, .. }) => Some(response.wire_len),
            None => None,
        }
    }

    #[inline]
    #[must_use]
    pub(crate) const fn response_metadata(&self) -> Option<RequestResponseMetadata> {
        match self.completion {
            Some(RequestCompletion::Local { response })
            | Some(RequestCompletion::Cache { response })
            | Some(RequestCompletion::Backend { response, .. }) => Some(response),
            None => None,
        }
    }

    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn response_payload_len(&self) -> Option<ResponsePayloadLen> {
        match &self.completion {
            Some(RequestCompletion::Backend {
                payload: Some(response),
                ..
            }) => Some(ResponsePayloadLen::new(response.len())),
            _ => None,
        }
    }

    #[inline]
    #[cfg(test)]
    pub(crate) fn complete_backend_response(
        &mut self,
        backend_id: BackendId,
        status: StatusCode,
        response: crate::pool::ChunkedResponse,
    ) {
        self.completion = Some(RequestCompletion::Backend {
            backend_id,
            response: RequestResponseMetadata::new(status, response.len().into()),
            payload: Some(Box::new(response)),
        });
    }

    #[inline]
    #[cfg(test)]
    #[must_use]
    pub(crate) fn response_payload(&self) -> Option<&crate::pool::ChunkedResponse> {
        match &self.completion {
            Some(RequestCompletion::Backend {
                payload: Some(response),
                ..
            }) => Some(response.as_ref()),
            _ => None,
        }
    }

    #[inline]
    #[cfg(test)]
    #[must_use]
    pub(crate) fn response_payload_eq(&self, expected: &[u8]) -> Option<bool> {
        let response = self.response_payload()?;
        if response.len() != expected.len() {
            return Some(false);
        }

        let mut offset = 0;
        Some(response.iter_chunks().all(|chunk| {
            let end = offset + chunk.len();
            let matches = expected
                .get(offset..end)
                .is_some_and(|expected_chunk| expected_chunk == chunk);
            offset = end;
            matches
        }))
    }

    #[inline]
    pub(crate) fn record_backend_response(
        &mut self,
        backend_id: BackendId,
        response: RequestResponseMetadata,
    ) {
        self.completion = Some(RequestCompletion::Backend {
            backend_id,
            response,
            payload: None,
        });
    }

    #[inline]
    pub(crate) fn record_cache_response(&mut self, response: RequestResponseMetadata) {
        self.cache_status = Some(RequestCacheStatus::Hit);
        self.completion = Some(RequestCompletion::Cache { response });
    }

    #[inline]
    pub(crate) fn record_local_response(&mut self, response: RequestResponseMetadata) {
        self.completion = Some(RequestCompletion::Local { response });
    }

    /// Return the command verb as stored on the NNTP wire, without `CRLF`.
    #[inline]
    #[must_use]
    pub fn verb(&self) -> &[u8] {
        &self.verb
    }

    /// Return the command arguments as stored on the NNTP wire.
    #[inline]
    #[must_use]
    pub fn args(&self) -> &[u8] {
        &self.args
    }

    /// Return the message ID argument when this request has one.
    #[inline]
    #[must_use]
    pub fn message_id(&self) -> Option<&str> {
        let (start, end) = self.message_id?;
        // SAFETY: `self.args` and `self.message_id` are private fields only set by
        // `RequestContext` parse/reset methods, which validate the `start..end` span
        // via `MessageId::is_valid_bytes` (admitting only US-ASCII 0x21..=0x7e).
        Some(unsafe { std::str::from_utf8_unchecked(&self.args[start..end]) })
    }

    /// Return the validated message ID argument when this request has one.
    #[inline]
    #[must_use]
    pub fn message_id_value(&self) -> Option<MessageId<'_>> {
        self.message_id().map(MessageId::from_validated)
    }

    /// Return whether this request contains a syntactically valid message ID.
    #[must_use]
    pub const fn has_message_id(&self) -> bool {
        self.message_id.is_some()
    }

    /// Return whether this is a `STAT` request.
    #[must_use]
    pub const fn is_stat(&self) -> bool {
        matches!(self.kind, RequestKind::Stat)
    }

    /// Return whether this is a `HEAD` request.
    #[must_use]
    pub const fn is_head(&self) -> bool {
        matches!(self.kind, RequestKind::Head)
    }

    /// Return whether this is an unknown extension command.
    #[must_use]
    pub const fn is_unknown_extension(&self) -> bool {
        matches!(self.kind, RequestKind::Unknown)
    }

    /// Return the route category selected for this request.
    #[must_use]
    pub const fn route_class(&self) -> RequestRouteClass {
        route_class(self.kind, self.message_id.is_some())
    }

    /// Return whether the request can use the article pipeline fast path.
    #[must_use]
    pub const fn is_pipelineable(&self) -> bool {
        matches!(self.route_class(), RequestRouteClass::ArticleByMessageId)
    }

    /// Return whether the request preserves any selected newsgroup and article cursor.
    ///
    /// Per RFC 3977 §6.2.1.2, `ARTICLE`, `BODY`, `HEAD`, and `STAT` by `<message-id>`
    /// must not alter the currently selected newsgroup or current article number.
    /// `LIST`, `DATE`, and `HELP` are read-only server commands that likewise leave
    /// group and cursor state untouched.
    #[must_use]
    pub const fn is_cursor_preserving_pooled(&self) -> bool {
        match self.kind {
            RequestKind::Article | RequestKind::Body | RequestKind::Head | RequestKind::Stat => {
                self.message_id.is_some()
            }
            RequestKind::List | RequestKind::Date | RequestKind::Help => true,
            _ => false,
        }
    }

    /// Return whether the request may transfer a large article payload.
    #[must_use]
    pub const fn is_large_transfer(&self) -> bool {
        matches!(self.kind, RequestKind::Article | RequestKind::Body) && self.message_id.is_some()
    }

    /// Return the request's serialized wire length, including `CRLF`.
    #[must_use]
    pub fn request_wire_len(&self) -> RequestWireLen {
        (self.verb.len() + usize::from(!self.args.is_empty()) + self.args.len() + 2).into()
    }

    /// Serialize the request's NNTP wire bytes into `dst` and return the bytes written.
    ///
    /// # Panics
    /// Panics if `dst` is smaller than `self.request_wire_len().get()`.
    pub(crate) fn write_wire_into(&self, dst: &mut [u8]) -> usize {
        let wire_len = self.request_wire_len().get();
        assert!(
            dst.len() >= wire_len,
            "destination slice too small for serialized request: {} < {wire_len}",
            dst.len()
        );
        let verb = self.verb();
        dst[..verb.len()].copy_from_slice(verb);
        let mut offset = verb.len();
        let args = self.args();
        if !args.is_empty() {
            dst[offset] = b' ';
            offset += 1;
            dst[offset..offset + args.len()].copy_from_slice(args);
            offset += args.len();
        }
        dst[offset..offset + 2].copy_from_slice(b"\r\n");
        wire_len
    }

    /// Write the typed request as NNTP wire bytes, coalescing typical commands
    /// onto a stack buffer so the backend write stays a single `write_all`.
    ///
    /// # Errors
    /// Returns any I/O error from writing the request bytes to `writer`.
    pub async fn write_wire_to<W>(&self, writer: &mut W) -> std::io::Result<()>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        const STACK_WIRE_BUF_LEN: usize = 512;

        let wire_len = self.request_wire_len().get();
        if wire_len <= STACK_WIRE_BUF_LEN {
            let mut buf = [0u8; STACK_WIRE_BUF_LEN];
            let written = self.write_wire_into(&mut buf);
            return tokio::io::AsyncWriteExt::write_all(writer, &buf[..written]).await;
        }

        use std::io::IoSlice;

        if self.args().is_empty() {
            let mut slices = [IoSlice::new(self.verb()), IoSlice::new(b"\r\n")];
            crate::io_util::write_all_vectored(writer, &mut slices).await
        } else {
            let mut slices = [
                IoSlice::new(self.verb()),
                IoSlice::new(b" "),
                IoSlice::new(self.args()),
                IoSlice::new(b"\r\n"),
            ];
            crate::io_util::write_all_vectored(writer, &mut slices).await
        }
    }

    /// Send a request through a buffered transport before waiting for its response.
    ///
    /// # Errors
    /// Returns any I/O error from writing or flushing the request.
    pub(crate) async fn send_to<W>(&self, writer: &mut W) -> std::io::Result<()>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        self.write_wire_to(writer).await?;
        tokio::io::AsyncWriteExt::flush(writer).await
    }

    /// Return whether this request/status pair carries a multiline response body.
    ///
    /// RFC 3977 defines multiline responses per command, not by status code
    /// alone. For example, `211` is single-line for `GROUP` and multiline for
    /// `LISTGROUP`.
    #[must_use]
    pub fn has_response_body(&self, status: StatusCode) -> bool {
        request_kind_has_response_body(self.kind, status)
    }
}

#[must_use]
pub(crate) fn request_kind_has_response_body(kind: RequestKind, status: StatusCode) -> bool {
    let code = status.as_u16();
    if status.is_error() {
        return false;
    }

    matches!(
        (kind, code),
        (RequestKind::Article, 220)
            | (RequestKind::Head, 221)
            | (RequestKind::Body, 222)
            | (RequestKind::ListGroup, 211)
            | (RequestKind::Help, 100)
            | (RequestKind::Capabilities, 101)
            | (RequestKind::List, 215)
            | (RequestKind::Over | RequestKind::Xover, 224)
            | (RequestKind::Hdr, 225)
            | (RequestKind::Xhdr, 221 | 225)
            | (RequestKind::NewNews, 230)
            | (RequestKind::NewGroups, 231)
    ) || matches!(kind, RequestKind::Unknown) && status_implies_response_body(code)
}

const fn is_nntp_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

const fn route_class(kind: RequestKind, has_message_id: bool) -> RequestRouteClass {
    match kind {
        RequestKind::Capabilities | RequestKind::Quit | RequestKind::AuthInfo => {
            RequestRouteClass::Local
        }
        RequestKind::Post
        | RequestKind::Ihave
        | RequestKind::Check
        | RequestKind::TakeThis
        | RequestKind::StartTls
        | RequestKind::Compress => RequestRouteClass::Reject,
        RequestKind::Article | RequestKind::Body | RequestKind::Head | RequestKind::Stat
            if has_message_id =>
        {
            RequestRouteClass::ArticleByMessageId
        }
        RequestKind::Article
        | RequestKind::Body
        | RequestKind::Head
        | RequestKind::Stat
        | RequestKind::Group
        | RequestKind::ListGroup
        | RequestKind::Last
        | RequestKind::Next
        | RequestKind::Mode
        | RequestKind::Over
        | RequestKind::Xover
        | RequestKind::Hdr
        | RequestKind::Xhdr
        | RequestKind::Unknown => RequestRouteClass::Stateful,
        RequestKind::List
        | RequestKind::Date
        | RequestKind::Help
        | RequestKind::NewGroups
        | RequestKind::NewNews => RequestRouteClass::Stateless,
    }
}

const fn classify_request_kind(verb: &[u8], args: &[u8]) -> RequestKind {
    let kind = classify_verb(verb);
    if matches!(kind, RequestKind::Unknown)
        && eq_ignore_ascii_case_const(verb, b"XFEATURE")
        && first_token_eq_ignore_ascii_case_const(args, b"COMPRESS")
    {
        return RequestKind::Compress;
    }
    kind
}

const fn first_token_eq_ignore_ascii_case_const(bytes: &[u8], token: &[u8]) -> bool {
    let mut start = 0;
    while start < bytes.len() && is_nntp_ws(bytes[start]) {
        start += 1;
    }
    let mut end = start;
    while end < bytes.len() && !is_nntp_ws(bytes[end]) {
        end += 1;
    }
    if end - start != token.len() {
        return false;
    }
    let mut index = 0;
    while index < token.len() {
        if ascii_upper(bytes[start + index]) != ascii_upper(token[index]) {
            return false;
        }
        index += 1;
    }
    true
}

const fn classify_verb(verb: &[u8]) -> RequestKind {
    macro_rules! classify_verbs {
        ($verb:expr; $($len:literal => { $($lit:literal => $kind:expr),+ $(,)? }),+ $(,)?) => {{
            match $verb.len() {
                $(
                    $len => {
                        $(
                            const _: [(); $len] = [(); $lit.len()];
                        )+
                        $(
                            if eq_ignore_ascii_case_const($verb, $lit) {
                                $kind
                            } else
                        )+
                        {
                            RequestKind::Unknown
                        }
                    }
                )+
                _ => RequestKind::Unknown,
            }
        }};
    }

    classify_verbs!(verb;
        3 => {
            b"HDR" => RequestKind::Hdr,
        },
        4 => {
            b"BODY" => RequestKind::Body,
            b"DATE" => RequestKind::Date,
            b"HEAD" => RequestKind::Head,
            b"HELP" => RequestKind::Help,
            b"LAST" => RequestKind::Last,
            b"LIST" => RequestKind::List,
            b"MODE" => RequestKind::Mode,
            b"NEXT" => RequestKind::Next,
            b"OVER" => RequestKind::Over,
            b"POST" => RequestKind::Post,
            b"QUIT" => RequestKind::Quit,
            b"STAT" => RequestKind::Stat,
            b"XHDR" => RequestKind::Xhdr,
        },
        5 => {
            b"CHECK" => RequestKind::Check,
            b"GROUP" => RequestKind::Group,
            b"IHAVE" => RequestKind::Ihave,
            b"XOVER" => RequestKind::Xover,
        },
        7 => {
            b"ARTICLE" => RequestKind::Article,
            b"NEWNEWS" => RequestKind::NewNews,
        },
        8 => {
            b"AUTHINFO" => RequestKind::AuthInfo,
            b"COMPRESS" => RequestKind::Compress,
            b"STARTTLS" => RequestKind::StartTls,
            b"TAKETHIS" => RequestKind::TakeThis,
        },
        9 => {
            b"LISTGROUP" => RequestKind::ListGroup,
            b"NEWGROUPS" => RequestKind::NewGroups,
        },
        12 => {
            b"CAPABILITIES" => RequestKind::Capabilities,
        },
    )
}

const fn eq_ignore_ascii_case_const(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    let mut index = 0;
    while index < left.len() {
        if ascii_upper(left[index]) != ascii_upper(right[index]) {
            return false;
        }
        index += 1;
    }

    true
}

const fn ascii_upper(byte: u8) -> u8 {
    match byte {
        b'a'..=b'z' => byte - 32,
        _ => byte,
    }
}

const fn is_forbidden_argument_octet(byte: u8) -> bool {
    // Non-short-circuit comparisons let LLVM vectorize the block scanner.
    ((byte < b' ') & (byte != b'\t')) | (byte == 0x7f)
}

// Fixed-width comparisons allow the compiler to check ordinary arguments
// in parallel. Overlap the last block to avoid a second scalar pass.
#[inline]
fn has_forbidden_octet(bytes: &[u8]) -> bool {
    #[inline]
    fn invalid(block: &[u8; 8]) -> bool {
        block
            .iter()
            .fold(false, |bad, &b| bad | is_forbidden_argument_octet(b))
    }
    let Some(last) = bytes.last_chunk::<8>() else {
        return bytes.iter().copied().any(is_forbidden_argument_octet);
    };
    let (blocks, _) = bytes[..bytes.len() - 1].as_chunks::<8>();
    blocks.iter().any(invalid) || invalid(last)
}

/// RFC 4643 B-CHAR permits trailing spaces and all bytes except NUL, CR and LF.
/// Check this exception only when the ordinary token grammar failed.
fn valid_credential_arguments(kind: RequestKind, args: &[u8]) -> bool {
    kind == RequestKind::AuthInfo
        && (first_token_eq_ignore_ascii_case_const(args, b"USER")
            || first_token_eq_ignore_ascii_case_const(args, b"PASS"))
        && memchr::memchr3(b'\r', b'\n', 0, args).is_none()
}

fn argument_start(args: &[u8]) -> usize {
    args.iter()
        .position(|&byte| !is_nntp_ws(byte))
        .unwrap_or(args.len())
}

/// Only expose a message-ID in a position defined by the command grammar.
fn find_message_id(kind: RequestKind, args: &[u8], start: usize) -> Option<(usize, usize)> {
    let start = match kind {
        RequestKind::Article
        | RequestKind::Body
        | RequestKind::Head
        | RequestKind::Stat
        | RequestKind::Over
        | RequestKind::Xover
        | RequestKind::Ihave
        | RequestKind::Check
        | RequestKind::TakeThis => start,
        RequestKind::Hdr | RequestKind::Xhdr if args.last() == Some(&b'>') => {
            let sep = start + memchr::memchr2(b' ', b'\t', &args[start..])?;
            sep + args[sep..].iter().position(|&byte| !is_nntp_ws(byte))?
        }
        _ => return None,
    };
    MessageId::is_valid_bytes(&args[start..]).then_some((start, args.len()))
}

const fn status_implies_response_body(code: u16) -> bool {
    matches!(
        code,
        codes::HELP_TEXT
            | codes::CAPABILITY_LIST
            | codes::INFORMATION_FOLLOWS
            | 218 // XINDEX (RFC 2980 §2.7)
            | codes::ARTICLE_FOLLOWS
            | codes::HEAD_FOLLOWS
            | codes::BODY_FOLLOWS
            | codes::OVERVIEW_FOLLOWS
            | codes::HEADERS_FOLLOW
            | codes::NEW_ARTICLES_FOLLOW
            | codes::NEW_GROUPS_FOLLOW
            | 282
            | 288
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use proptest::prelude::*;
    use std::io::IoSlice;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::AsyncWrite;

    #[derive(Clone, Copy)]
    enum WriteFault {
        Error(std::io::ErrorKind),
        Zero,
    }

    enum PollPhase {
        Yield,
        Ready,
    }

    struct FragmentedWriter {
        bytes: Vec<u8>,
        width: usize,
        failure: Option<(usize, WriteFault)>,
        flush_error: Option<std::io::ErrorKind>,
        flushes: usize,
        phase: PollPhase,
    }

    impl FragmentedWriter {
        fn new(width: usize) -> Self {
            Self {
                bytes: Vec::new(),
                width,
                failure: None,
                flush_error: None,
                flushes: 0,
                phase: PollPhase::Yield,
            }
        }

        fn poll_capacity(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<usize>> {
            match self.phase {
                PollPhase::Yield => {
                    self.phase = PollPhase::Ready;
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                PollPhase::Ready => self.phase = PollPhase::Yield,
            }
            let capacity = match self.failure {
                Some((at, fault)) if self.bytes.len() == at => {
                    return Poll::Ready(match fault {
                        WriteFault::Error(kind) => Err(kind.into()),
                        WriteFault::Zero => Ok(0),
                    });
                }
                Some((at, _)) => self.width.min(at - self.bytes.len()),
                None => self.width,
            };
            Poll::Ready(Ok(capacity))
        }
    }

    impl AsyncWrite for FragmentedWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let written = std::task::ready!(self.poll_capacity(cx))?.min(buf.len());
            self.bytes.extend_from_slice(&buf[..written]);
            Poll::Ready(Ok(written))
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<std::io::Result<usize>> {
            let capacity = std::task::ready!(self.poll_capacity(cx))?;
            let mut written = 0;
            for buf in bufs {
                let take = (capacity - written).min(buf.len());
                self.bytes.extend_from_slice(&buf[..take]);
                written += take;
                if written == capacity {
                    break;
                }
            }
            Poll::Ready(Ok(written))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            if let PollPhase::Yield = self.phase {
                self.phase = PollPhase::Ready;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.phase = PollPhase::Yield;
            self.flushes += 1;
            Poll::Ready(self.flush_error.map_or(Ok(()), |kind| Err(kind.into())))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    proptest! {
        #[test]
        fn prop_send_to_preserves_requests_across_short_writes(
            verb in prop_oneof![Just("DATE"), Just("QUIT"), Just("BODY"), Just("AUTHINFO")],
            args in "[a-zA-Z0-9 <>@._-]{0,120}",
            width in 1usize..32,
        ) {
            let request = RequestContext::from_verb_args(verb.as_bytes(), args.as_bytes());
            let expected = if args.is_empty() { format!("{verb}\r\n") } else { format!("{verb} {args}\r\n") };
            let mut writer = FragmentedWriter::new(width);
            block_on(request.send_to(&mut writer)).unwrap();
            prop_assert_eq!(writer.bytes, expected.as_bytes());
            prop_assert_eq!(writer.flushes, 1);
        }

        #[test]
        fn prop_send_to_stops_without_flushing_after_partial_write_failure(
            args in "[a-zA-Z0-9@._-]{0,120}",
            width in 1usize..32,
            offset in any::<usize>(),
        ) {
            let expected = if args.is_empty() { "BODY\r\n".to_string() } else { format!("BODY {args}\r\n") };
            let fail_at = offset % expected.len();
            let request = RequestContext::from_verb_args(b"BODY", args.as_bytes());
            for (fault, kind) in [
                (WriteFault::Error(std::io::ErrorKind::BrokenPipe), std::io::ErrorKind::BrokenPipe),
                (WriteFault::Error(std::io::ErrorKind::ConnectionReset), std::io::ErrorKind::ConnectionReset),
                (WriteFault::Zero, std::io::ErrorKind::WriteZero),
            ] {
                let mut writer = FragmentedWriter::new(width);
                writer.failure = Some((fail_at, fault));
                let error = block_on(request.send_to(&mut writer)).unwrap_err();
                prop_assert_eq!(error.kind(), kind);
                prop_assert_eq!(writer.bytes, &expected.as_bytes()[..fail_at]);
                prop_assert_eq!(writer.flushes, 0);
            }
        }

        #[test]
        fn prop_send_to_reports_flush_failure_after_the_complete_request(
            args in "[a-zA-Z0-9@._-]{0,120}",
            width in 1usize..32,
        ) {
            let request = RequestContext::from_verb_args(b"STAT", args.as_bytes());
            let expected = if args.is_empty() { "STAT\r\n".to_string() } else { format!("STAT {args}\r\n") };
            let mut writer = FragmentedWriter::new(width);
            writer.flush_error = Some(std::io::ErrorKind::ConnectionReset);
            let error = block_on(request.send_to(&mut writer)).unwrap_err();
            prop_assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
            prop_assert_eq!(writer.bytes, expected.as_bytes());
            prop_assert_eq!(writer.flushes, 1);
        }

        // Guards RFC 3977 §3.1/§9.8 framing regressions:
        // - extra separator SP/TAB used to count toward the 497-byte arg limit
        // - trailing SP/TAB was silently accepted on ordinary commands
        // - C0 controls and DEL were accepted on ordinary commands
        // - message_id() was extracted on non-ID commands (letting DATE/LIST/HELP hit 430 cache)
        #[test]
        fn prop_command_grammar_and_framing_oracle(
            verb in prop_oneof![
                Just("ARTICLE"), Just("BODY"), Just("HEAD"), Just("STAT"),
                Just("OVER"), Just("XOVER"), Just("HDR"), Just("XHDR"),
                Just("IHAVE"), Just("CHECK"), Just("TAKETHIS"),
                Just("DATE"), Just("LIST"), Just("HELP"), Just("GROUP"),
                Just("LISTGROUP"), Just("MODE"), Just("NEWGROUPS"), Just("NEWNEWS"),
                Just("CAPABILITIES"), Just("QUIT"), Just("POST"), Just("XFOO"),
            ],
            lowercase in any::<bool>(),
            sep in prop::collection::vec(prop_oneof![Just(b' '), Just(b'\t')], 1..=8),
            arg in prop_oneof![
                Just(Vec::new()),
                Just(b"<a@b>".to_vec()),
                Just(b"Subject <a@b>".to_vec()),
                prop::collection::vec(prop_oneof![
                    Just(b'x'), Just(b' '), Just(b'\t'),
                    Just(0x00), Just(0x01), Just(0x08), Just(0x0b),
                    Just(0x0c), Just(0x1f), Just(0x7f), Just(0xff),
                ], 1..=40),
            ],
            trailing in prop::collection::vec(prop_oneof![Just(b' '), Just(b'\t')], 0..=3),
            pad_to_limit in prop::sample::select(vec![0usize, MAX_COMMAND_ARG_OCTETS, MAX_COMMAND_ARG_OCTETS + 1]),
        ) {
            let verb_bytes: Vec<u8> = if lowercase {
                verb.to_ascii_lowercase().into_bytes()
            } else {
                verb.as_bytes().to_vec()
            };
            let body_arg = if pad_to_limit > 0 {
                vec![b'x'; pad_to_limit]
            } else {
                arg
            };
            let mut body = verb_bytes;
            if !body_arg.is_empty() || !trailing.is_empty() {
                body.extend_from_slice(&sep);
                body.extend_from_slice(&body_arg);
                body.extend_from_slice(&trailing);
            }
            let mut wire = body.clone();
            wire.extend_from_slice(b"\r\n");

            let parsed_wire = RequestLine::parse_wire(&wire);
            let parsed = RequestLine::parse(&wire);
            prop_assert_eq!(parsed_wire, parsed);

            let split = body
                .iter()
                .position(|&b| matches!(b, b' ' | b'\t'))
                .unwrap_or(body.len());
            let raw_args = if split < body.len() {
                &body[split + 1..]
            } else {
                &[]
            };
            let effective_args = match raw_args.iter().position(|&b| !matches!(b, b' ' | b'\t')) {
                Some(start) => &raw_args[start..],
                None => &[],
            };
            let has_trailing_ws = body.last().is_some_and(|&b| matches!(b, b' ' | b'\t'));
            let expected_valid = wire.len() <= MAX_COMMAND_LINE_OCTETS
                && effective_args.len() <= MAX_COMMAND_ARG_OCTETS
                && !has_trailing_ws
                && !effective_args
                    .iter()
                    .any(|&b| matches!(b, 0x00..=0x08 | 0x0a..=0x1f | 0x7f));
            prop_assert_eq!(!parsed_wire.verb().is_empty(), expected_valid, "wire={:?}", wire);

            if expected_valid {
                let defines_msg_id = matches!(
                    verb,
                    "ARTICLE" | "BODY" | "HEAD" | "STAT"
                        | "OVER" | "XOVER" | "HDR" | "XHDR"
                        | "IHAVE" | "CHECK" | "TAKETHIS"
                );
                if !defines_msg_id {
                    prop_assert_eq!(parsed_wire.message_id(), None, "wire={:?}", wire);
                    prop_assert!(!parsed_wire.is_pipelineable());
                } else if matches!(verb, "HDR" | "XHDR") {
                    let expected = (body_arg == b"Subject <a@b>").then_some("<a@b>");
                    prop_assert_eq!(parsed_wire.message_id(), expected, "wire={:?}", wire);
                } else if body_arg == b"<a@b>" {
                    prop_assert_eq!(parsed_wire.message_id(), Some("<a@b>"), "wire={:?}", wire);
                }
            }
        }

        // Guards RFC 4643 §4 B-CHAR credential rules: trailing SP/TAB, Unicode
        // spaces, C0 controls (except NUL/CR/LF), and raw 0x80..=0xff must survive
        // parsing on AUTHINFO USER/PASS, while NUL/CR/LF and non-USER/PASS C0 fail.
        #[test]
        fn prop_authinfo_preserves_credential_octets_and_rejects_nul_crlf(
            sub in prop_oneof![Just("USER"), Just("PASS"), Just("SASL")],
            sep1 in prop::collection::vec(prop_oneof![Just(b' '), Just(b'\t')], 1..=3),
            sep2 in prop::collection::vec(prop_oneof![Just(b' '), Just(b'\t')], 1..=3),
            cred in prop::collection::vec(prop_oneof![
                Just(b'a'), Just(b' '), Just(b'\t'),
                Just(0x00), Just(0x01), Just(0x0b), Just(0x0c),
                Just(0x0d), Just(0x0a), Just(0x7f), Just(0xc2), Just(0xa0), Just(0xff),
            ], 1..=24),
        ) {
            let mut wire = b"AUTHINFO".to_vec();
            wire.extend_from_slice(&sep1);
            wire.extend_from_slice(sub.as_bytes());
            wire.extend_from_slice(&sep2);
            wire.extend_from_slice(&cred);
            wire.extend_from_slice(b"\r\n");

            let parsed = RequestContext::parse(&wire);
            let has_nul_crlf = cred.iter().any(|&b| matches!(b, 0x00 | b'\r' | b'\n'));
            let has_ctrl_or_trail = cred.last().is_some_and(|&b| is_nntp_ws(b))
                || cred.iter().any(|&b| matches!(b, 0x01..=0x08 | 0x0b..=0x0c | 0x0e..=0x1f | 0x7f));
            let expected = !has_nul_crlf && (sub != "SASL" || !has_ctrl_or_trail);
            prop_assert_eq!(parsed.is_some(), expected, "wire={:?}", wire);
        }
    }

    #[derive(Default)]
    struct CountingWriter {
        bytes: Vec<u8>,
        writes: usize,
        vectored_writes: usize,
        flushes: usize,
    }

    impl AsyncWrite for CountingWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.writes += 1;
            self.bytes.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bufs: &[IoSlice<'_>],
        ) -> Poll<std::io::Result<usize>> {
            self.vectored_writes += 1;
            let len = bufs.iter().map(|buf| buf.len()).sum();
            for buf in bufs {
                self.bytes.extend_from_slice(buf);
            }
            Poll::Ready(Ok(len))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            self.flushes += 1;
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn wire(context: &RequestContext) -> Vec<u8> {
        let mut out = Vec::with_capacity(context.request_wire_len().get());
        block_on(context.write_wire_to(&mut out)).unwrap();
        out
    }

    fn request_context(line: &[u8]) -> RequestContext {
        RequestContext::parse(line).expect("valid request line")
    }

    #[test]
    fn typed_request_context_parses_message_id() {
        let ctx = request_context(b"ARTICLE <a@b>\r\n");
        assert_eq!(ctx.kind(), RequestKind::Article);
        assert_eq!(ctx.request_wire_len(), RequestWireLen::new(15));
        assert_eq!(ctx.message_id(), Some("<a@b>"));
        assert_eq!(ctx.cache_status(), None);
        assert_eq!(ctx.cache_availability(), None);
        assert_eq!(ctx.cache_entry_status(), None);
        assert_eq!(ctx.cache_entry_tier(), None);
        assert_eq!(ctx.cache_entry_timestamp(), None);
        assert_eq!(ctx.cache_payload_kind(), None);
        assert_eq!(ctx.backend_id(), None);
        assert_eq!(ctx.response_status(), None);
        assert_eq!(ctx.response_wire_len(), None);
        assert!(ctx.is_pipelineable());
        assert_eq!(wire(&ctx), b"ARTICLE <a@b>\r\n");
    }

    #[test]
    fn typed_request_context_uses_contiguous_write_up_to_512_and_vectored_above() {
        let with_args = request_context(b"ARTICLE <a@b>\r\n");
        let mut out = CountingWriter::default();
        block_on(with_args.write_wire_to(&mut out)).unwrap();
        assert_eq!(out.bytes, b"ARTICLE <a@b>\r\n");
        assert_eq!(out.writes, 1);
        assert_eq!(out.vectored_writes, 0);

        let no_args = request_context(b"DATE\r\n");
        let mut out = CountingWriter::default();
        block_on(no_args.write_wire_to(&mut out)).unwrap();
        assert_eq!(out.bytes, b"DATE\r\n");
        assert_eq!(out.writes, 1);
        assert_eq!(out.vectored_writes, 0);

        // Exact 512-byte boundary with args: "BODY " (5) + 505 args + "\r\n" (2) = 512
        let exact_args = vec![b'x'; 505];
        let exact_ctx = RequestContext::from_verb_args(b"BODY", &exact_args);
        assert_eq!(exact_ctx.request_wire_len().get(), 512);
        let mut exact_expected = b"BODY ".to_vec();
        exact_expected.extend_from_slice(&exact_args);
        exact_expected.extend_from_slice(b"\r\n");
        let mut out = CountingWriter::default();
        block_on(exact_ctx.write_wire_to(&mut out)).unwrap();
        assert_eq!(out.bytes, exact_expected);
        assert_eq!(out.writes, 1);
        assert_eq!(out.vectored_writes, 0);

        // Above 512 bytes with args falls back to write_all_vectored
        let long_args = vec![b'y'; 506];
        let long_ctx = RequestContext::from_verb_args(b"BODY", &long_args);
        assert_eq!(long_ctx.request_wire_len().get(), 513);
        let mut long_expected = b"BODY ".to_vec();
        long_expected.extend_from_slice(&long_args);
        long_expected.extend_from_slice(b"\r\n");
        let mut out = CountingWriter::default();
        block_on(long_ctx.write_wire_to(&mut out)).unwrap();
        assert_eq!(out.bytes, long_expected);
        assert_eq!(out.writes, 0);
        assert_eq!(out.vectored_writes, 1);

        // Above 512 bytes without args also falls back to write_all_vectored
        let long_verb = vec![b'Z'; 511];
        let long_no_args_ctx = RequestContext::from_verb_args(&long_verb, b"");
        assert_eq!(long_no_args_ctx.request_wire_len().get(), 513);
        let mut long_no_args_expected = long_verb;
        long_no_args_expected.extend_from_slice(b"\r\n");
        let mut out = CountingWriter::default();
        block_on(long_no_args_ctx.write_wire_to(&mut out)).unwrap();
        assert_eq!(out.bytes, long_no_args_expected);
        assert_eq!(out.writes, 0);
        assert_eq!(out.vectored_writes, 1);
    }

    #[test]
    fn background_probe_copy_is_explicitly_pre_completion_only() {
        let ctx = request_context(b"STAT <a@b>\r\n");
        let probe = ctx.clone_for_background_probe();

        assert_eq!(probe.kind(), ctx.kind());
        assert_eq!(wire(&probe), wire(&ctx));
        assert_eq!(probe.response_status(), None);
    }

    #[test]
    fn borrowed_request_line_parses_without_owning_bytes() {
        let bytes = b"ARTICLE <a@b>\r\n";
        let parsed = RequestLine::parse(bytes);

        assert_eq!(parsed.kind(), RequestKind::Article);
        assert_eq!(parsed.verb(), b"ARTICLE");
        assert_eq!(parsed.args(), b"<a@b>");
        assert_eq!(parsed.message_id(), Some("<a@b>"));
        assert_eq!(
            parsed.message_id_value(),
            Some(MessageId::from_borrowed("<a@b>").unwrap())
        );
        assert_eq!(parsed.route_class(), RequestRouteClass::ArticleByMessageId);
    }

    #[test]
    fn borrowed_request_line_requires_exact_message_id_argument() {
        let extra_token = RequestLine::parse(b"ARTICLE 123 <a@b>\r\n");
        let spaced = RequestLine::parse(b"ARTICLE   <a@b>\r\n");
        let trailing = RequestLine::parse(b"ARTICLE <a@b>  \r\n");

        assert_eq!(extra_token.message_id(), None);
        assert_eq!(extra_token.route_class(), RequestRouteClass::Stateful);

        assert_eq!(spaced.args(), b"  <a@b>");
        assert_eq!(spaced.message_id(), Some("<a@b>"));
        assert_eq!(spaced.route_class(), RequestRouteClass::ArticleByMessageId);

        assert_eq!(trailing.verb(), b"");
        assert_eq!(trailing.message_id(), None);
    }

    #[test]
    fn message_id_is_extracted_only_for_commands_that_define_one() {
        for line in [
            b"DATE <a@b>\r\n".as_slice(),
            b"LIST <a@b>\r\n".as_slice(),
            b"HELP <a@b>\r\n".as_slice(),
            b"GROUP <a@b>\r\n".as_slice(),
            b"LISTGROUP <a@b>\r\n".as_slice(),
            b"MODE <a@b>\r\n".as_slice(),
            b"NEWGROUPS <a@b>\r\n".as_slice(),
            b"NEWNEWS <a@b>\r\n".as_slice(),
            b"CAPABILITIES <a@b>\r\n".as_slice(),
            b"AUTHINFO USER <a@b>\r\n".as_slice(),
            b"POST <a@b>\r\n".as_slice(),
            b"XFOO <a@b>\r\n".as_slice(),
        ] {
            let parsed = RequestLine::parse(line);
            assert_eq!(
                parsed.message_id(),
                None,
                "unrelated command must not expose a message id: {line:?}"
            );
            assert!(!parsed.is_pipelineable(), "{line:?}");
        }

        for line in [
            b"ARTICLE <a@b>\r\n".as_slice(),
            b"BODY <a@b>\r\n".as_slice(),
            b"HEAD <a@b>\r\n".as_slice(),
            b"STAT <a@b>\r\n".as_slice(),
            b"OVER <a@b>\r\n".as_slice(),
            b"XOVER <a@b>\r\n".as_slice(),
            b"HDR Subject <a@b>\r\n".as_slice(),
            b"XHDR Subject <a@b>\r\n".as_slice(),
            b"IHAVE <a@b>\r\n".as_slice(),
            b"CHECK <a@b>\r\n".as_slice(),
            b"TAKETHIS <a@b>\r\n".as_slice(),
        ] {
            let parsed = RequestLine::parse(line);
            assert_eq!(
                parsed.message_id(),
                Some("<a@b>"),
                "command defining a message id must expose it: {line:?}"
            );
        }
    }

    #[test]
    fn message_id_extraction_rejects_ranges_and_extra_tokens() {
        for line in [
            b"ARTICLE 123\r\n".as_slice(),
            b"ARTICLE 123 <a@b>\r\n".as_slice(),
            b"OVER 1-10\r\n".as_slice(),
            b"HDR Subject 1-10\r\n".as_slice(),
            b"HDR <a@b> 1-10\r\n".as_slice(),
            b"HDR Subject <a@b> extra\r\n".as_slice(),
            b"STAT\r\n".as_slice(),
        ] {
            assert_eq!(RequestLine::parse(line).message_id(), None, "{line:?}");
        }
    }

    #[test]
    fn constructed_contexts_gate_message_ids_by_command_kind() {
        assert_eq!(
            RequestContext::from_verb_args(b"DATE", b"<a@b>").message_id(),
            None
        );
        assert_eq!(
            RequestContext::from_verb_args(b"ARTICLE", b"<a@b>").message_id(),
            Some("<a@b>")
        );
        assert_eq!(
            RequestContext::from_verb_args(b"HDR", b"Subject <a@b>").message_id(),
            Some("<a@b>")
        );
        assert_eq!(
            RequestContext::from_verb_arg_slices(
                b"AUTHINFO",
                &[b"USER ".as_slice(), b"<a@b>".as_slice()],
            )
            .message_id(),
            None
        );

        let date = request_context(b"DATE <a@b>\r\n");
        assert_eq!(date.kind(), RequestKind::Date);
        assert_eq!(date.message_id(), None);
        assert!(!date.has_message_id());
    }

    #[test]
    fn over_and_hdr_message_ids_stay_stateful_and_out_of_the_article_cache() {
        for line in [
            b"OVER <a@b>\r\n".as_slice(),
            b"HDR Subject <a@b>\r\n".as_slice(),
        ] {
            let ctx = request_context(line);
            assert_eq!(ctx.message_id(), Some("<a@b>"));
            assert_eq!(ctx.route_class(), RequestRouteClass::Stateful);
            assert!(!ctx.is_pipelineable());
            assert!(
                crate::command::CommandHandler::article_lookup_request(&ctx).is_none(),
                "{line:?} must not enter the ARTICLE cache"
            );
        }
    }

    #[test]
    fn argument_scanner_matches_the_grammar_at_every_block_offset() {
        for len in 0..=33 {
            let mut bytes = vec![b'a'; len];
            assert!(!has_forbidden_octet(&bytes));
            for index in 0..len {
                for byte in 0..=u8::MAX {
                    bytes[index] = byte;
                    assert_eq!(
                        has_forbidden_octet(&bytes),
                        matches!(byte, 0x00..=0x08 | 0x0a..=0x1f | 0x7f)
                    );
                }
                bytes[index] = b'a';
            }
        }
    }

    #[test]
    fn borrowed_request_line_accepts_tab_command_separator() {
        let parsed = RequestLine::parse(b"ARTICLE\t<a@b>\r\n");

        assert_eq!(parsed.kind(), RequestKind::Article);
        assert_eq!(parsed.args(), b"<a@b>");
        assert_eq!(parsed.message_id(), Some("<a@b>"));
        assert_eq!(parsed.route_class(), RequestRouteClass::ArticleByMessageId);
    }

    #[test]
    fn request_context_owns_borrowed_request_line() {
        let parsed = RequestLine::parse(b"BODY <a@b>\r\n");
        let ctx = RequestContext::from_request_line(parsed);

        assert_eq!(ctx.kind(), RequestKind::Body);
        assert_eq!(ctx.verb(), b"BODY");
        assert_eq!(ctx.args(), b"<a@b>");
        assert_eq!(ctx.message_id(), Some("<a@b>"));
        assert_eq!(ctx.request_wire_len(), RequestWireLen::new(12));
    }

    #[test]
    fn request_context_parses_wire_line_at_boundary() {
        let ctx = RequestContext::parse(b"BODY <a@b>\r\n").expect("valid request line");

        assert_eq!(ctx.kind(), RequestKind::Body);
        assert_eq!(ctx.verb(), b"BODY");
        assert_eq!(ctx.args(), b"<a@b>");
        assert_eq!(ctx.message_id(), Some("<a@b>"));
        assert_eq!(ctx.request_wire_len(), RequestWireLen::new(12));
    }

    #[test]
    fn request_context_parse_rejects_empty_request_lines() {
        assert!(RequestContext::parse(b"").is_none());
        assert!(RequestContext::parse(b"\r\n").is_none());
        assert!(RequestContext::parse(b"   \r\n").is_none());
    }

    #[test]
    fn request_context_parse_rejects_oversized_request_lines() {
        let mut line = b"ARTICLE <".to_vec();
        line.extend(std::iter::repeat_n(b'a', 496));
        line.extend_from_slice(b"@example.com>\r\n");

        assert_eq!(line.len(), 520);
        assert!(RequestContext::parse(&line).is_none());

        // Without CRLF, implicit CRLF pushes 511-byte line to 513 (> 512).
        assert!(RequestContext::parse(&vec![b'A'; MAX_COMMAND_LINE_OCTETS - 1]).is_none());
        assert!(RequestContext::parse(&vec![b'A'; MAX_COMMAND_LINE_OCTETS - 2]).is_some());

        // Args cap is 497 octets per RFC 3977 §3.1.
        let mut arg_ok = b"A ".to_vec();
        arg_ok.extend(std::iter::repeat_n(b'x', MAX_COMMAND_ARG_OCTETS));
        arg_ok.extend_from_slice(b"\r\n");
        assert!(RequestContext::parse(&arg_ok).is_some());

        let mut arg_too_long = b"A ".to_vec();
        arg_too_long.extend(std::iter::repeat_n(b'x', MAX_COMMAND_ARG_OCTETS + 1));
        arg_too_long.extend_from_slice(b"\r\n");
        assert!(RequestContext::parse(&arg_too_long).is_none());
    }

    #[test]
    fn request_context_parse_rejects_embedded_control_and_invalid_endings() {
        for invalid in [
            b"LIST\n".as_slice(),
            b"LIST\r".as_slice(),
            b"LIST\r\r\n".as_slice(),
            b"LIST\r\n\r\n".as_slice(),
            b"LIST\x00\r\n".as_slice(),
            b"ARTICLE\r<a@b>\r\n".as_slice(),
            b"ARTICLE\n<a@b>\r\n".as_slice(),
            b"AUTHINFO USER a\x00b\r\n".as_slice(),
        ] {
            assert!(
                RequestContext::parse(invalid).is_none(),
                "expected invalid request to be rejected: {invalid:?}"
            );
        }
    }

    #[tokio::test]
    async fn request_window_can_flush_once_after_all_writes() {
        use tokio::io::AsyncWriteExt;
        let mut writer = CountingWriter::default();
        for _ in 0..4 {
            RequestContext::parse(b"DATE\r\n")
                .unwrap()
                .write_wire_to(&mut writer)
                .await
                .unwrap();
        }
        writer.flush().await.unwrap();
        assert_eq!(writer.flushes, 1);
    }

    #[tokio::test]
    async fn compressed_request_is_visible_without_an_extra_flush() {
        use tokio::io::AsyncReadExt;
        let (writer, reader) = tokio::io::duplex(1024);
        let mut writer = crate::compression::DecompressStream::new(writer);
        let mut reader = crate::compression::DecompressStream::new(reader);
        let request = RequestContext::parse(b"DATE\r\n").unwrap();
        request.send_to(&mut writer).await.unwrap();
        let mut received = [0; 6];
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            reader.read_exact(&mut received),
        )
        .await
        .expect("request remained buffered in the compressor")
        .unwrap();
        assert_eq!(&received, b"DATE\r\n");
    }

    #[tokio::test]
    async fn request_context_writes_wire_bytes_without_command_buffer() {
        let ctx = request_context(b"BODY <a@b>\r\n");
        let mut out = Vec::new();

        ctx.write_wire_to(&mut out).await.unwrap();

        assert_eq!(out, b"BODY <a@b>\r\n");
    }

    #[test]
    fn write_wire_into_serializes_with_and_without_args() {
        let with_args = request_context(b"ARTICLE <msg@example.com>\r\n");
        let no_args = request_context(b"DATE\r\n");
        let mut buf = [0u8; 64];

        let len_with_args = with_args.write_wire_into(&mut buf);
        assert_eq!(len_with_args, b"ARTICLE <msg@example.com>\r\n".len());
        assert_eq!(&buf[..len_with_args], b"ARTICLE <msg@example.com>\r\n");

        let len_no_args = no_args.write_wire_into(&mut buf[len_with_args..]);
        assert_eq!(len_no_args, b"DATE\r\n".len());
        assert_eq!(
            &buf[..len_with_args + len_no_args],
            b"ARTICLE <msg@example.com>\r\nDATE\r\n"
        );
    }

    #[test]
    fn typed_request_context_parses_request_bytes() {
        let ctx = request_context(b"XFOO \xff\r\n");

        assert_eq!(ctx.kind(), RequestKind::Unknown);
        assert_eq!(ctx.verb(), b"XFOO");
        assert_eq!(ctx.args(), b"\xff");
        assert_eq!(ctx.route_class(), RequestRouteClass::Stateful);
        assert_eq!(wire(&ctx), b"XFOO \xff\r\n");
    }

    #[test]
    fn request_context_records_backend_response_when_known() {
        let mut ctx = request_context(b"STAT <a@b>\r\n");
        let backend_id = BackendId::from_index(2);
        let status = StatusCode::new(223);

        ctx.record_backend_response(
            backend_id,
            RequestResponseMetadata::new(status, ResponseWireLen::new(19)),
        );

        assert_eq!(ctx.backend_id(), Some(backend_id));
        assert_eq!(
            ctx.response_metadata(),
            Some(RequestResponseMetadata::new(
                status,
                ResponseWireLen::new(19)
            ))
        );
        assert_eq!(ctx.response_status(), Some(status));
        assert_eq!(ctx.response_wire_len(), Some(ResponseWireLen::new(19)));
        assert_eq!(wire(&ctx), b"STAT <a@b>\r\n");
    }

    #[test]
    fn request_context_compares_chunked_response_payload_without_flattening() {
        let mut ctx = request_context(b"STAT <a@b>\r\n");
        let backend_id = BackendId::from_index(2);
        let pool = crate::pool::BufferPool::for_tests();
        let mut response = crate::pool::ChunkedResponse::default();
        response.extend_from_slice(&pool, b"223 0 ");
        response.extend_from_slice(&pool, b"<a@b>\r\n");

        ctx.complete_backend_response(backend_id, StatusCode::new(223), response);

        assert_eq!(
            ctx.response_payload_len(),
            Some(ResponsePayloadLen::new(13))
        );
        assert_eq!(ctx.response_payload_eq(b"223 0 <a@b>\r\n"), Some(true));
        assert_eq!(ctx.response_payload_eq(b"223 0 <other>\r\n"), Some(false));
        assert_eq!(
            ctx.response_payload_eq(b"223 0 <a@b>\r\nextra"),
            Some(false)
        );
    }

    #[test]
    fn request_context_records_cache_status_when_known() {
        let mut ctx = request_context(b"BODY <a@b>\r\n");

        ctx.record_cache_status(RequestCacheStatus::PartialHit);

        assert_eq!(ctx.cache_status(), Some(RequestCacheStatus::PartialHit));
        assert_eq!(wire(&ctx), b"BODY <a@b>\r\n");
    }

    #[test]
    fn request_context_records_cache_entry_metadata_together() {
        let mut ctx = request_context(b"ARTICLE <a@b>\r\n");
        let status = StatusCode::new(430);
        let availability = RequestCacheAvailability::from_bits(0b0000_0010, 0b0000_0010);
        let tier = RequestCacheTier::new(2);
        let timestamp = RequestCacheTimestampMillis::new(123_456);
        let payload_kind = RequestCachePayloadKind::Missing;

        ctx.record_cache_entry_metadata(RequestCacheEntryMetadata::new(
            status,
            availability,
            tier,
            timestamp,
            payload_kind,
        ));

        assert_eq!(
            ctx.cache_entry_metadata(),
            Some(RequestCacheEntryMetadata::new(
                status,
                availability,
                tier,
                timestamp,
                payload_kind,
            ))
        );
        assert_eq!(ctx.cache_entry_status(), Some(status));
        assert_eq!(ctx.cache_availability(), Some(availability));
        assert_eq!(ctx.cache_entry_tier(), Some(tier));
        assert_eq!(ctx.cache_entry_timestamp(), Some(timestamp));
        assert_eq!(ctx.cache_payload_kind(), Some(payload_kind));
        assert_eq!(ctx.response_status(), None);
        assert_eq!(wire(&ctx), b"ARTICLE <a@b>\r\n");
    }

    #[test]
    fn request_context_detects_cached_backend_has_article() {
        let mut ctx = request_context(b"ARTICLE <a@b>\r\n");

        ctx.record_cache_entry_metadata(RequestCacheEntryMetadata::new(
            StatusCode::new(220),
            RequestCacheAvailability::from_bits(0b0000_0110, 0b0000_0010),
            RequestCacheTier::new(0),
            RequestCacheTimestampMillis::new(1),
            RequestCachePayloadKind::AvailabilityOnly,
        ));

        assert!(!ctx.cache_records_backend_has_article(BackendId::from_index(0)));
        assert!(!ctx.cache_records_backend_has_article(BackendId::from_index(1)));
        assert!(ctx.cache_records_backend_has_article(BackendId::from_index(2)));
    }

    #[test]
    fn request_cache_availability_detects_backend_eight_bit() {
        let availability = RequestCacheAvailability::from_bits(0b1_0000_0000, 0);

        assert!(availability.backend_has_article(BackendId::from_index(8)));
        assert!(!availability.backend_has_article(BackendId::from_index(7)));
    }

    #[test]
    #[cfg(debug_assertions)]
    fn request_cache_availability_cannot_receive_out_of_range_backend() {
        assert!(BackendId::try_from_index(usize::BITS as usize).is_none());
    }

    #[test]
    fn request_context_records_cache_response_when_served() {
        let mut ctx = request_context(b"HEAD <a@b>\r\n");
        let status = StatusCode::new(221);

        ctx.record_cache_response(RequestResponseMetadata::new(
            status,
            ResponseWireLen::new(24),
        ));

        assert_eq!(ctx.cache_status(), Some(RequestCacheStatus::Hit));
        assert_eq!(ctx.backend_id(), None);
        assert_eq!(ctx.response_status(), Some(status));
        assert_eq!(ctx.response_wire_len(), Some(ResponseWireLen::new(24)));
        assert_eq!(wire(&ctx), b"HEAD <a@b>\r\n");
    }

    #[test]
    fn request_context_records_local_response_without_backend() {
        let mut ctx = request_context(b"QUIT\r\n");
        let status = StatusCode::new(205);

        ctx.record_local_response(RequestResponseMetadata::new(
            status,
            ResponseWireLen::new(24),
        ));

        assert_eq!(ctx.backend_id(), None);
        assert_eq!(ctx.response_status(), Some(status));
        assert_eq!(ctx.response_wire_len(), Some(ResponseWireLen::new(24)));
        assert_eq!(wire(&ctx), b"QUIT\r\n");
    }

    #[test]
    fn request_context_completion_replaces_the_previous_source() {
        let mut ctx = request_context(b"STAT <a@b>\r\n");
        let backend_id = BackendId::from_index(2);
        let backend_status = StatusCode::new(223);
        let local_status = StatusCode::new(205);

        ctx.record_backend_response(
            backend_id,
            RequestResponseMetadata::new(backend_status, ResponseWireLen::new(19)),
        );
        ctx.record_local_response(RequestResponseMetadata::new(
            local_status,
            ResponseWireLen::new(15),
        ));

        assert_eq!(ctx.backend_id(), None);
        assert_eq!(ctx.response_status(), Some(local_status));
        assert_eq!(ctx.response_wire_len(), Some(ResponseWireLen::new(15)));
    }

    #[test]
    fn unknown_extensions_are_stateful() {
        let ctx = request_context(b"XFOO arg\r\n");
        assert_eq!(ctx.kind(), RequestKind::Unknown);
        assert_eq!(ctx.route_class(), RequestRouteClass::Stateful);
    }

    #[test]
    fn all_rfc_command_verbs_classify_to_request_kinds() {
        let cases = [
            ("ARTICLE <a@b>\r\n", RequestKind::Article),
            ("BODY <a@b>\r\n", RequestKind::Body),
            ("HEAD <a@b>\r\n", RequestKind::Head),
            ("STAT <a@b>\r\n", RequestKind::Stat),
            ("GROUP alt.test\r\n", RequestKind::Group),
            ("LISTGROUP alt.test\r\n", RequestKind::ListGroup),
            ("LAST\r\n", RequestKind::Last),
            ("NEXT\r\n", RequestKind::Next),
            ("LIST\r\n", RequestKind::List),
            ("DATE\r\n", RequestKind::Date),
            ("HELP\r\n", RequestKind::Help),
            ("CAPABILITIES\r\n", RequestKind::Capabilities),
            ("MODE READER\r\n", RequestKind::Mode),
            ("QUIT\r\n", RequestKind::Quit),
            ("OVER 1-10\r\n", RequestKind::Over),
            ("XOVER 1-10\r\n", RequestKind::Xover),
            ("HDR Subject 1-10\r\n", RequestKind::Hdr),
            ("XHDR Subject 1-10\r\n", RequestKind::Xhdr),
            ("NEWGROUPS 20260101 000000 GMT\r\n", RequestKind::NewGroups),
            ("NEWNEWS * 20260101 000000 GMT\r\n", RequestKind::NewNews),
            ("POST\r\n", RequestKind::Post),
            ("IHAVE <a@b>\r\n", RequestKind::Ihave),
            ("CHECK <a@b>\r\n", RequestKind::Check),
            ("TAKETHIS <a@b>\r\n", RequestKind::TakeThis),
            ("AUTHINFO USER test\r\n", RequestKind::AuthInfo),
            ("STARTTLS\r\n", RequestKind::StartTls),
            ("COMPRESS DEFLATE\r\n", RequestKind::Compress),
        ];

        for (line, expected) in cases {
            assert_eq!(
                RequestLine::parse(line.as_bytes()).kind(),
                expected,
                "{line}"
            );
        }
    }

    #[test]
    fn request_route_classes_match_typed_command_behavior() {
        let cases = [
            ("ARTICLE <a@b>\r\n", RequestRouteClass::ArticleByMessageId),
            ("BODY 123\r\n", RequestRouteClass::Stateful),
            ("GROUP alt.test\r\n", RequestRouteClass::Stateful),
            ("LIST\r\n", RequestRouteClass::Stateless),
            ("MODE READER\r\n", RequestRouteClass::Stateful),
            ("QUIT\r\n", RequestRouteClass::Local),
            ("AUTHINFO PASS secret\r\n", RequestRouteClass::Local),
            ("POST\r\n", RequestRouteClass::Reject),
            ("IHAVE <a@b>\r\n", RequestRouteClass::Reject),
            ("CHECK <a@b>\r\n", RequestRouteClass::Reject),
            ("TAKETHIS <a@b>\r\n", RequestRouteClass::Reject),
            ("STARTTLS\r\n", RequestRouteClass::Reject),
            ("COMPRESS DEFLATE\r\n", RequestRouteClass::Reject),
            ("XFOO arg\r\n", RequestRouteClass::Stateful),
        ];

        for (line, expected) in cases {
            assert_eq!(
                RequestLine::parse(line.as_bytes()).route_class(),
                expected,
                "{line}"
            );
        }
    }

    #[test]
    fn every_command_classifies_all_status_codes_by_request() {
        // RFC 3977 §§6, 8, 9.4. Test extension compatibility separately from
        // core response shapes. The table describes framing, not whether a
        // server is permitted to send an arbitrary response to this command.
        use RequestKind::*;
        let cases: &[(&str, RequestKind, &[u16])] = &[
            ("ARTICLE <a@example>", Article, &[220]),
            ("HEAD <a@example>", Head, &[221]),
            ("BODY <a@example>", Body, &[222]),
            ("STAT <a@example>", Stat, &[]),
            ("LISTGROUP example", ListGroup, &[211]),
            ("GROUP example", Group, &[]),
            ("OVER 1-3", Over, &[224]),
            ("HDR Subject 1-3", Hdr, &[225]),
            ("HELP", Help, &[100]),
            ("CAPABILITIES", Capabilities, &[101]),
            ("LIST", List, &[215]),
            ("NEWNEWS * 20260101 000000 GMT", NewNews, &[230]),
            ("NEWGROUPS 20260101 000000 GMT", NewGroups, &[231]),
            ("NEXT", Next, &[]),
            ("LAST", Last, &[]),
            ("DATE", Date, &[]),
            ("MODE READER", Mode, &[]),
            ("QUIT", Quit, &[]),
            ("POST", Post, &[]),
            ("IHAVE <a@example>", Ihave, &[]),
            // Extensions and fallback for unrecognized verbs.
            ("XOVER 1-3", Xover, &[224]),
            ("XHDR Subject 1-3", Xhdr, &[221, 225]),
            ("CHECK <a@example>", Check, &[]),
            ("TAKETHIS <a@example>", TakeThis, &[]),
            ("AUTHINFO USER test", AuthInfo, &[]),
            ("STARTTLS", StartTls, &[]),
            ("COMPRESS DEFLATE", Compress, &[]),
            (
                "XUNKNOWN",
                Unknown,
                &[
                    100, 101, 215, 218, 220, 221, 222, 224, 225, 230, 231, 282, 288,
                ],
            ),
        ];
        for &(command, kind, multiline) in cases {
            let request = request_context(format!("{command}\r\n").as_bytes());
            assert_eq!(request.kind(), kind, "{command}");
            for code in 100..=599 {
                assert_eq!(
                    request.has_response_body(StatusCode::new(code)),
                    multiline.contains(&code),
                    "{command} {code}"
                );
            }
        }
    }

    #[test]
    fn request_debug_redacts_opaque_auth_arguments_before_and_after_ownership() {
        for command in [
            b"AUTHINFO PASS sample\r\n".as_slice(),
            b"XFEATURE\t  COMPRESS DEFLATE\r\n",
            b"XFEATURE\r\n",
        ] {
            let line = RequestLine::parse_wire(command);
            let request = request_context(command);
            for debug in [format!("{line:?}"), format!("{request:?}")] {
                if request.kind() == RequestKind::AuthInfo {
                    assert!(debug.contains("[redacted]"));
                    assert!(!debug.contains(&format!("{:?}", request.args())));
                } else {
                    assert!(debug.contains(&format!("{:?}", request.args())));
                }
            }
        }
    }

    #[test]
    fn request_context_derives_response_body_expectation() {
        let group = request_context(b"GROUP alt.test\r\n");
        let listgroup = request_context(b"LISTGROUP alt.test\r\n");
        let unknown = request_context(b"XFEATURE TEST\r\n");
        assert!(!group.has_response_body(StatusCode::new(211)));
        assert!(listgroup.has_response_body(StatusCode::new(211)));
        assert!(!request_context(b"ARTICLE <x@y>\r\n").has_response_body(StatusCode::new(430)));
        assert!(unknown.has_response_body(StatusCode::new(218)));
        assert!(unknown.has_response_body(StatusCode::new(282)));
        assert!(unknown.has_response_body(StatusCode::new(288)));
        assert!(!unknown.has_response_body(StatusCode::new(281)));
        let xhdr = request_context(b"XHDR Subject 1-10\r\n");
        assert!(xhdr.has_response_body(StatusCode::new(221)));
        assert!(xhdr.has_response_body(StatusCode::new(225)));
    }

    #[test]
    fn cursor_preserving_pooled_gating_is_strict() {
        let allowed = [
            "ARTICLE <a@b>\r\n",
            "BODY <a@b>\r\n",
            "HEAD <a@b>\r\n",
            "STAT <a@b>\r\n",
            "LIST\r\n",
            "LIST ACTIVE\r\n",
            "DATE\r\n",
            "HELP\r\n",
        ];
        for cmd in allowed {
            let ctx = request_context(cmd.as_bytes());
            assert!(
                ctx.is_cursor_preserving_pooled(),
                "expected {cmd:?} to allow idle stateful borrowing"
            );
        }

        let disallowed = [
            "MODE READER\r\n",
            "MODE STREAM\r\n",
            "NEWGROUPS 20260101 000000 GMT\r\n",
            "NEWNEWS * 20260101 000000 GMT\r\n",
            "GROUP alt.test\r\n",
            "LISTGROUP alt.test\r\n",
            "NEXT\r\n",
            "LAST\r\n",
            "OVER 1-10\r\n",
            "XOVER 1-10\r\n",
            "HDR Subject 1-10\r\n",
            "XHDR Subject 1-10\r\n",
            "ARTICLE 123\r\n",
            "BODY\r\n",
            "HEAD 42\r\n",
            "STAT\r\n",
            "CAPABILITIES\r\n",
            "QUIT\r\n",
            "AUTHINFO USER alice\r\n",
            "POST\r\n",
            "XFEATURE TEST\r\n",
        ];
        for cmd in disallowed {
            let ctx = request_context(cmd.as_bytes());
            assert!(
                !ctx.is_cursor_preserving_pooled(),
                "expected {cmd:?} NOT to borrow an idle stateful connection"
            );
        }
    }

    #[test]
    fn request_context_size_stays_compact() {
        let size = std::mem::size_of::<RequestContext>();
        assert!(
            size <= 320,
            "RequestContext grew to {size} bytes; keep inline argument storage bounded"
        );
    }

    #[test]
    fn typical_message_ids_stay_inline_without_heap_spill() {
        for (verb, msg_id) in [
            ("ARTICLE", "<abc123@news.example.com>"),
            (
                "BODY",
                "<part12of99.0123456789abcdef0123456789abcdef@usenet.example.net>",
            ),
            (
                "HEAD",
                "<1234567890abcdef1234567890abcdef1234567890abcdef@long-provider.example.org>",
            ),
            ("STAT", &format!("<{}@example.com>", "a".repeat(100))),
        ] {
            let line = format!("{verb} {msg_id}\r\n");
            let ctx = request_context(line.as_bytes());
            assert!(
                !ctx.args.spilled(),
                "expected {verb} args ({} bytes) to stay inline",
                ctx.args.len()
            );
            assert_eq!(ctx.message_id(), Some(msg_id));
            assert_eq!(wire(&ctx), line.as_bytes());
        }

        let long_id = format!("<{}@example.com>", "x".repeat(140));
        let long_line = format!("ARTICLE {long_id}\r\n");
        let long_ctx = request_context(long_line.as_bytes());
        assert!(long_ctx.args.spilled());
        assert_eq!(long_ctx.message_id(), Some(long_id.as_str()));
        assert_eq!(wire(&long_ctx), long_line.as_bytes());
    }

    #[test]
    fn reset_from_line_reuses_context_and_clears_previous_state() {
        let mut ctx = request_context(b"ARTICLE <first@example.com>\r\n");
        ctx.record_cache_status(RequestCacheStatus::PartialHit);
        ctx.record_cache_entry_metadata(RequestCacheEntryMetadata::new(
            StatusCode::try_new(220).unwrap(),
            RequestCacheAvailability::from_bits(1, 0),
            RequestCacheTier::new(1),
            RequestCacheTimestampMillis::new(42),
            RequestCachePayloadKind::Article,
        ));
        ctx.record_backend_response(
            BackendId::from_index(0),
            RequestResponseMetadata::new(StatusCode::try_new(220).unwrap(), 123usize.into()),
        );

        assert!(ctx.reset_from_line(b"STAT <second@example.com>\r\n"));
        assert_eq!(ctx.kind(), RequestKind::Stat);
        assert_eq!(ctx.verb(), b"STAT");
        assert_eq!(ctx.args(), b"<second@example.com>");
        assert_eq!(ctx.message_id(), Some("<second@example.com>"));
        assert_eq!(
            ctx.message_id_value().as_ref().map(MessageId::as_str),
            Some("<second@example.com>")
        );
        assert_eq!(ctx.cache_status(), None);
        assert_eq!(ctx.cache_entry_metadata(), None);
        assert_eq!(ctx.response_metadata(), None);

        assert!(ctx.reset_from_line(b"DATE\r\n"));
        assert_eq!(ctx.kind(), RequestKind::Date);
        assert_eq!(ctx.verb(), b"DATE");
        assert_eq!(ctx.args(), b"");
        assert_eq!(ctx.message_id(), None);
        assert_eq!(ctx.message_id_value(), None);

        assert!(!ctx.reset_from_line(b"\r\n"));
        assert!(!ctx.reset_from_line(&vec![b'a'; MAX_COMMAND_LINE_OCTETS + 1]));
    }
}
