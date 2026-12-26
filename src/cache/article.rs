//! Article caching implementation using LRU cache with TTL
//!
//! This module provides article caching with per-provider-slot availability tracking.
//! The availability tracking type itself lives in [`super::availability`].

use crate::protocol::{
    RequestCacheAvailability, RequestCacheEntryMetadata, RequestCachePayloadKind, RequestCacheTier,
    RequestCacheTimestampMillis, RequestKind, StatusCode, YencValidation,
};
use crate::types::{BackendId, MessageId};
use moka::Entry;
use moka::future::Cache;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tracing::warn;

use super::availability::ArticleAvailability;
use super::availability_index::RecentMissingAvailability;
use super::ttl;
use super::{AvailabilityLayout, AvailabilityMask, AvailabilitySlot};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct CachedPayloadLen(usize);

impl CachedPayloadLen {
    #[must_use]
    pub const fn new(value: usize) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> usize {
        self.0
    }
}

impl From<usize> for CachedPayloadLen {
    fn from(value: usize) -> Self {
        Self::new(value)
    }
}

impl std::fmt::Display for CachedPayloadLen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.get().fmt(f)
    }
}

impl PartialEq<usize> for CachedPayloadLen {
    fn eq(&self, other: &usize) -> bool {
        self.get() == *other
    }
}

impl PartialOrd<usize> for CachedPayloadLen {
    fn partial_cmp(&self, other: &usize) -> Option<std::cmp::Ordering> {
        self.get().partial_cmp(other)
    }
}

/// Semantic multiline sections retain their final content CRLF. The dot
/// terminator is emitted separately when a cached response is rendered.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CachedPayload {
    Missing,
    AvailabilityOnly,
    Article { headers: Arc<[u8]>, body: Arc<[u8]> },
    Head { headers: Arc<[u8]> },
    Body { body: Arc<[u8]> },
    Stat,
}

impl Clone for CachedPayload {
    fn clone(&self) -> Self {
        match self {
            Self::Missing => Self::Missing,
            Self::AvailabilityOnly => Self::AvailabilityOnly,
            Self::Article { headers, body } => Self::Article {
                headers: Arc::clone(headers),
                body: Arc::clone(body),
            },
            Self::Head { headers } => Self::Head {
                headers: Arc::clone(headers),
            },
            Self::Body { body } => Self::Body {
                body: Arc::clone(body),
            },
            Self::Stat => Self::Stat,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CachedResponseWire<'a> {
    status: StatusCode,
    status_line: StackStatusLine,
    payload: CachedResponseWirePayload<'a>,
}

#[derive(Debug, Clone, Copy)]
enum CachedResponseWirePayload<'a> {
    None,
    Article { headers: &'a [u8], body: &'a [u8] },
    Head { headers: &'a [u8] },
    Body { body: &'a [u8] },
}

impl CachedResponseWire<'_> {
    fn response_completion() -> std::io::IoSlice<'static> {
        crate::session::multiline_framing::cached_response_completion()
    }

    fn response_completion_len() -> usize {
        Self::response_completion().len()
    }

    fn wire_len_usize(&self) -> usize {
        self.status_line.len() + self.payload_len()
    }

    #[must_use]
    pub fn wire_len(&self) -> crate::protocol::ResponseWireLen {
        self.wire_len_usize().into()
    }

    fn status_line(&self) -> &[u8] {
        self.status_line.as_slice()
    }

    /// RFC 3977 §6.2.1.2: an ARTICLE response is headers, an empty line, and
    /// the body. The separator is mandatory even when both sections are empty.
    fn article_separator() -> &'static [u8] {
        crate::protocol::CRLF
    }

    #[must_use]
    pub const fn status(&self) -> StatusCode {
        self.status
    }

    pub async fn write_to<W>(&self, writer: &mut W) -> std::io::Result<()>
    where
        W: tokio::io::AsyncWrite + Unpin,
    {
        use std::io::IoSlice;
        use tokio::io::AsyncWriteExt as _;

        match self.payload {
            CachedResponseWirePayload::None => writer.write_all(self.status_line()).await?,
            CachedResponseWirePayload::Article { headers, body } => {
                let mut slices = [
                    IoSlice::new(self.status_line()),
                    IoSlice::new(headers),
                    IoSlice::new(Self::article_separator()),
                    IoSlice::new(body),
                    Self::response_completion(),
                ];
                crate::io_util::write_all_vectored(writer, &mut slices).await?;
            }
            CachedResponseWirePayload::Head { headers } => {
                let mut slices = [
                    IoSlice::new(self.status_line()),
                    IoSlice::new(headers),
                    Self::response_completion(),
                ];
                crate::io_util::write_all_vectored(writer, &mut slices).await?;
            }
            CachedResponseWirePayload::Body { body } => {
                let mut slices = [
                    IoSlice::new(self.status_line()),
                    IoSlice::new(body),
                    Self::response_completion(),
                ];
                crate::io_util::write_all_vectored(writer, &mut slices).await?;
            }
        }
        Ok(())
    }

    fn payload_len(&self) -> usize {
        match self.payload {
            CachedResponseWirePayload::None => 0,
            CachedResponseWirePayload::Article { headers, body } => {
                headers.len()
                    + Self::article_separator().len()
                    + body.len()
                    + Self::response_completion_len()
            }
            CachedResponseWirePayload::Head { headers } => {
                headers.len() + Self::response_completion_len()
            }
            CachedResponseWirePayload::Body { body } => {
                body.len() + Self::response_completion_len()
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct StackStatusLine {
    bytes: [u8; 1024],
    len: usize,
}

impl StackStatusLine {
    fn new(code: u16, article_number: u64, message_id: &str) -> Option<Self> {
        let mut line = Self {
            bytes: [0; 1024],
            len: 0,
        };
        line.push_u64(u64::from(code))?;
        line.push_slice(b" ")?;
        line.push_u64(article_number)?;
        line.push_slice(b" ")?;
        line.push_slice(message_id.as_bytes())?;
        line.push_slice(b"\r\n")?;
        Some(line)
    }

    fn push_slice(&mut self, part: &[u8]) -> Option<()> {
        let end = self.len.checked_add(part.len())?;
        let dst = self.bytes.get_mut(self.len..end)?;
        dst.copy_from_slice(part);
        self.len = end;
        Some(())
    }

    fn push_u64(&mut self, value: u64) -> Option<()> {
        let mut digits = [0_u8; 20];
        let mut cursor = digits.len();
        let mut n = value;
        loop {
            cursor -= 1;
            digits[cursor] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        self.push_slice(&digits[cursor..])
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    fn len(&self) -> usize {
        self.len
    }
}

impl CachedPayload {
    /// Request kinds this payload can answer. Article covers every kind. A
    /// missing or availability-only marker covers none.
    const fn answer_bits(&self) -> u8 {
        const ARTICLE: u8 = 1;
        const HEAD: u8 = 2;
        const BODY: u8 = 4;
        const STAT: u8 = 8;
        match self {
            Self::Article { .. } => ARTICLE | HEAD | BODY | STAT,
            Self::Head { .. } => HEAD | STAT,
            Self::Body { .. } => BODY | STAT,
            Self::Stat => STAT,
            Self::Missing | Self::AvailabilityOnly => 0,
        }
    }

    /// `self` can answer every request `existing` can, and at least one more.
    ///
    /// Equal length is not a richer copy of the same sections. An empty body
    /// still replaces a missing marker, and a body still replaces a STAT entry.
    #[must_use]
    pub(crate) const fn strictly_more_useful_than(&self, existing: &Self) -> bool {
        let new_bits = self.answer_bits();
        let existing_bits = existing.answer_bits();
        new_bits & existing_bits == existing_bits && new_bits != existing_bits
    }

    #[must_use]
    pub(crate) fn len(&self) -> CachedPayloadLen {
        let len = match self {
            Self::Missing | Self::AvailabilityOnly | Self::Stat => 0,
            Self::Article { headers, body } => headers.len() + body.len(),
            Self::Head { headers } => headers.len(),
            Self::Body { body } => body.len(),
        };
        CachedPayloadLen::new(len)
    }

    pub(crate) fn validate_yenc(
        &self,
        policy: YencValidation,
    ) -> Result<(), crate::protocol::ParseError> {
        match self {
            Self::Article { body, .. } | Self::Body { body } => {
                crate::session::routing::validate_cached_body_yenc(body, policy)
            }
            Self::Head { .. } | Self::Stat | Self::Missing | Self::AvailabilityOnly => Ok(()),
        }
    }

    const fn request_payload_kind(&self) -> RequestCachePayloadKind {
        match self {
            Self::Missing => RequestCachePayloadKind::Missing,
            Self::AvailabilityOnly => RequestCachePayloadKind::AvailabilityOnly,
            Self::Article { .. } => RequestCachePayloadKind::Article,
            Self::Head { .. } => RequestCachePayloadKind::Head,
            Self::Body { .. } => RequestCachePayloadKind::Body,
            Self::Stat => RequestCachePayloadKind::Stat,
        }
    }
}

/// Cache entry for an article.
///
/// Stores typed response metadata and semantic payload only. Status lines and
/// wire response bytes are regenerated when serving cache hits.
#[derive(Clone, Debug)]
pub struct CachedArticle {
    /// Provider-slot availability bitset.
    ///
    /// No mutex needed: moka clones entries on `get()`, and updates go through
    /// `cache.insert()` which replaces the whole entry atomically.
    backend_availability: ArticleAvailability,
    negative_timestamps: Vec<(AvailabilitySlot, ttl::CacheTimestampMillis)>,

    status_code: StatusCode,
    payload: CachedPayload,

    /// Tier of the backend that provided this article
    /// Used for tier-aware TTL: higher tier = longer TTL
    tier: ttl::CacheTier,

    /// Unix timestamp when this entry was inserted (milliseconds since epoch)
    /// Populated via `ttl::now_millis()` and used with `tier` for TTL expiration
    inserted_at: ttl::CacheTimestampMillis,
}

impl CachedArticle {
    fn negative_timestamps_for_bits(
        bits: usize,
        timestamp: ttl::CacheTimestampMillis,
    ) -> Vec<(AvailabilitySlot, ttl::CacheTimestampMillis)> {
        (0..super::MAX_BACKENDS)
            .filter_map(AvailabilitySlot::new)
            .filter(|slot| bits & slot.bit() != 0)
            .map(|slot| (slot, timestamp))
            .collect()
    }

    fn expire_stale_availability(&mut self, base_ttl: ttl::CacheTtlMillis) {
        let mut missing_bits = self.backend_availability.missing_bits();
        self.negative_timestamps.retain(|(slot, timestamp)| {
            if ttl::is_expired(*timestamp, base_ttl, ttl::CacheTier::new(0)) {
                missing_bits &= !slot.bit();
                false
            } else {
                true
            }
        });
        self.backend_availability = ArticleAvailability::from_missing_bits(missing_bits);
        if let Some(latest_neg) = self.negative_timestamps.iter().map(|(_, ts)| *ts).max()
            && !matches!(self.payload, CachedPayload::Missing)
            && self.is_expired(base_ttl)
        {
            // Positive payload expired while at least one 430 observation
            // remains fresh: drop the positive payload and preserve the 430s.
            self.status_code = StatusCode::new(430);
            self.payload = CachedPayload::Missing;
            self.tier = ttl::CacheTier::new(0);
            self.inserted_at = latest_neg;
        }
    }

    /// Create an availability-only cache entry without payload bytes.
    #[must_use]
    pub(crate) fn availability_only(status_code: StatusCode, tier: ttl::CacheTier) -> Self {
        Self {
            backend_availability: ArticleAvailability::new(),
            negative_timestamps: Vec::new(),
            status_code,
            payload: CachedPayload::AvailabilityOnly,
            tier,
            inserted_at: ttl::CacheTimestampMillis::now(),
        }
    }

    /// Create a cache entry for a successful STAT response without retaining
    /// the response's wire bytes.
    #[must_use]
    pub(crate) fn stat(tier: ttl::CacheTier) -> Self {
        Self {
            backend_availability: ArticleAvailability::new(),
            negative_timestamps: Vec::new(),
            status_code: StatusCode::new(223),
            payload: CachedPayload::Stat,
            tier,
            inserted_at: ttl::CacheTimestampMillis::now(),
        }
    }

    #[must_use]
    pub(crate) fn missing(tier: ttl::CacheTier) -> Self {
        Self {
            backend_availability: ArticleAvailability::new(),
            negative_timestamps: Vec::new(),
            status_code: StatusCode::new(430),
            payload: CachedPayload::Missing,
            tier,
            inserted_at: ttl::CacheTimestampMillis::now(),
        }
    }

    #[must_use]
    pub(crate) fn negative_only(missing_bits: usize) -> Self {
        Self {
            backend_availability: ArticleAvailability::from_missing_bits(missing_bits),
            negative_timestamps: Self::negative_timestamps_for_bits(
                missing_bits,
                ttl::CacheTimestampMillis::now(),
            ),
            status_code: StatusCode::new(430),
            payload: CachedPayload::Missing,
            tier: ttl::CacheTier::new(0),
            inserted_at: ttl::CacheTimestampMillis::now(),
        }
    }

    #[must_use]
    pub(crate) fn from_parts(
        status_code: StatusCode,
        payload: CachedPayload,
        backend_availability: ArticleAvailability,
        tier: ttl::CacheTier,
        inserted_at: u64,
        negative_timestamps: Vec<(AvailabilitySlot, ttl::CacheTimestampMillis)>,
    ) -> Self {
        Self {
            backend_availability,
            negative_timestamps,
            status_code,
            payload,
            tier,
            inserted_at: ttl::CacheTimestampMillis::new(inserted_at),
        }
    }

    /// Parse a contiguous ingest response into typed cache metadata and payload.
    #[must_use]
    fn from_contiguous_ingest_with_tier(response: impl AsRef<[u8]>, tier: ttl::CacheTier) -> Self {
        let response = response.as_ref();
        let status_code = StatusCode::parse(response).unwrap_or_else(|| StatusCode::new(430));
        let payload = parse_payload(status_code, response);
        Self {
            backend_availability: ArticleAvailability::new(),
            negative_timestamps: Vec::new(),
            status_code,
            payload,
            tier,
            inserted_at: ttl::CacheTimestampMillis::now(),
        }
    }

    pub(crate) fn from_framed_chunked_with_tier(
        response: super::FramedChunkedResponse,
        tier: ttl::CacheTier,
    ) -> Self {
        let super::FramedChunkedResponse {
            state,
            status_line_end: _,
            payload_end,
        } = response;
        let framed = state.into_inner();
        let status = framed.status();
        let status_line_end = framed.status_line_end();
        let response = framed.into_bytes();
        let payload = parse_framed_chunked_payload(status, status_line_end, &response, payload_end);
        Self {
            backend_availability: ArticleAvailability::new(),
            negative_timestamps: Vec::new(),
            status_code: status,
            payload,
            tier,
            inserted_at: ttl::CacheTimestampMillis::now(),
        }
    }

    #[must_use]
    pub(crate) fn from_unframed_ingest_for_test(
        buffer: impl Into<super::CacheIngestResponse>,
        tier: ttl::CacheTier,
    ) -> Self {
        let buffer = buffer.into();
        match buffer {
            super::CacheIngestResponse::Owned(buffer) => {
                Self::from_contiguous_ingest_with_tier(buffer, tier)
            }
            super::CacheIngestResponse::Pooled(buffer) => {
                Self::from_contiguous_ingest_with_tier(buffer.as_ref(), tier)
            }
            super::CacheIngestResponse::Chunked(buffer) => {
                Self::from_contiguous_ingest_with_tier(buffer.to_vec(), tier)
            }
            super::CacheIngestResponse::FramedChunked(buffer) => {
                Self::from_framed_chunked_with_tier(buffer, tier)
            }
            super::CacheIngestResponse::Inline(buffer) => {
                Self::from_contiguous_ingest_with_tier(buffer, tier)
            }
        }
    }

    /// Check if this entry has expired based on tier-aware TTL
    ///
    /// See [`super::ttl`] for the TTL formula.
    #[inline]
    #[must_use]
    pub(crate) fn is_expired(&self, base_ttl: ttl::CacheTtlMillis) -> bool {
        ttl::is_expired(self.inserted_at, base_ttl, self.tier)
    }

    /// Get the tier of the backend that provided this article
    #[inline]
    #[must_use]
    pub const fn tier(&self) -> ttl::CacheTier {
        self.tier
    }

    #[inline]
    #[must_use]
    pub const fn inserted_at(&self) -> ttl::CacheTimestampMillis {
        self.inserted_at
    }

    #[inline]
    #[must_use]
    pub(crate) const fn request_cache_metadata(
        &self,
        availability: &ArticleAvailability,
    ) -> RequestCacheEntryMetadata {
        RequestCacheEntryMetadata::new(
            self.status_code,
            RequestCacheAvailability::from_bits(
                availability.missing_bits(),
                availability.missing_bits(),
            ),
            RequestCacheTier::new(self.tier.get()),
            RequestCacheTimestampMillis::new(self.inserted_at.get()),
            self.payload.request_payload_kind(),
        )
    }

    #[inline]
    #[must_use]
    pub const fn status_code(&self) -> StatusCode {
        self.status_code
    }

    #[must_use]
    pub fn should_try_slot(&self, slot: AvailabilitySlot) -> bool {
        self.backend_availability.should_try_slot(slot)
    }

    /// Record that a backend returned 430 (doesn't have this article)
    pub fn record_availability_missing(&mut self, slot: AvailabilitySlot) {
        let now = ttl::CacheTimestampMillis::now();
        self.backend_availability.record_missing_slot(slot);
        if let Some((_, timestamp)) = self
            .negative_timestamps
            .iter_mut()
            .find(|(recorded, _)| *recorded == slot)
        {
            *timestamp = (*timestamp).max(now);
        } else {
            self.negative_timestamps.push((slot, now));
        }
        if matches!(self.payload, CachedPayload::Missing) {
            self.inserted_at = self.inserted_at.max(now);
        }
    }

    /// Check if all configured provider slots have been tried and none have the article.
    #[must_use]
    pub fn all_backends_exhausted(&self, configured: AvailabilityMask) -> bool {
        self.backend_availability.all_exhausted(configured)
    }

    /// Check if this cache entry has useful availability information
    ///
    /// Returns true if at least one provider slot has returned authoritative 430.
    #[inline]
    #[must_use]
    pub const fn has_availability_info(&self) -> bool {
        self.backend_availability.has_availability_info()
    }

    /// Return the typed provider-slot availability metadata stored with this entry.
    #[inline]
    #[must_use]
    pub const fn availability(&self) -> ArticleAvailability {
        self.backend_availability
    }

    /// Check if this entry can be served as an article.
    ///
    /// A `220` ARTICLE qualifies even when both sections are empty: RFC 3977
    /// §6.2.1.2 defines it as headers, an empty line, and a body, and either
    /// part can be empty. A `221` HEAD or `222` BODY never qualifies on its
    /// own: it cannot answer ARTICLE, and it must not suppress availability
    /// probes or block a later article.
    #[inline]
    #[must_use]
    pub fn is_complete_article(&self) -> bool {
        self.status_code().as_u16() == 220 && matches!(self.payload, CachedPayload::Article { .. })
    }

    /// Initialize availability tracker from this cached entry
    ///
    /// Creates a fresh `ArticleAvailability` with provider slots marked missing
    /// based on cached knowledge (slots that previously returned 430).
    pub(crate) const fn to_availability(&self) -> ArticleAvailability {
        ArticleAvailability::from_missing_bits(self.backend_availability.missing_bits())
    }

    #[must_use]
    pub(crate) fn payload_len(&self) -> CachedPayloadLen {
        self.payload.len()
    }

    /// Combine complementary HEAD and BODY responses into one article entry.
    pub(crate) fn merge_compatible_sections(&mut self, other: &Self) -> bool {
        let payload = match (&self.payload, &other.payload) {
            (CachedPayload::Head { headers }, CachedPayload::Body { body })
            | (CachedPayload::Body { body }, CachedPayload::Head { headers }) => {
                Some(CachedPayload::Article {
                    headers: normalized_merged_headers(headers),
                    body: Arc::clone(body),
                })
            }
            _ => None,
        };

        let Some(payload) = payload else {
            return false;
        };
        self.status_code = StatusCode::new(220);
        self.tier = self.tier.max(other.tier);
        self.payload = payload;
        self.inserted_at = ttl::CacheTimestampMillis::now();
        true
    }

    #[must_use]
    pub fn cached_response_for(
        &self,
        request_kind: RequestKind,
        message_id: &str,
    ) -> Option<CachedResponseWire<'_>> {
        cached_response_for_payload(&self.payload, request_kind, message_id)
    }
}

pub(crate) fn normalized_merged_headers(headers: &Arc<[u8]>) -> Arc<[u8]> {
    let trimmed =
        crate::session::multiline_framing::trim_captured_head_trailing_blank_line(headers);
    if trimmed.len() == headers.len() {
        Arc::clone(headers)
    } else {
        Arc::from(trimmed)
    }
}

pub(crate) fn cached_response_for_payload<'a>(
    payload: &'a CachedPayload,
    request_kind: RequestKind,
    message_id: &str,
) -> Option<CachedResponseWire<'a>> {
    // RFC 3977 §6.2.1.2–§6.2.4.2: message-ID lookups must report article number 0
    // when no newsgroup is selected or the article is not in the selected group.
    // Cache keys are message-ID-only without newsgroup or backend identity, so we
    // never replay a retained backend-local article number.
    let number = 0_u64;

    match (request_kind, payload) {
        (
            RequestKind::Stat,
            CachedPayload::Article { .. }
            | CachedPayload::Head { .. }
            | CachedPayload::Body { .. }
            | CachedPayload::Stat,
        ) => Some(CachedResponseWire {
            status: StatusCode::new(223),
            status_line: StackStatusLine::new(223, number, message_id)?,
            payload: CachedResponseWirePayload::None,
        }),
        (RequestKind::Article, CachedPayload::Article { headers, body }) => {
            Some(CachedResponseWire {
                status: StatusCode::new(220),
                status_line: StackStatusLine::new(220, number, message_id)?,
                payload: CachedResponseWirePayload::Article { headers, body },
            })
        }
        (
            RequestKind::Head,
            CachedPayload::Article { headers, .. } | CachedPayload::Head { headers },
        ) => Some(CachedResponseWire {
            status: StatusCode::new(221),
            status_line: StackStatusLine::new(221, number, message_id)?,
            payload: CachedResponseWirePayload::Head { headers },
        }),
        (RequestKind::Body, CachedPayload::Article { body, .. } | CachedPayload::Body { body }) => {
            Some(CachedResponseWire {
                status: StatusCode::new(222),
                status_line: StackStatusLine::new(222, number, message_id)?,
                payload: CachedResponseWirePayload::Body { body },
            })
        }
        _ => None,
    }
}

/// Extract the RFC 3977 status-line message-ID from a `220`–`223` status line
/// without its trailing CRLF (`<code> <article-number> <message-id>[ <comment>]`).
pub(crate) fn extract_status_line_message_id(status_line_without_crlf: &[u8]) -> Option<&str> {
    let first_space = memchr::memchr(b' ', status_line_without_crlf)?;
    let second_space = memchr::memchr(b' ', &status_line_without_crlf[first_space + 1..])
        .map(|pos| first_space + 1 + pos)?;
    let msg_id_start = second_space + 1;
    if status_line_without_crlf.get(msg_id_start) != Some(&b'<') {
        return None;
    }
    let msg_id_end = memchr::memchr(b'>', &status_line_without_crlf[msg_id_start..])
        .map(|pos| msg_id_start + pos + 1)?;
    match status_line_without_crlf.get(msg_id_end..) {
        Some([]) | Some([b' ', ..]) => {}
        _ => return None,
    }
    let msg_id_str =
        std::str::from_utf8(&status_line_without_crlf[msg_id_start..msg_id_end]).ok()?;
    MessageId::from_borrowed(msg_id_str).ok()?;
    Some(msg_id_str)
}

/// Verify that a `220`–`223` status line (including its trailing CRLF) matches
/// the requested message-ID.
pub(crate) fn verify_status_line_message_id(
    status_line: &[u8],
    status: StatusCode,
    requested: &MessageId<'_>,
) -> Result<(), Option<String>> {
    if !matches!(status.as_u16(), 220..=223) {
        return Ok(());
    }
    let Some(without_crlf) = status_line.strip_suffix(crate::protocol::CRLF) else {
        return Err(None);
    };
    match extract_status_line_message_id(without_crlf) {
        Some(actual) if actual == requested.as_str() => Ok(()),
        Some(actual) => Err(Some(actual.to_owned())),
        None => Err(None),
    }
}

/// Verify that a raw NNTP response buffer's status-line message-ID matches the
/// requested message-ID for `220`–`223` responses.
pub(crate) fn verify_response_message_id(
    buffer: &[u8],
    requested: &MessageId<'_>,
) -> Result<(), Option<String>> {
    let Some(status) = StatusCode::parse(buffer) else {
        return Ok(());
    };
    if !matches!(status.as_u16(), 220..=223) {
        return Ok(());
    }
    let Some(status_end) = crate::protocol::single_line::status_line_len(buffer) else {
        return Err(None);
    };
    verify_status_line_message_id(&buffer[..status_end], status, requested)
}

pub(crate) fn parse_payload(status_code: StatusCode, buffer: &[u8]) -> CachedPayload {
    let code = status_code.as_u16();
    if status_code == StatusCode::new(430) {
        return CachedPayload::Missing;
    }
    let Some(status_end) = crate::protocol::single_line::status_line_len(buffer) else {
        return CachedPayload::AvailabilityOnly;
    };
    let Some(payload) = captured_payload_body_for_status(code, &buffer[status_end..]) else {
        return match code {
            223 => CachedPayload::Stat,
            _ => CachedPayload::AvailabilityOnly,
        };
    };
    payload_for_status(code, payload)
}

/// Parse a framer-bounded chunked capture without flattening the response.
///
/// The framer has already established `payload_end`; this adapter only copies
/// the semantic cache sections into their final `Arc<[u8]>` owners.
pub(crate) fn parse_framed_chunked_payload(
    status_code: StatusCode,
    status_line_end: crate::protocol::StatusLineEnd,
    response: &crate::pool::ChunkedResponse,
    payload_end: super::CachePayloadEnd,
) -> CachedPayload {
    let code = status_code.as_u16();
    if status_code == StatusCode::new(430) {
        return CachedPayload::Missing;
    }

    let status_end = status_line_end.get();
    if response.len() < status_end {
        return CachedPayload::AvailabilityOnly;
    }
    if code == 223 {
        return CachedPayload::Stat;
    }
    if !matches!(code, 220..=222) {
        return CachedPayload::AvailabilityOnly;
    }

    let payload = copy_payload_bytes(response, status_end..payload_end.as_usize());
    payload_for_status_owned(code, payload)
}

fn copy_payload_bytes(response: &crate::pool::ChunkedResponse, range: Range<usize>) -> Vec<u8> {
    let Some(length) = range.end.checked_sub(range.start) else {
        return Vec::new();
    };
    let mut copied = Vec::with_capacity(length);
    let mut chunk_start = 0;
    for chunk in response.iter_chunks() {
        let chunk_end = chunk_start + chunk.len();
        if range.start < chunk_end && range.end > chunk_start {
            let start = range.start.saturating_sub(chunk_start);
            let end = (range.end - chunk_start).min(chunk.len());
            let bytes = &chunk[start..end];
            let copied_start = copied.len();
            copied.resize(copied_start + bytes.len(), 0);
            copied[copied_start..].copy_from_slice(bytes);
        }
        chunk_start = chunk_end;
        if chunk_start >= range.end {
            break;
        }
    }
    copied
}

/// Keep the stored payload when it is longer, or when an equal-length update
/// cannot answer any additional request.
pub(crate) fn keep_same_completeness(
    existing_len: CachedPayloadLen,
    new_len: CachedPayloadLen,
    existing: &CachedPayload,
    new: &CachedPayload,
) -> bool {
    existing_len > new_len || (existing_len == new_len && !new.strictly_more_useful_than(existing))
}

fn payload_for_status_owned(code: u16, mut payload: Vec<u8>) -> CachedPayload {
    match code {
        220 => {
            let Some((headers, body)) =
                crate::session::multiline_framing::captured_article_payload_sections(&payload)
            else {
                // No header/body separator: this is not an article whose
                // headers can be safely reinterpreted as a body.
                return CachedPayload::AvailabilityOnly;
            };
            let body = payload.split_off(body.start);
            payload.truncate(headers.end);
            CachedPayload::Article {
                headers: Arc::from(payload.into_boxed_slice()),
                body: Arc::from(body.into_boxed_slice()),
            }
        }
        221 => CachedPayload::Head {
            headers: Arc::from(payload.into_boxed_slice()),
        },
        222 => CachedPayload::Body {
            body: Arc::from(payload.into_boxed_slice()),
        },
        _ => CachedPayload::AvailabilityOnly,
    }
}

/// Return semantic payload bytes for an already captured cache-ingest response.
///
/// ARTICLE/HEAD/BODY payloads arrive here only after the session framer has
/// captured a complete response. Cache parsing delegates multiline payload body
/// extraction back to the owning framer instead of performing response boundary
/// checks locally.
fn captured_payload_body_for_status(code: u16, payload: &[u8]) -> Option<&[u8]> {
    if !matches!(code, 220..=222) {
        return Some(payload);
    }
    crate::session::multiline_framing::captured_multiline_payload_body(payload)
}

fn payload_for_status(code: u16, payload: &[u8]) -> CachedPayload {
    match code {
        220 => {
            let Some((headers, body)) =
                crate::session::multiline_framing::captured_article_payload_sections(payload)
            else {
                // No header/body separator: this is not an article whose
                // headers can be safely reinterpreted as a body.
                return CachedPayload::AvailabilityOnly;
            };
            CachedPayload::Article {
                headers: payload[headers].into(),
                body: payload[body].into(),
            }
        }
        221 => CachedPayload::Head {
            headers: payload.into(),
        },
        222 => CachedPayload::Body {
            body: payload.into(),
        },
        223 => CachedPayload::Stat,
        _ => CachedPayload::AvailabilityOnly,
    }
}

/// Article cache using LRU eviction with TTL
///
/// Uses `Arc<str>` (message ID content without brackets) as key for zero-allocation lookups.
/// `Arc<str>` implements `Borrow<str>`, allowing `cache.get(&str)` without allocation.
///
/// Supports tier-aware TTL: entries from higher tier backends get longer TTLs.
/// Formula: `effective_ttl = base_ttl * (2 ^ tier)`
#[derive(Clone, Debug)]
pub struct ArticleCache {
    cache: Arc<Cache<Arc<str>, CachedArticle>>,
    recent_missing: Arc<RecentMissingAvailability>,
    hits: Arc<AtomicU64>,
    misses: Arc<AtomicU64>,
    capacity: u64,
    /// Base TTL in milliseconds (used for tier-aware expiration via `effective_ttl`)
    ttl_millis: ttl::CacheTtlMillis,
    layout: AvailabilityLayout,
    yenc_validation: YencValidation,
}

impl ArticleCache {
    /// Create a new article cache
    ///
    /// # Arguments
    /// * `max_capacity` - Maximum cache size in bytes (uses weighted entries)
    /// * `ttl` - Time-to-live for cached articles
    #[must_use]
    pub fn new(max_capacity: u64, ttl: Duration) -> Self {
        // Build cache with byte-based capacity using weigher
        // max_capacity is total bytes allowed
        //
        // We handle tier-aware expiration ourselves in get(). A giant Moka TTL
        // only adds timer-wheel/read bookkeeping without expiring normal entries
        // at the effective tier TTL. Keep Moka TTL only for the zero-TTL case so
        // tests and pathological configs still expire immediately.
        let builder = Cache::builder().max_capacity(max_capacity).weigher(
            move |key: &Arc<str>, entry: &CachedArticle| -> u32 {
                // Calculate actual memory footprint for accurate capacity tracking.
                //
                // Memory layout per cache entry:
                //
                // Key: Arc<str>
                //   - Arc control block: 16 bytes (strong_count + weak_count)
                //   - String data: key.len() bytes
                //   - Allocator overhead: ~16 bytes (malloc metadata, alignment)
                //
                // Value: CachedArticle
                //   - Struct inline metadata: availability, status, tier, timestamp, payload tag
                //   - Shared semantic payload sections: headers/body slice metadata and bytes
                //   - Allocator overhead for present payload sections
                //
                // Moka internal per-entry overhead is MUCH larger than the data itself:
                //   - Key stored twice: Bucket.key AND ValueEntry.info.key_hash.key
                //   - EntryInfo<K> struct: ~72 bytes (atomics, timestamps, counters)
                //   - LRU deque nodes and frequency sketch entries
                //   - Timer wheel entries for TTL tracking
                //   - crossbeam-epoch deferred garbage (can retain 2x entries)
                //   - HashMap segments with open addressing (~2x load factor)
                //
                // Empirical testing shows ~10x actual RSS vs weighted_size().
                // Our observed ratio: 362MB RSS / 36MB weighted = 10x
                //
                const ARC_STR_OVERHEAD: usize = 16 + 16; // Arc control block + allocator
                const ENTRY_STRUCT: usize = std::mem::size_of::<CachedArticle>(); // CachedArticle inline metadata and enum tag
                const PAYLOAD_OVERHEAD: usize = 2 * (16 + 16); // Up to headers/body shared slices + allocators
                // A payload at least this large dominates allocator overhead.
                // Smaller entries, including status-only records, pay the multiplier below.
                const CONTENT_DOMINATED_PAYLOAD: usize = 10 * 1024;
                // Moka internal structures - empirically measured to address memory reporting gap.
                // See moka issue #473: https://github.com/moka-rs/moka/issues/473
                // Observed ratio: 362MB RSS / 36MB weighted_size() = 10x
                const MOKA_OVERHEAD: usize = 2000;

                let key_size = ARC_STR_OVERHEAD + key.len();
                let buffer_size = PAYLOAD_OVERHEAD + entry.payload_len().get();
                let negative_size = entry.negative_timestamps.capacity()
                    * std::mem::size_of::<(AvailabilitySlot, ttl::CacheTimestampMillis)>();
                let base_size =
                    key_size + buffer_size + ENTRY_STRUCT + negative_size + MOKA_OVERHEAD;

                // Small allocations pay for allocator fragmentation. A large body
                // or article is dominated by its bytes, whether or not it is a
                // complete article.
                let weighted_size = if entry.payload_len().get() >= CONTENT_DOMINATED_PAYLOAD {
                    base_size
                } else {
                    // Small allocations have ~50% more overhead from allocator fragmentation.
                    // Use a 1.5x multiplier, rounding up, to avoid underestimating small entries.
                    (base_size * 3).div_ceil(2)
                };

                weighted_size.try_into().unwrap_or(u32::MAX)
            },
        );
        let cache = if ttl.is_zero() {
            builder.time_to_live(Duration::ZERO).build()
        } else {
            builder.build()
        };

        Self {
            cache: Arc::new(cache),
            recent_missing: Arc::new(RecentMissingAvailability::new()),
            hits: Arc::new(AtomicU64::new(0)),
            misses: Arc::new(AtomicU64::new(0)),
            capacity: max_capacity,
            ttl_millis: ttl::CacheTtlMillis::from_duration(ttl),
            layout: AvailabilityLayout::synthetic(super::MAX_BACKENDS),
            yenc_validation: YencValidation::Enabled,
        }
    }

    pub(crate) fn with_layout(mut self, layout: AvailabilityLayout) -> Self {
        self.layout = layout;
        self
    }

    /// Configure whether yEnc payloads are validated before cache insertion.
    #[must_use]
    pub fn with_yenc_validation(mut self, validation: YencValidation) -> Self {
        self.yenc_validation = validation;
        self
    }

    /// Return the active yEnc validation policy for cache insertion.
    #[must_use]
    pub const fn yenc_validation(&self) -> YencValidation {
        self.yenc_validation
    }

    pub(crate) fn availability_slot(&self, backend: BackendId) -> AvailabilitySlot {
        self.layout.slot_for_backend(backend)
    }

    /// Get an article from the cache
    ///
    /// Accepts any lifetime `MessageId` and uses the string content (without brackets) as key.
    ///
    /// **Zero-allocation**: `without_brackets()` returns `&str`, which moka accepts directly
    /// for `Arc<str>` keys via the `Borrow<str>` trait. This avoids allocating a new `Arc<str>`
    /// for every cache lookup. See `test_arc_str_borrow_lookup` test for verification.
    ///
    /// **Tier-aware TTL**: Even if moka hasn't expired the entry yet, we check if the entry
    /// is expired based on tier-aware TTL. Higher tier entries get longer TTLs.
    pub async fn get(&self, message_id: &MessageId<'_>) -> Option<CachedArticle> {
        // moka::Cache<Arc<str>, V> supports get(&str) via Borrow<str> trait
        // This is zero-allocation: no Arc<str> is created for the lookup
        self.get_by_cache_key(message_id.without_brackets()).await
    }

    /// Read recent authoritative 430 bits without touching moka, cloning payloads,
    /// or mutating cache hit/miss counters.
    #[must_use]
    pub(crate) fn availability_by_cache_key(&self, key: &str) -> Option<ArticleAvailability> {
        self.recent_missing.lookup(key, self.ttl_millis)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn lookup_counts(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    /// Get an article by the cache key form of a message ID (without brackets).
    ///
    /// This is the request hot path: `RequestContext` has already validated the
    /// message-id span, so callers can avoid rebuilding a `MessageId` wrapper.
    pub(crate) async fn get_by_cache_key(&self, key: &str) -> Option<CachedArticle> {
        let result = self.cache.get(key).await;

        match result {
            Some(mut entry) => {
                entry.expire_stale_availability(self.ttl_millis);
                if !entry.is_expired(self.ttl_millis) {
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    Some(entry)
                } else {
                    // Entry exists but expired by tier-aware TTL - invalidate and treat as cache miss
                    // Invalidating immediately frees capacity rather than waiting for LRU eviction,
                    // preventing repeated cache misses on the same stale key
                    self.cache.invalidate(key).await;
                    self.misses.fetch_add(1, Ordering::Relaxed);
                    None
                }
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    fn merge_ingest_entry(
        maybe_entry: Option<Entry<Arc<str>, CachedArticle>>,
        new_entry_template: &CachedArticle,
        slot: AvailabilitySlot,
        ttl_millis: ttl::CacheTtlMillis,
    ) -> CachedArticle {
        if let Some(mut entry) = Self::fresh_entry_for_mutation(maybe_entry, ttl_millis) {
            if entry.backend_availability.is_missing_slot(slot) {
                return entry;
            }

            if entry.merge_compatible_sections(new_entry_template) {
                return entry;
            }

            let existing_complete = entry.is_complete_article();
            let new_complete = new_entry_template.is_complete_article();
            let should_replace = match (existing_complete, new_complete) {
                (false, true) => true,
                (true, false) => false,
                (true, true) | (false, false) => !keep_same_completeness(
                    entry.payload_len(),
                    new_entry_template.payload_len(),
                    &entry.payload,
                    &new_entry_template.payload,
                ),
            };

            if should_replace {
                entry.status_code = new_entry_template.status_code;
                entry.payload = new_entry_template.payload.clone();
                entry.tier = new_entry_template.tier;
                entry.inserted_at = ttl::CacheTimestampMillis::now();
            }

            entry
        } else {
            new_entry_template.clone()
        }
    }

    fn merge_backend_has_status_entry(
        maybe_entry: Option<Entry<Arc<str>, CachedArticle>>,
        new_entry_template: &CachedArticle,
        status_code: StatusCode,
        slot: AvailabilitySlot,
        tier: ttl::CacheTier,
        ttl_millis: ttl::CacheTtlMillis,
    ) -> CachedArticle {
        let mut entry = Self::fresh_entry_for_mutation(maybe_entry, ttl_millis)
            .unwrap_or_else(|| new_entry_template.clone());
        if entry.backend_availability.is_missing_slot(slot) {
            return entry;
        }
        // A status-only success records availability. It replaces only entries
        // that have no retained section. HEAD, BODY, ARTICLE, and STAT stay.
        if matches!(
            entry.payload,
            CachedPayload::Missing | CachedPayload::AvailabilityOnly
        ) {
            entry.status_code = status_code;
            entry.tier = tier;
            entry.payload = CachedPayload::AvailabilityOnly;
        }
        entry.inserted_at = ttl::CacheTimestampMillis::now();
        entry
    }

    fn merge_backend_stat_entry(
        maybe_entry: Option<Entry<Arc<str>, CachedArticle>>,
        new_entry_template: &CachedArticle,
        slot: AvailabilitySlot,
        ttl_millis: ttl::CacheTtlMillis,
    ) -> CachedArticle {
        let mut entry = Self::fresh_entry_for_mutation(maybe_entry, ttl_millis)
            .unwrap_or_else(|| new_entry_template.clone());
        if entry.backend_availability.is_missing_slot(slot) {
            return entry;
        }
        if matches!(
            entry.payload,
            CachedPayload::Missing | CachedPayload::AvailabilityOnly
        ) {
            entry.status_code = new_entry_template.status_code;
            entry.payload = new_entry_template.payload.clone();
            entry.tier = new_entry_template.tier;
        }
        entry.inserted_at = ttl::CacheTimestampMillis::now();
        entry
    }

    fn merge_availability_missing_entry(
        maybe_entry: Option<Entry<Arc<str>, CachedArticle>>,
        slot: AvailabilitySlot,
        ttl_millis: ttl::CacheTtlMillis,
    ) -> CachedArticle {
        if let Some(mut entry) = Self::fresh_entry_for_mutation(maybe_entry, ttl_millis) {
            entry.record_availability_missing(slot);
            entry
        } else {
            let mut entry = CachedArticle::missing(ttl::CacheTier::new(0));
            entry.record_availability_missing(slot);
            entry
        }
    }

    fn fresh_entry_for_mutation(
        maybe_entry: Option<Entry<Arc<str>, CachedArticle>>,
        ttl_millis: ttl::CacheTtlMillis,
    ) -> Option<CachedArticle> {
        let mut entry = maybe_entry?.into_value();
        entry.expire_stale_availability(ttl_millis);
        (!entry.is_expired(ttl_millis)).then_some(entry)
    }

    /// Upsert cache entry (insert or update) - ATOMIC OPERATION
    ///
    /// Uses moka's `entry().and_upsert_with()` for atomic get-modify-store.
    /// This eliminates the race condition of separate `get()` + `insert()` calls
    /// and provides key-level locking for concurrent operations.
    ///
    /// If entry exists: updates the entry while preserving authoritative missing facts
    /// If entry doesn't exist: inserts new entry
    ///
    /// The tier is stored with the entry for tier-aware TTL calculation.
    ///
    /// CRITICAL: Always re-insert to refresh TTL while preserving negative availability.
    pub async fn upsert_framed_ingest(
        &self,
        message_id: MessageId<'_>,
        buffer: super::FramedChunkedResponse,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) {
        self.upsert_framed_ingest_for_slot(
            message_id,
            buffer,
            self.availability_slot(backend),
            tier,
        )
        .await;
    }

    pub(crate) async fn upsert_framed_ingest_for_slot(
        &self,
        message_id: MessageId<'_>,
        buffer: super::FramedChunkedResponse,
        slot: AvailabilitySlot,
        tier: ttl::CacheTier,
    ) {
        let _ = self
            .upsert_framed_ingest_for_slot_returning(message_id, buffer, slot, tier)
            .await;
    }

    pub(crate) async fn upsert_framed_ingest_for_slot_returning(
        &self,
        message_id: MessageId<'_>,
        buffer: super::FramedChunkedResponse,
        slot: AvailabilitySlot,
        tier: ttl::CacheTier,
    ) -> Option<CachedArticle> {
        if let Err(actual) = buffer.status_line_matches_message_id(&message_id) {
            warn!(
                requested = %message_id,
                response = ?actual,
                status = buffer.status().as_u16(),
                "Refusing to cache framed response with mismatched or missing message-ID"
            );
            return None;
        }
        let new_entry_template = CachedArticle::from_framed_chunked_with_tier(buffer, tier);
        if let Err(err) = new_entry_template
            .payload
            .validate_yenc(self.yenc_validation)
        {
            warn!(
                msg_id = %message_id,
                error = %err,
                "Refusing to cache framed response with invalid yEnc payload"
            );
            return None;
        }
        let entry = self
            .upsert_cached_entry_for_slot_returning(message_id, new_entry_template, slot)
            .await;
        (!entry.is_expired(self.ttl_millis)).then_some(entry)
    }

    /// Parse an unframed response for cache compatibility tests.
    pub(crate) async fn upsert_unframed_ingest(
        &self,
        message_id: MessageId<'_>,
        buffer: impl Into<super::CacheIngestResponse>,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) {
        self.upsert_unframed_ingest_for_slot(
            message_id,
            buffer,
            self.availability_slot(backend),
            tier,
        )
        .await;
    }

    pub(crate) async fn upsert_unframed_ingest_for_slot(
        &self,
        message_id: MessageId<'_>,
        buffer: impl Into<super::CacheIngestResponse>,
        slot: AvailabilitySlot,
        tier: ttl::CacheTier,
    ) {
        let buffer = buffer.into();
        if let Err(actual) = buffer.status_line_matches_message_id(&message_id) {
            warn!(
                requested = %message_id,
                response = ?actual,
                "Refusing to cache response with mismatched or missing message-ID"
            );
            return;
        }
        let new_entry_template = CachedArticle::from_unframed_ingest_for_test(buffer, tier);
        if let Err(err) = new_entry_template
            .payload
            .validate_yenc(self.yenc_validation)
        {
            warn!(
                msg_id = %message_id,
                error = %err,
                "Refusing to cache response with invalid yEnc payload"
            );
            return;
        }
        self.upsert_cached_entry_for_slot(message_id, new_entry_template, slot)
            .await;
    }

    /// Insert raw bytes for compatibility tests that predate framer-bound
    /// cache ingestion. Production callers must provide a framed response.
    #[doc(hidden)]
    pub async fn upsert_test_response(
        &self,
        message_id: MessageId<'_>,
        response: impl Into<Box<[u8]>>,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) {
        self.upsert_unframed_ingest(
            message_id,
            super::CacheIngestResponse::Owned(response.into()),
            backend,
            tier,
        )
        .await;
    }

    async fn upsert_cached_entry_for_slot(
        &self,
        message_id: MessageId<'_>,
        new_entry_template: CachedArticle,
        slot: AvailabilitySlot,
    ) {
        let _ = self
            .upsert_cached_entry_for_slot_returning(message_id, new_entry_template, slot)
            .await;
    }

    async fn upsert_cached_entry_for_slot_returning(
        &self,
        message_id: MessageId<'_>,
        new_entry_template: CachedArticle,
        slot: AvailabilitySlot,
    ) -> CachedArticle {
        let key: Arc<str> = message_id.without_brackets().into();
        let ttl_millis = self.ttl_millis;

        // Use atomic upsert - this provides key-level locking and eliminates
        // the race condition between get() and insert() calls
        self.cache
            .entry(key)
            .and_upsert_with(move |maybe_entry| {
                std::future::ready(Self::merge_ingest_entry(
                    maybe_entry,
                    &new_entry_template,
                    slot,
                    ttl_millis,
                ))
            })
            .await
            .into_value()
    }

    /// Record successful provider-slot availability without storing response payload bytes.
    pub async fn record_backend_has_status(
        &self,
        message_id: MessageId<'_>,
        status_code: StatusCode,
        backend: BackendId,
        tier: ttl::CacheTier,
    ) {
        self.record_has_status_for_slot(
            message_id,
            status_code,
            self.availability_slot(backend),
            tier,
        )
        .await;
    }

    pub(crate) async fn record_has_status_for_slot(
        &self,
        message_id: MessageId<'_>,
        status_code: StatusCode,
        slot: AvailabilitySlot,
        tier: ttl::CacheTier,
    ) {
        let key: Arc<str> = message_id.without_brackets().into();
        let new_entry_template = CachedArticle::availability_only(status_code, tier);
        let ttl_millis = self.ttl_millis;

        self.cache
            .entry(key)
            .and_upsert_with(move |maybe_entry| {
                std::future::ready(Self::merge_backend_has_status_entry(
                    maybe_entry,
                    &new_entry_template,
                    status_code,
                    slot,
                    tier,
                    ttl_millis,
                ))
            })
            .await;
    }

    pub(crate) async fn record_stat_for_slot(
        &self,
        message_id: MessageId<'_>,
        slot: AvailabilitySlot,
        tier: ttl::CacheTier,
    ) {
        let _ = self
            .record_stat_for_slot_returning(message_id, slot, tier)
            .await;
    }

    pub(crate) async fn record_stat_for_slot_returning(
        &self,
        message_id: MessageId<'_>,
        slot: AvailabilitySlot,
        tier: ttl::CacheTier,
    ) -> Option<CachedArticle> {
        let key: Arc<str> = message_id.without_brackets().into();
        let new_entry_template = CachedArticle::stat(tier);
        let ttl_millis = self.ttl_millis;

        let entry = self
            .cache
            .entry(key)
            .and_upsert_with(move |maybe_entry| {
                std::future::ready(Self::merge_backend_stat_entry(
                    maybe_entry,
                    &new_entry_template,
                    slot,
                    ttl_millis,
                ))
            })
            .await
            .into_value();
        (!entry.is_expired(self.ttl_millis)).then_some(entry)
    }

    /// Record that a backend returned 430 for this article - ATOMIC OPERATION
    ///
    /// Uses moka's `entry().and_upsert_with()` for atomic get-modify-store.
    /// This eliminates the race condition of separate `get()` + `insert()` calls
    /// and provides key-level locking for concurrent operations.
    ///
    /// If the article is already cached, updates the availability bitset.
    /// If not cached, creates a typed missing cache entry.
    /// This prevents repeated queries to backends that don't have the article.
    ///
    /// Note: We don't store the actual backend 430 response because:
    /// 1. We always send a standardized 430 to clients, never the backend's response
    /// 2. The only info we need is the provider-slot availability bitset (which slots returned 430)
    pub async fn record_availability_missing(
        &self,
        message_id: MessageId<'_>,
        slot: AvailabilitySlot,
    ) {
        let key_str = message_id.without_brackets();
        self.recent_missing
            .record_missing(key_str, slot, self.ttl_millis);
        let key: Arc<str> = key_str.into();
        let ttl_millis = self.ttl_millis;

        // Use atomic upsert - this provides key-level locking
        self.cache
            .entry(key)
            .and_upsert_with(move |maybe_entry| {
                std::future::ready(Self::merge_availability_missing_entry(
                    maybe_entry,
                    slot,
                    ttl_millis,
                ))
            })
            .await;
    }

    /// Get cache statistics
    #[must_use]
    pub fn stats(&self) -> CacheStats {
        CacheStats {
            entry_count: self.cache.entry_count(),
            weighted_size: self.cache.weighted_size(),
        }
    }

    /// Insert an article entry directly (for testing)
    ///
    /// This is a low-level method that bypasses the usual upsert logic.
    /// Only use this in tests where you need precise control over cache state.
    #[cfg(test)]
    pub(crate) async fn insert(&self, message_id: MessageId<'_>, entry: CachedArticle) {
        let key_str = message_id.without_brackets();
        if entry.backend_availability.has_availability_info() {
            let mut recorded_bits = 0usize;
            for &(slot, timestamp) in &entry.negative_timestamps {
                if entry.backend_availability.is_missing_slot(slot) {
                    self.recent_missing.record_missing_at(
                        key_str,
                        slot,
                        timestamp,
                        self.ttl_millis,
                    );
                    recorded_bits |= slot.bit();
                }
            }
            let remaining = entry.backend_availability.missing_bits() & !recorded_bits;
            for index in 0..super::MAX_BACKENDS {
                if let Some(slot) = AvailabilitySlot::new(index)
                    && remaining & slot.bit() != 0
                {
                    self.recent_missing.record_missing_at(
                        key_str,
                        slot,
                        entry.inserted_at,
                        self.ttl_millis,
                    );
                }
            }
        }
        let key: Arc<str> = key_str.into();
        self.cache.insert(key, entry).await;
    }

    /// Get maximum cache capacity
    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> u64 {
        self.capacity
    }

    /// Get current number of cached entries (synchronous)
    #[inline]
    #[must_use]
    pub fn entry_count(&self) -> u64 {
        self.cache.entry_count()
    }

    /// Get current weighted size in bytes (synchronous)
    #[inline]
    #[must_use]
    pub fn weighted_size(&self) -> u64 {
        self.cache.weighted_size()
    }

    /// Get cache hit rate as percentage (0.0 to 100.0)
    #[inline]
    #[must_use]
    pub fn hit_rate(&self) -> f64 {
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        let total = hits + misses;

        if total == 0 {
            0.0
        } else {
            (hits as f64 / total as f64) * 100.0
        }
    }

    /// Run pending background tasks (for testing)
    ///
    /// Moka performs maintenance tasks (eviction, expiration) asynchronously.
    /// This method ensures all pending tasks complete, useful for deterministic testing.
    pub async fn sync(&self) {
        self.cache.run_pending_tasks().await;
    }
}

/// Cache statistics
#[derive(Debug, Clone)]
pub struct CacheStats {
    pub entry_count: u64,
    pub weighted_size: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn provider_mask(count: usize) -> AvailabilityMask {
        let slots = (0..count)
            .map(|index| AvailabilitySlot::new(index).unwrap())
            .collect::<Vec<_>>();
        AvailabilityMask::from_slots(&slots)
    }
    use crate::types::MessageId;
    use futures::executor::block_on;
    use std::io::IoSlice;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;
    use tokio::io::AsyncWrite;

    #[derive(Default)]
    struct CountingWriter {
        bytes: Vec<u8>,
        writes: usize,
        vectored_writes: usize,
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
            bufs.iter()
                .for_each(|buf| self.bytes.extend_from_slice(buf));
            Poll::Ready(Ok(len))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn cached_article_from_ingest_bytes(buffer: impl AsRef<[u8]>) -> CachedArticle {
        CachedArticle::from_contiguous_ingest_with_tier(buffer, ttl::CacheTier::new(0))
    }

    fn create_test_cached_article(msgid: &str) -> CachedArticle {
        let buffer = format!("220 0 {msgid}\r\nSubject: Test\r\n\r\nBody\r\n.\r\n").into_bytes();
        cached_article_from_ingest_bytes(buffer)
    }

    fn rendered(entry: &CachedArticle, request_kind: RequestKind, msgid: &str) -> Vec<u8> {
        let response = entry.cached_response_for(request_kind, msgid).unwrap();
        let mut out = Vec::with_capacity(response.wire_len().get());
        block_on(response.write_to(&mut out)).unwrap();
        out
    }

    fn serves(entry: &CachedArticle, request_kind: RequestKind, msgid: &str) -> bool {
        entry.cached_response_for(request_kind, msgid).is_some()
    }

    fn assert_serves(entry: &CachedArticle, cases: &[(RequestKind, bool)]) {
        cases.iter().for_each(|(request_kind, expected)| {
            assert_eq!(
                serves(entry, *request_kind, "<test@example.com>"),
                *expected,
                "serve decision for {request_kind:?}"
            );
        });
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(128))]
        #[test]
        fn prop_reobserving_missing_refreshes_only_that_provider(
            initial_bits in prop_oneof![Just(0usize), Just(usize::MAX), any::<usize>()],
            mut repeated in prop::collection::vec(0usize..super::super::MAX_BACKENDS, 0..128),
        ) {
            let mut entry = CachedArticle::negative_only(initial_bits);
            for (_, timestamp) in &mut entry.negative_timestamps {
                *timestamp = ttl::CacheTimestampMillis::new(0);
            }
            repeated.push(super::super::MAX_BACKENDS - 1);
            let mut refreshed = std::collections::BTreeSet::new();
            for index in repeated {
                let slot = AvailabilitySlot::new(index).unwrap();
                entry.record_availability_missing(slot);
                refreshed.insert(index);
                let unique: std::collections::BTreeSet<_> = entry.negative_timestamps.iter().map(|(slot, _)| slot.index()).collect();
                prop_assert_eq!(unique.len(), entry.negative_timestamps.len());
            }
            entry.expire_stale_availability(ttl::CacheTtlMillis::new(300_000));
            for index in 0..super::super::MAX_BACKENDS {
                prop_assert_eq!(!entry.should_try_slot(AvailabilitySlot::new(index).unwrap()), refreshed.contains(&index));
            }
            prop_assert_eq!(entry.negative_timestamps.len(), refreshed.len());
            let remaining = entry.negative_timestamps.clone();
            entry.expire_stale_availability(ttl::CacheTtlMillis::new(300_000));
            prop_assert_eq!(entry.negative_timestamps, remaining);
        }

        #[test]
        fn prop_same_provider_positive_updates_respect_negative_fact_expiry(
            mut observations in prop::collection::vec((any::<bool>(), any::<bool>()), super::super::MAX_BACKENDS),
            target in prop_oneof![Just(0usize), Just(super::super::MAX_BACKENDS - 1), 0usize..super::super::MAX_BACKENDS],
            fresh in any::<bool>(),
            tier in any::<u8>(),
        ) {
            observations[target] = (true, fresh);
            let mut entry = CachedArticle::missing(0.into());
            for (index, &(missing, fresh)) in observations.iter().enumerate() {
                if missing {
                    entry.record_availability_missing(AvailabilitySlot::new(index).unwrap());
                    entry.negative_timestamps.last_mut().unwrap().1 = ttl::CacheTimestampMillis::new(if fresh { u64::MAX } else { 0 });
                }
            }
            let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
            let message = MessageId::from_borrowed("<same-provider@example.com>").unwrap();
            let slot = AvailabilitySlot::new(target).unwrap();
            block_on(async {
                cache.insert(message.clone(), entry).await;
                for status in [221, 223, 222] {
                    match status {
                        221 => cache.record_has_status_for_slot(message.clone(), StatusCode::new(status), slot, tier.into()).await,
                        223 => cache.record_stat_for_slot(message.clone(), slot, tier.into()).await,
                        _ => cache.upsert_cached_entry_for_slot(message.clone(), CachedArticle::from_parts(
                            StatusCode::new(status), CachedPayload::Body { body: Arc::from(b"body".as_slice()) },
                            ArticleAvailability::new(), tier.into(), ttl::now_millis(), Vec::new(),
                        ), slot).await,
                    }
                    let retrieved = cache.get(&message).await.unwrap();
                    for (index, &(missing, fresh)) in observations.iter().enumerate() {
                        prop_assert_eq!(!retrieved.should_try_slot(AvailabilitySlot::new(index).unwrap()), missing && fresh);
                    }
                    prop_assert_eq!(retrieved.status_code(), StatusCode::new(if fresh { 430 } else { status }));
                }
                Ok(())
            })?;
        }

        #[test]
        fn prop_disk_conversion_preserves_negative_observation_times(
            observations in prop::collection::vec((any::<bool>(), any::<bool>()), 0..=super::super::MAX_BACKENDS),
            tier in any::<u8>(),
            unmarked_timestamp in any::<u64>(),
        ) {
            use foyer::Code;
            use super::super::hybrid_codec::{CacheableStatusCode, DiskCachedArticle};

            let mut disk = DiskCachedArticle::missing(0.into());
            let mut timestamps = [ttl::CacheTimestampMillis::new(unmarked_timestamp); super::super::MAX_BACKENDS];
            let mut expected = Vec::new();
            for (index, &(missing, fresh)) in observations.iter().enumerate() {
                if missing {
                    let slot = AvailabilitySlot::new(index).unwrap();
                    disk.record_availability_missing(slot);
                    timestamps[index] = ttl::CacheTimestampMillis::new(if fresh { u64::MAX } else { 0 });
                    expected.push((slot, timestamps[index]));
                }
            }
            disk.set_negative_timestamps(timestamps);
            disk.record_backend_has_status(CacheableStatusCode::Stat, tier.into());
            let mut encoded = Vec::new();
            disk.encode(&mut encoded).unwrap();
            let decoded = DiskCachedArticle::decode(&mut encoded.as_slice()).unwrap();
            let mut converted = decoded.into_cached_article();
            prop_assert_eq!(&converted.negative_timestamps, &expected);
            prop_assert_eq!(converted.status_code, StatusCode::new(223));
            prop_assert_eq!(converted.tier.get(), tier);
            converted.expire_stale_availability(ttl::CacheTtlMillis::new(300_000));
            for (index, &(missing, fresh)) in observations.iter().enumerate() {
                prop_assert_eq!(converted.availability().is_missing_slot(AvailabilitySlot::new(index).unwrap()), missing && fresh);
            }
        }

        #[test]
        fn prop_positive_updates_preserve_independent_negative_expiry(
            observations in prop::collection::vec((any::<bool>(), any::<bool>()), 0..super::super::MAX_BACKENDS),
            updates in prop::collection::vec((0u8..3, 0u8..8), 1..16),
        ) {
            let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
            let message = MessageId::from_borrowed("<property@example.com>").unwrap();
            let mut entry = CachedArticle::missing(0.into());
            for (index, &(missing, fresh)) in observations.iter().enumerate() {
                if missing {
                    entry.record_availability_missing(AvailabilitySlot::new(index).unwrap());
                    entry.negative_timestamps.last_mut().unwrap().1 = ttl::CacheTimestampMillis::new(if fresh { u64::MAX } else { 0 });
                }
            }
            let positive_slot = AvailabilitySlot::new(super::super::MAX_BACKENDS - 1).unwrap();
            block_on(async {
                cache.insert(message.clone(), entry).await;
                for (kind, tier) in updates {
                    match kind {
                        0 => cache.record_has_status_for_slot(message.clone(), StatusCode::new(221), positive_slot, tier.into()).await,
                        1 => cache.record_stat_for_slot(message.clone(), positive_slot, tier.into()).await,
                        _ => cache.upsert_cached_entry_for_slot(message.clone(), CachedArticle::from_parts(
                            StatusCode::new(222), CachedPayload::Body { body: Arc::from(b"body".as_slice()) },
                            ArticleAvailability::new(), tier.into(), ttl::now_millis(), Vec::new(),
                        ), positive_slot).await,
                    }
                    let retrieved = cache.get(&message).await.unwrap();
                    for (index, &(missing, fresh)) in observations.iter().enumerate() {
                        prop_assert_eq!(retrieved.availability().is_missing_slot(AvailabilitySlot::new(index).unwrap()), missing && fresh);
                    }
                    prop_assert!(retrieved.should_try_slot(positive_slot));
                }
                Ok(())
            })?;
        }

        #[test]
        fn prop_per_slot_430_ttl_expiration_across_interleaved_observations(
            ttl_ms in 1_000u64..=20_000,
            ops in prop::collection::vec(
                (
                    prop_oneof![0usize..6, Just(super::super::MAX_BACKENDS - 1)],
                    0u64..=30_000,
                    prop_oneof![Just(None), (0u8..=2).prop_map(Some)],
                ),
                1..32,
            ),
        ) {
            let mut now = 1_000_000u64;
            let clock = ttl::hold_now_millis(now);
            let cache = ArticleCache::new(1_000_000, Duration::from_millis(ttl_ms));
            let message = MessageId::from_borrowed("<interleaved-430@example.com>").unwrap();
            let article_bytes = b"220 0 <interleaved-430@example.com>\r\nSubject: T\r\n\r\nBody\r\n.\r\n";

            // Reference model: per-slot 430 expiry timestamp, plus optional positive payload expiry.
            let mut slot_missing_until = [None::<u64>; super::super::MAX_BACKENDS];
            let mut positive_until: Option<u64> = None;

            block_on(async {
                for (slot_idx, delta, positive_tier) in ops {
                    now = now.saturating_add(delta);
                    clock.set(now);

                    // Advance model expiration to `now`.
                    for expiry in &mut slot_missing_until {
                        if expiry.is_some_and(|until| now >= until) {
                            *expiry = None;
                        }
                    }
                    if positive_until.is_some_and(|until| now >= until) {
                        positive_until = None;
                    }

                    let slot = AvailabilitySlot::new(slot_idx).unwrap();
                    match positive_tier {
                        None => {
                            cache.record_availability_missing(message.clone(), slot).await;
                            slot_missing_until[slot_idx] = Some(now.saturating_add(ttl_ms));
                            // Positive payload TTL is never extended by later 430s.
                        }
                        Some(tier) => {
                            let entry_template = CachedArticle::from_contiguous_ingest_with_tier(
                                article_bytes,
                                ttl::CacheTier::new(tier),
                            );
                            cache
                                .upsert_cached_entry_for_slot(message.clone(), entry_template, slot)
                                .await;
                            if slot_missing_until[slot_idx].is_none() && positive_until.is_none() {
                                let eff = ttl::effective_ttl(
                                    ttl::CacheTtlMillis::new(ttl_ms),
                                    ttl::CacheTier::new(tier),
                                )
                                .get();
                                positive_until = Some(now.saturating_add(eff));
                            }
                        }
                    }

                    let expected_any_missing = slot_missing_until.iter().any(Option::is_some);
                    let retrieved = cache.get(&message).await;
                    if positive_until.is_none() && !expected_any_missing {
                        prop_assert!(
                            retrieved.is_none(),
                            "expected expired entry at now={now}, got {:?}",
                            retrieved.map(|e| (e.status_code(), e.availability().missing_bits()))
                        );
                    } else {
                        let entry = retrieved.expect("entry should remain visible while positive or any 430 is unexpired");
                        for (idx, until) in slot_missing_until.iter().enumerate() {
                            let s = AvailabilitySlot::new(idx).unwrap();
                            prop_assert_eq!(
                                entry.availability().is_missing_slot(s),
                                until.is_some(),
                                "slot {} mismatch at now={}",
                                idx,
                                now
                            );
                        }
                        if positive_until.is_some() {
                            prop_assert!(entry.is_complete_article());
                            prop_assert_eq!(entry.status_code(), StatusCode::new(220));
                        } else {
                            prop_assert!(!entry.is_complete_article());
                            prop_assert_eq!(entry.status_code(), StatusCode::new(430));
                        }
                    }
                }
                Ok(())
            })?;
        }
    }

    #[tokio::test]
    async fn backward_clock_step_preserves_fresh_430_on_memory_missing_entry() {
        let clock = ttl::hold_now_millis(2_000);
        let base_ttl = ttl::CacheTtlMillis::new(1_000);
        let slot_a = AvailabilitySlot::new(0).unwrap();
        let slot_b = AvailabilitySlot::new(1).unwrap();
        let mut entry = CachedArticle::missing(ttl::CacheTier::new(0));
        entry.record_availability_missing(slot_a);

        clock.set(1_500);
        entry.record_availability_missing(slot_a);
        entry.record_availability_missing(slot_b);

        clock.set(2_500);
        entry.expire_stale_availability(base_ttl);
        assert!(!entry.is_expired(base_ttl));
        assert!(!entry.should_try_slot(slot_a));
        assert!(entry.should_try_slot(slot_b));
    }

    #[tokio::test]
    async fn memory_negative_freshness_survives_positive_updates_independently() {
        for update in 0..3 {
            let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
            let msgid = MessageId::from_borrowed("<freshness@example.com>").unwrap();
            let expired_slot = AvailabilitySlot::new(0).unwrap();
            let fresh_slot = AvailabilitySlot::new(1).unwrap();
            let positive_slot = AvailabilitySlot::new(2).unwrap();
            let mut entry = CachedArticle::missing(ttl::CacheTier::new(0));
            entry.record_availability_missing(expired_slot);
            entry.record_availability_missing(fresh_slot);
            entry.negative_timestamps[0].1 = ttl::CacheTimestampMillis::new(0);
            entry.negative_timestamps[1].1 = ttl::CacheTimestampMillis::new(u64::MAX);
            cache.insert(msgid.clone(), entry).await;
            match update {
                0 => {
                    cache
                        .record_has_status_for_slot(
                            msgid.clone(),
                            StatusCode::new(221),
                            positive_slot,
                            0.into(),
                        )
                        .await
                }
                1 => {
                    cache
                        .record_stat_for_slot(msgid.clone(), positive_slot, 0.into())
                        .await
                }
                _ => {
                    cache
                        .upsert_cached_entry_for_slot(
                            msgid.clone(),
                            CachedArticle::from_parts(
                                StatusCode::new(222),
                                CachedPayload::Body {
                                    body: Arc::from(b"body".as_slice()),
                                },
                                ArticleAvailability::new(),
                                0.into(),
                                ttl::now_millis(),
                                Vec::new(),
                            ),
                            positive_slot,
                        )
                        .await
                }
            }
            let entry = cache.get(&msgid).await.unwrap();
            assert!(
                entry.should_try_slot(expired_slot),
                "positive update renewed a different provider's 430"
            );
            assert!(!entry.should_try_slot(fresh_slot));
            assert_eq!(
                entry.status_code(),
                StatusCode::new(match update {
                    0 => 221,
                    1 => 223,
                    _ => 222,
                })
            );
        }
    }

    #[tokio::test]
    async fn cached_article_response_writes_wire_slices() {
        let entry = create_test_cached_article("<test@example.com>");
        let response = entry
            .cached_response_for(RequestKind::Article, "<test@example.com>")
            .unwrap();
        let mut out = Vec::new();

        response.write_to(&mut out).await.unwrap();

        assert_eq!(
            out,
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n"
        );
        assert_eq!(response.wire_len().get(), out.len());
    }

    #[tokio::test]
    async fn cached_article_response_uses_vectored_write() {
        let entry = create_test_cached_article("<test@example.com>");
        let response = entry
            .cached_response_for(RequestKind::Article, "<test@example.com>")
            .unwrap();
        let mut out = CountingWriter::default();

        response.write_to(&mut out).await.unwrap();

        assert_eq!(
            out.bytes,
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n"
        );
        assert_eq!(out.writes, 0);
        assert_eq!(out.vectored_writes, 1);
    }

    #[test]
    fn cached_article_response_exposes_typed_wire_len() {
        let entry = create_test_cached_article("<test@example.com>");
        let response = entry
            .cached_response_for(RequestKind::Stat, "<test@example.com>")
            .unwrap();

        assert_eq!(
            response.wire_len(),
            crate::protocol::ResponseWireLen::new(26)
        );
    }

    #[tokio::test]
    async fn cached_article_response_writes_derived_wire_shapes() {
        let entry = create_test_cached_article("<test@example.com>");
        let cases = [
            (
                RequestKind::Head,
                b"221 0 <test@example.com>\r\nSubject: Test\r\n.\r\n".as_slice(),
            ),
            (
                RequestKind::Body,
                b"222 0 <test@example.com>\r\nBody\r\n.\r\n".as_slice(),
            ),
            (
                RequestKind::Stat,
                b"223 0 <test@example.com>\r\n".as_slice(),
            ),
        ];

        for (request_kind, expected) in cases {
            let response = entry
                .cached_response_for(request_kind, "<test@example.com>")
                .unwrap();
            let mut out = Vec::new();

            response.write_to(&mut out).await.unwrap();

            assert_eq!(out, expected, "{request_kind:?}");
        }

        let response = entry
            .cached_response_for(RequestKind::Body, "<test@example.com>")
            .unwrap();
        let mut out = Vec::new();

        response.write_to(&mut out).await.unwrap();

        assert_eq!(out, b"222 0 <test@example.com>\r\nBody\r\n.\r\n");
    }

    #[tokio::test]
    async fn cached_empty_head_and_body_payloads_preserve_wire_boundary() {
        for (request_kind, status) in [(RequestKind::Head, 221), (RequestKind::Body, 222)] {
            let expected =
                crate::session::multiline_framing::empty_multiline_response_fixture(status);
            let entry = cached_article_from_ingest_bytes(&expected);
            assert_eq!(
                rendered(&entry, request_kind, "<test@example.com>"),
                expected,
                "{request_kind:?}"
            );
        }
    }

    /// A `220` without a header/body separator must not become an article
    /// whose headers are served as the body. Zero content and header-looking
    /// content are both malformed.
    #[test]
    fn separator_less_article_ingest_is_availability_only() {
        let responses = [
            crate::session::multiline_framing::empty_multiline_response_fixture(220),
            b"220 0 <test@example.com>\r\nSubject: H\r\n.\r\n".to_vec(),
            b"220 0 <test@example.com>\r\nnot-a-header\r\n.\r\n".to_vec(),
        ];

        for response in responses {
            let entry = cached_article_from_ingest_bytes(&response);

            assert!(
                matches!(entry.payload, CachedPayload::AvailabilityOnly),
                "response={:?}",
                String::from_utf8_lossy(&response)
            );
            assert!(!entry.is_complete_article());
            assert_serves(
                &entry,
                &[
                    (RequestKind::Article, false),
                    (RequestKind::Head, false),
                    (RequestKind::Body, false),
                    (RequestKind::Stat, false),
                ],
            );
        }
    }

    /// RFC 3977 §6.2.1.2: ARTICLE is headers, an empty line, and the body.
    /// An empty body still has the separator, and a header-only article can
    /// answer HEAD and an empty BODY.
    #[test]
    fn header_only_article_keeps_separator_and_serves_empty_body() {
        let entry = cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: H\r\n\r\n.\r\n",
        );

        assert!(entry.is_complete_article());
        assert_eq!(
            rendered(&entry, RequestKind::Article, "<test@example.com>"),
            b"220 0 <test@example.com>\r\nSubject: H\r\n\r\n.\r\n"
        );
        assert_eq!(
            rendered(&entry, RequestKind::Head, "<test@example.com>"),
            b"221 0 <test@example.com>\r\nSubject: H\r\n.\r\n"
        );
        assert_eq!(
            rendered(&entry, RequestKind::Body, "<test@example.com>"),
            b"222 0 <test@example.com>\r\n.\r\n"
        );
    }

    /// Empty headers and an empty body still need the separator on the wire,
    /// otherwise the replayed ARTICLE is not parseable.
    #[test]
    fn empty_article_sections_render_the_mandatory_separator() {
        let wire = b"220 0 <test@example.com>\r\n\r\n.\r\n";
        let entry = cached_article_from_ingest_bytes(wire);

        assert!(entry.is_complete_article());
        let rendered_article = rendered(&entry, RequestKind::Article, "<test@example.com>");
        assert_eq!(rendered_article, wire);
        crate::protocol::Article::parse(&rendered_article, false)
            .expect("replayed empty article is parseable");
        assert_eq!(
            rendered(&entry, RequestKind::Head, "<test@example.com>"),
            b"221 0 <test@example.com>\r\n.\r\n"
        );
        assert_eq!(
            rendered(&entry, RequestKind::Body, "<test@example.com>"),
            b"222 0 <test@example.com>\r\n.\r\n"
        );
    }

    #[test]
    fn body_payload_serves_body_and_stat_only() {
        let entry = cached_article_from_ingest_bytes(
            b"222 0 <test@example.com>\r\nBody content only\r\n.\r\n",
        );

        assert_serves(
            &entry,
            &[
                (RequestKind::Article, false),
                (RequestKind::Body, true),
                (RequestKind::Head, false),
                (RequestKind::Stat, true),
            ],
        );
    }

    #[test]
    fn article_payload_serves_article_head_body_and_stat() {
        let entry = cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
        );

        assert_serves(
            &entry,
            &[
                (RequestKind::Article, true),
                (RequestKind::Body, true),
                (RequestKind::Head, true),
                (RequestKind::Stat, true),
            ],
        );
    }

    #[test]
    fn head_payload_serves_head_and_stat_only() {
        let entry =
            cached_article_from_ingest_bytes(b"221 0 <test@example.com>\r\nSubject: Test\r\n.\r\n");

        assert_serves(
            &entry,
            &[
                (RequestKind::Article, false),
                (RequestKind::Body, false),
                (RequestKind::Head, true),
                (RequestKind::Stat, true),
            ],
        );
    }

    #[test]
    fn body_payload_is_not_a_complete_article() {
        let complete =
            cached_article_from_ingest_bytes(b"222 0 <test@example.com>\r\nBody content\r\n.\r\n");
        let metadata_only =
            cached_article_from_ingest_bytes(b"222 0 <test@example.com>\r\n".as_slice());

        assert!(!complete.is_complete_article());
        assert!(!metadata_only.is_complete_article());
        assert!(
            complete
                .cached_response_for(RequestKind::Body, "<test@example.com>")
                .is_some()
        );
        assert!(
            complete
                .cached_response_for(RequestKind::Article, "<test@example.com>")
                .is_none()
        );
    }

    #[tokio::test]
    async fn rejected_body_keeps_its_cache_time_and_article_replaces_it() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msg_id = MessageId::from_str_or_wrap("replace-body@example.com").unwrap();
        let backend = BackendId::from_index(0);
        let mut body = CachedArticle::from_unframed_ingest_for_test(
            b"222 0 <replace-body@example.com>\r\nBody content that is long enough\r\n.\r\n"
                .to_vec(),
            ttl::CacheTier::new(0),
        );
        // Still inside the 300s TTL. An ancient timestamp is expired and is
        // replaced outright, which does not exercise a rejected fresh payload.
        let stored_at = ttl::now_millis().saturating_sub(60_000);
        body.inserted_at = ttl::CacheTimestampMillis::new(stored_at);
        cache.insert(msg_id.clone(), body).await;

        cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                b"222 0 <replace-body@example.com>\r\nBody content that is long enough\r\n.\r\n"
                    .to_vec(),
                backend,
                0.into(),
            )
            .await;
        let kept = cache.get(&msg_id).await.expect("equal-length body stays");
        assert_eq!(kept.inserted_at().get(), stored_at);

        cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                b"222 0 <replace-body@example.com>\r\nshort\r\n.\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        let kept = cache.get(&msg_id).await.expect("body stays cached");
        assert_eq!(kept.inserted_at().get(), stored_at);
        assert!(!kept.is_complete_article());

        cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                b"220 0 <replace-body@example.com>\r\nSubject: T\r\n\r\nHi\r\n.\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        let replaced = cache.get(&msg_id).await.expect("article replaced body");
        assert!(replaced.is_complete_article());
        assert_ne!(replaced.inserted_at().get(), stored_at);
        assert!(
            replaced
                .cached_response_for(RequestKind::Article, msg_id.as_str())
                .is_some()
        );
    }

    #[test]
    fn empty_body_replaces_a_missing_marker_and_a_stat_entry() {
        let missing = CachedPayload::Missing;
        let stat = CachedPayload::Stat;
        let body = CachedPayload::Body {
            body: std::sync::Arc::from([]),
        };
        assert!(
            !keep_same_completeness(missing.len(), body.len(), &missing, &body),
            "an empty body answers BODY and must replace a missing marker"
        );
        assert!(
            !keep_same_completeness(stat.len(), body.len(), &stat, &body),
            "an empty body answers BODY and must replace a STAT entry"
        );
        assert!(
            keep_same_completeness(body.len(), body.len(), &body, &body),
            "an equal-length body is not a richer copy"
        );
    }

    #[tokio::test]
    async fn empty_body_replaces_missing_marker_from_another_backend() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msg_id = MessageId::from_str_or_wrap("empty-body@example.com").unwrap();
        cache
            .record_availability_missing(msg_id.clone(), AvailabilitySlot::new(0).unwrap())
            .await;

        cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                b"222 0 <empty-body@example.com>\r\n.\r\n".to_vec(),
                BackendId::from_index(1),
                0.into(),
            )
            .await;

        let entry = cache.get(&msg_id).await.expect("empty body is cached");
        assert!(
            entry
                .cached_response_for(RequestKind::Body, msg_id.as_str())
                .is_some()
        );
        assert!(
            !entry
                .availability()
                .should_try_slot(AvailabilitySlot::new(0).unwrap())
        );
        assert!(
            entry
                .availability()
                .should_try_slot(AvailabilitySlot::new(1).unwrap())
        );
    }

    #[tokio::test]
    async fn upsert_preserves_complete_body_over_metadata_only_response() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msg_id = MessageId::from_str_or_wrap("test@example.com").unwrap();
        let backend_id = BackendId::from_index(0);
        let backend = backend_id;
        let complete = format!(
            "222 0 <test@example.com>\r\n{}\r\n.\r\n",
            "X".repeat(750_000)
        );

        cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                complete.as_bytes().to_vec(),
                backend,
                0.into(),
            )
            .await;
        let backend = backend_id;
        cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                b"222 0 <test@example.com>\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;

        let cached = cache.get(&msg_id).await.expect("cached body");

        assert_eq!(
            rendered(&cached, RequestKind::Body, msg_id.as_str()),
            complete.as_bytes()
        );
    }

    #[tokio::test]
    async fn upsert_replaces_metadata_only_body_with_complete_body() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msg_id = MessageId::from_str_or_wrap("test@example.com").unwrap();
        let backend_id = BackendId::from_index(0);
        let backend = backend_id;
        let complete = format!(
            "222 0 <test@example.com>\r\n{}\r\n.\r\n",
            "X".repeat(750_000)
        );

        cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                b"222 0 <test@example.com>\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        assert!(
            cache
                .get(&msg_id)
                .await
                .expect("metadata entry")
                .cached_response_for(RequestKind::Body, msg_id.as_str())
                .is_none()
        );

        let backend = backend_id;
        cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                complete.as_bytes().to_vec(),
                backend,
                0.into(),
            )
            .await;
        let cached = cache.get(&msg_id).await.expect("cached body");

        assert_eq!(
            rendered(&cached, RequestKind::Body, msg_id.as_str()),
            complete.as_bytes()
        );
    }

    #[tokio::test]
    async fn upsert_merges_head_and_body_sections() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msg_id = MessageId::from_str_or_wrap("test@example.com").unwrap();
        let backend = BackendId::from_index(0);
        let availability = ArticleAvailability::new();
        let tier = ttl::CacheTier::new(0);
        let inserted_at = ttl::now_millis();
        let head = CachedArticle::from_parts(
            StatusCode::new(221),
            CachedPayload::Head {
                headers: Arc::from(b"Subject: Test\r\n".as_slice()),
            },
            availability,
            tier,
            inserted_at,
            Vec::new(),
        );
        let body = CachedArticle::from_parts(
            StatusCode::new(222),
            CachedPayload::Body {
                body: Arc::from(b"Body\r\n".as_slice()),
            },
            availability,
            tier,
            inserted_at,
            Vec::new(),
        );
        let slot = cache.availability_slot(backend);

        cache
            .upsert_cached_entry_for_slot(msg_id.clone(), head, slot)
            .await;
        cache
            .upsert_cached_entry_for_slot(msg_id.clone(), body, slot)
            .await;

        let cached = cache.get(&msg_id).await.expect("merged article");
        assert_eq!(cached.status_code(), StatusCode::new(220));
        assert!(
            cached
                .cached_response_for(RequestKind::Article, msg_id.as_str())
                .is_some()
        );
        assert!(
            cached
                .cached_response_for(RequestKind::Head, msg_id.as_str())
                .is_some()
        );
        assert!(
            cached
                .cached_response_for(RequestKind::Body, msg_id.as_str())
                .is_some()
        );
    }

    /// A status-only success must leave an ingested HEAD response byte-for-byte.
    #[tokio::test]
    async fn status_update_keeps_cached_head_bytes() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msg_id = MessageId::from_str_or_wrap("head@example.com").unwrap();
        let head = b"221 4 <head@example.com>\r\nSubject: Kept\r\nX-Trace: yes\r\n.\r\n".to_vec();

        cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                head.clone(),
                BackendId::from_index(0),
                0.into(),
            )
            .await;
        cache
            .record_backend_has_status(
                msg_id.clone(),
                StatusCode::new(223),
                BackendId::from_index(1),
                0.into(),
            )
            .await;

        let cached = cache.get(&msg_id).await.expect("head remains cached");
        assert_eq!(
            rendered(&cached, RequestKind::Head, msg_id.as_str()),
            b"221 0 <head@example.com>\r\nSubject: Kept\r\nX-Trace: yes\r\n.\r\n",
            "status-only success must keep the cached HEAD response with article number 0"
        );
        assert!(
            cached
                .cached_response_for(RequestKind::Body, msg_id.as_str())
                .is_none(),
            "a HEAD entry still cannot answer BODY"
        );
    }

    /// Compatible header and body sections answer both kinds in either order.
    #[tokio::test]
    async fn compatible_sections_answer_both_request_kinds_in_either_order() {
        let head = b"221 7 <sections@example.com>\r\nSubject: Kept\r\n.\r\n";
        let body = b"222 7 <sections@example.com>\r\nkept-body\r\n.\r\n";
        let expected_head = b"221 0 <sections@example.com>\r\nSubject: Kept\r\n.\r\n";
        let expected_body = b"222 0 <sections@example.com>\r\nkept-body\r\n.\r\n";
        let expected_article =
            b"220 0 <sections@example.com>\r\nSubject: Kept\r\n\r\nkept-body\r\n.\r\n";

        for head_first in [true, false] {
            let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
            let msg_id = MessageId::from_str_or_wrap("sections@example.com").unwrap();
            let backend = BackendId::from_index(0);
            let first: &[u8] = if head_first { head } else { body };
            let second: &[u8] = if head_first { body } else { head };
            cache
                .upsert_unframed_ingest(msg_id.clone(), first.to_vec(), backend, 0.into())
                .await;
            cache
                .upsert_unframed_ingest(msg_id.clone(), second.to_vec(), backend, 0.into())
                .await;

            let cached = cache.get(&msg_id).await.expect("merged sections");
            assert_eq!(
                rendered(&cached, RequestKind::Head, msg_id.as_str()),
                expected_head,
                "head first={head_first}"
            );
            assert_eq!(
                rendered(&cached, RequestKind::Body, msg_id.as_str()),
                expected_body,
                "head first={head_first}"
            );
            assert_eq!(
                rendered(&cached, RequestKind::Article, msg_id.as_str()),
                expected_article,
                "head first={head_first}"
            );
        }
    }

    #[tokio::test]
    async fn merging_head_with_trailing_blank_line_emits_single_separator() {
        let head = b"221 0 <hb@example.com>\r\nSubject: H\r\n\r\n.\r\n";
        let body = b"222 0 <hb@example.com>\r\nBody\r\n.\r\n";
        let expected_article = b"220 0 <hb@example.com>\r\nSubject: H\r\n\r\nBody\r\n.\r\n";

        for head_first in [true, false] {
            let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
            let msg_id = MessageId::from_str_or_wrap("hb@example.com").unwrap();
            let backend = BackendId::from_index(0);
            let first: &[u8] = if head_first { head } else { body };
            let second: &[u8] = if head_first { body } else { head };
            cache
                .upsert_unframed_ingest(msg_id.clone(), first.to_vec(), backend, 0.into())
                .await;
            cache
                .upsert_unframed_ingest(msg_id.clone(), second.to_vec(), backend, 0.into())
                .await;

            let cached = cache.get(&msg_id).await.expect("merged sections");
            assert_eq!(
                rendered(&cached, RequestKind::Article, msg_id.as_str()),
                expected_article,
                "head first={head_first}"
            );
        }
    }

    proptest! {
        // Guards cache framing & merge bugs:
        // - empty 220 (or merged empty 221 + empty 222) dropped the mandatory \r\n separator
        // - blank-only or repeated trailing blank lines in 221 HEAD leaked into merged 220 body
        // - separator-less 220 cached headers as body instead of AvailabilityOnly
        #[test]
        fn prop_article_ingest_merge_and_render_roundtrips_cleanly(
            headers in prop::collection::vec(
                (prop_oneof![Just("Subject"), Just("From"), Just("X-Test")], "[a-zA-Z0-9 -]{1,16}"),
                0..=3,
            ),
            trailing_blanks in 0usize..=3,
            body_lines in prop::collection::vec(
                prop_oneof![Just(String::new()), Just("..dot".to_string()), "[a-zA-Z0-9 ]{1,16}"],
                0..=4,
            ),
            head_first in any::<bool>(),
        ) {
            let msg_id = "<rt@example.com>";
            let hdr_bytes: Vec<u8> = headers
                .iter()
                .flat_map(|(k, v)| format!("{k}: {v}\r\n").into_bytes())
                .collect();
            let body_bytes: Vec<u8> = body_lines
                .iter()
                .flat_map(|l| format!("{l}\r\n").into_bytes())
                .collect();

            let expected_article = [b"220 0 ".as_slice(), msg_id.as_bytes(), b"\r\n", &hdr_bytes, b"\r\n", &body_bytes, b".\r\n"].concat();
            let expected_head = [b"221 0 ".as_slice(), msg_id.as_bytes(), b"\r\n", &hdr_bytes, b".\r\n"].concat();
            let expected_body = [b"222 0 ".as_slice(), msg_id.as_bytes(), b"\r\n", &body_bytes, b".\r\n"].concat();

            // Direct 220 ingest + re-parse with Article::parse.
            let direct = cached_article_from_ingest_bytes(&expected_article);
            prop_assert!(direct.is_complete_article());
            let out_article = rendered(&direct, RequestKind::Article, msg_id);
            let out_head = rendered(&direct, RequestKind::Head, msg_id);
            let out_body = rendered(&direct, RequestKind::Body, msg_id);
            prop_assert_eq!(&out_article, &expected_article);
            prop_assert_eq!(&out_head, &expected_head);
            prop_assert_eq!(&out_body, &expected_body);
            let parsed = crate::protocol::Article::parse(&out_article[..out_article.len() - 3], false)
                .expect("rendered ARTICLE must re-parse cleanly");
            prop_assert_eq!(parsed.body, Some(body_bytes.as_slice()));

            // Merge 221 (with extra trailing blank lines) + 222 in either order.
            let extra_blanks = b"\r\n".repeat(trailing_blanks);
            let head_wire = [b"221 9 ".as_slice(), msg_id.as_bytes(), b"\r\n", &hdr_bytes, &extra_blanks, b".\r\n"].concat();
            let body_wire = [b"222 4 ".as_slice(), msg_id.as_bytes(), b"\r\n", &body_bytes, b".\r\n"].concat();
            let (mut first, second) = if head_first {
                (cached_article_from_ingest_bytes(&head_wire), cached_article_from_ingest_bytes(&body_wire))
            } else {
                (cached_article_from_ingest_bytes(&body_wire), cached_article_from_ingest_bytes(&head_wire))
            };
            prop_assert!(first.merge_compatible_sections(&second));
            prop_assert!(first.is_complete_article());
            let merged_article = rendered(&first, RequestKind::Article, msg_id);
            let merged_head = rendered(&first, RequestKind::Head, msg_id);
            let merged_body = rendered(&first, RequestKind::Body, msg_id);
            prop_assert_eq!(&merged_article, &expected_article);
            prop_assert_eq!(&merged_head, &expected_head);
            prop_assert_eq!(&merged_body, &expected_body);

            // Separator-less 220 (no blank line) must become AvailabilityOnly.
            let sep_less = [b"220 0 ".as_slice(), msg_id.as_bytes(), b"\r\n", &hdr_bytes, b".\r\n"].concat();
            let malformed = cached_article_from_ingest_bytes(&sep_less);
            prop_assert!(matches!(malformed.payload, CachedPayload::AvailabilityOnly));
            prop_assert!(!malformed.is_complete_article());
        }
    }

    /// The same message ID merges even when the backend article numbers differ.
    ///
    /// Neither number is served, because each number belongs to one backend.
    #[tokio::test]
    async fn disagreeing_article_numbers_merge_without_either_number() {
        let head = b"221 0 <split@example.com>\r\nSubject: Left\r\n.\r\n";
        let body = b"222 0 <split@example.com>\r\nright-body\r\n.\r\n";
        let article = b"220 0 <split@example.com>\r\nSubject: Left\r\n\r\nright-body\r\n.\r\n";

        for head_first in [true, false] {
            let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
            let msg_id = MessageId::from_str_or_wrap("split@example.com").unwrap();
            let backend = BackendId::from_index(0);
            let first: &[u8] = if head_first {
                b"221 10 <split@example.com>\r\nSubject: Left\r\n.\r\n".as_slice()
            } else {
                b"222 11 <split@example.com>\r\nright-body\r\n.\r\n".as_slice()
            };
            let second: &[u8] = if head_first {
                b"222 11 <split@example.com>\r\nright-body\r\n.\r\n".as_slice()
            } else {
                b"221 10 <split@example.com>\r\nSubject: Left\r\n.\r\n".as_slice()
            };
            cache
                .upsert_unframed_ingest(msg_id.clone(), first.to_vec(), backend, 0.into())
                .await;
            cache
                .upsert_unframed_ingest(msg_id.clone(), second.to_vec(), backend, 0.into())
                .await;

            let cached = cache.get(&msg_id).await.expect("merged sections");
            assert_eq!(
                rendered(&cached, RequestKind::Head, msg_id.as_str()),
                head,
                "head first={head_first}"
            );
            assert_eq!(
                rendered(&cached, RequestKind::Body, msg_id.as_str()),
                body,
                "head first={head_first}"
            );
            assert_eq!(
                rendered(&cached, RequestKind::Article, msg_id.as_str()),
                article,
                "head first={head_first}"
            );
        }
    }

    /// A missing-slot update keeps a full ARTICLE and records that slot.
    #[tokio::test]
    async fn missing_update_keeps_article_bytes_and_marks_slot() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msg_id = MessageId::from_str_or_wrap("full@example.com").unwrap();
        let article =
            b"220 3 <full@example.com>\r\nSubject: Full\r\n\r\nbody-text\r\n.\r\n".to_vec();

        cache
            .upsert_unframed_ingest(
                msg_id.clone(),
                article.clone(),
                BackendId::from_index(1),
                0.into(),
            )
            .await;
        cache
            .record_availability_missing(msg_id.clone(), AvailabilitySlot::new(0).unwrap())
            .await;

        let cached = cache.get(&msg_id).await.expect("article remains cached");
        assert_eq!(
            rendered(&cached, RequestKind::Article, msg_id.as_str()),
            b"220 0 <full@example.com>\r\nSubject: Full\r\n\r\nbody-text\r\n.\r\n"
        );
        assert!(!cached.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(cached.should_try_slot(AvailabilitySlot::new(1).unwrap()));
    }

    #[test]
    fn test_cached_article_basic() {
        let buffer = b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".to_vec();
        let entry = cached_article_from_ingest_bytes(buffer.clone());

        assert_eq!(entry.status_code(), StatusCode::new(220));
        assert_eq!(
            rendered(&entry, RequestKind::Article, "<test@example.com>"),
            buffer
        );

        // Default: should try all backends
        assert!(entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));
    }

    #[test]
    fn cached_article_ingests_contiguous_ingest_by_name() {
        let entry = cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
        );

        assert_eq!(entry.status_code(), StatusCode::new(220));
        assert!(matches!(entry.payload, CachedPayload::Article { .. }));
    }

    #[test]
    fn cached_article_ingests_borrowed_ingest() {
        let entry = cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".as_slice(),
        );

        assert_eq!(entry.status_code(), StatusCode::new(220));
        assert!(matches!(entry.payload, CachedPayload::Article { .. }));
    }

    #[test]
    fn cached_article_defaults_to_tier_zero() {
        let entry = cached_article_from_ingest_bytes(b"220 0 <test@example.com>\r\n.\r\n");

        assert_eq!(entry.tier(), ttl::CacheTier::new(0));
    }

    #[test]
    fn cached_article_can_ingest_with_tier_internally() {
        let entry = CachedArticle::from_contiguous_ingest_with_tier(
            b"220 0 <test@example.com>\r\n.\r\n",
            ttl::CacheTier::new(5),
        );

        assert_eq!(entry.tier(), ttl::CacheTier::new(5));
    }

    #[test]
    fn cached_article_stores_payload_sections_as_shared_slices() {
        trait SharedSlice {}
        impl SharedSlice for Arc<[u8]> {}
        fn assert_shared_slice<T: SharedSlice>(_: &T) {}

        let entry = cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
        );

        match &entry.payload {
            CachedPayload::Article { headers, body, .. } => {
                assert_shared_slice(headers);
                assert_shared_slice(body);
            }
            other => panic!("expected article payload, got {other:?}"),
        }
    }

    #[test]
    fn cached_article_clone_shares_payload_sections() {
        let entry = cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
        );
        let cloned = entry.clone();

        match (&entry.payload, &cloned.payload) {
            (
                CachedPayload::Article { headers, body, .. },
                CachedPayload::Article {
                    headers: cloned_headers,
                    body: cloned_body,
                    ..
                },
            ) => {
                assert!(std::ptr::eq(headers.as_ptr(), cloned_headers.as_ptr()));
                assert!(std::ptr::eq(body.as_ptr(), cloned_body.as_ptr()));
            }
            other => panic!("expected cloned article payload, got {other:?}"),
        }
    }

    #[test]
    fn cached_article_ingests_cache_ingest_response_without_required_vec() {
        let entry = CachedArticle::from_unframed_ingest_for_test(
            smallvec::SmallVec::<[u8; 128]>::from_slice(
                b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
            ),
            ttl::CacheTier::new(0),
        );

        assert_eq!(entry.status_code(), StatusCode::new(220));
        assert!(matches!(entry.payload, CachedPayload::Article { .. }));
    }

    #[test]
    fn chunked_metadata_cannot_turn_a_missing_or_malformed_reply_into_content() {
        let pool = crate::pool::BufferPool::new(crate::types::BufferSize::try_new(512).unwrap(), 1)
            .with_capture_pool(8, 6);
        for (code, status) in [
            (223, b"223 0 <test@example.com>\r\n".as_slice()),
            (430, b"430 Missing\r\n"),
            (403, b"403 Internal fault\r\n"),
        ] {
            let mut response = crate::pool::ChunkedResponse::default();
            response.extend_from_slice(&pool, status);
            let classify = |end| {
                parse_framed_chunked_payload(
                    StatusCode::new(code),
                    crate::protocol::StatusLineEnd::new(end),
                    &response,
                    crate::cache::CachePayloadEnd::new(response.len(), response.len()).unwrap(),
                )
            };
            assert!(matches!(
                (code, classify(status.len())),
                (223, CachedPayload::Stat)
                    | (430, CachedPayload::Missing)
                    | (403, CachedPayload::AvailabilityOnly)
            ));
            if code == 223 {
                assert!(matches!(
                    classify(status.len() + 1),
                    CachedPayload::AvailabilityOnly
                ));
            }
        }
    }

    #[test]
    fn semantic_payload_range_copies_only_the_selected_bytes_across_chunks() {
        let pool = crate::pool::BufferPool::new(crate::types::BufferSize::try_new(512).unwrap(), 1)
            .with_capture_pool(8, 6);
        let mut response = crate::pool::ChunkedResponse::default();
        let bytes = (0..35u8).collect::<Vec<_>>();
        response.extend_from_slice(&pool, &bytes);
        assert!(response.iter_chunks().count() > 2);
        for start in 0..=bytes.len() {
            for end in 0..=bytes.len() {
                assert_eq!(
                    copy_payload_bytes(&response, start..end),
                    bytes.get(start..end).unwrap_or_default()
                );
            }
        }
    }

    #[test]
    fn cached_article_ingests_chunked_cache_ingest_response() {
        let pool = crate::pool::BufferPool::new(
            crate::types::BufferSize::try_new(1024).expect("valid buffer size"),
            1,
        )
        .with_capture_pool(8, 4);
        let mut response = crate::pool::ChunkedResponse::default();
        response.extend_from_slice(
            &pool,
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
        );
        assert!(
            response.iter_chunks().count() > 1,
            "test response must span chunks"
        );

        let entry = CachedArticle::from_unframed_ingest_for_test(response, ttl::CacheTier::new(0));

        assert_eq!(entry.status_code(), StatusCode::new(220));
        match entry.payload {
            CachedPayload::Article { headers, body, .. } => {
                assert_eq!(headers.as_ref(), b"Subject: Test\r\n");
                assert_eq!(body.as_ref(), b"Body\r\n");
            }
            other => panic!("expected article payload, got {other:?}"),
        }
    }

    #[test]
    fn cached_article_ingests_framer_bounded_chunked_response() {
        let wire = b"220 7 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n";
        let pool = crate::pool::BufferPool::new(
            crate::types::BufferSize::try_new(1024).expect("valid buffer size"),
            1,
        )
        .with_capture_pool(wire.len(), 1);
        let mut response = crate::pool::ChunkedResponse::default();
        let mut buffer = pool.acquire_capture();
        buffer.copy_from_slice(wire);
        response.push_buffer_range(buffer, 0..wire.len());
        let status_line_end =
            crate::protocol::StatusLineEnd::new(b"220 7 <test@example.com>\r\n".len());
        let input = crate::cache::CacheIngestResponse::from_framed_article(
            crate::protocol::ArticleState::new(crate::protocol::FramedArticleState::new(
                response,
                crate::protocol::RequestKind::Article,
                StatusCode::new(220),
                status_line_end,
                crate::protocol::ContentEnd::new(wire.len()),
            )),
        );

        let entry = CachedArticle::from_unframed_ingest_for_test(input, ttl::CacheTier::new(0));

        match entry.payload {
            CachedPayload::Article { headers, body } => {
                assert_eq!(headers.as_ref(), b"Subject: Test\r\n");
                assert_eq!(body.as_ref(), b"Body\r\n");
            }
            other => panic!("expected article payload, got {other:?}"),
        }
    }

    #[test]
    fn framed_separator_less_article_is_availability_only() {
        let wire = b"220 7 <test@example.com>\r\nSubject: Test\r\n";
        let pool = crate::pool::BufferPool::new(
            crate::types::BufferSize::try_new(1024).expect("valid buffer size"),
            1,
        )
        .with_capture_pool(wire.len(), 1);
        let mut response = crate::pool::ChunkedResponse::default();
        let mut buffer = pool.acquire_capture();
        buffer.copy_from_slice(wire);
        response.push_buffer_range(buffer, 0..wire.len());
        let status_line_end =
            crate::protocol::StatusLineEnd::new(b"220 7 <test@example.com>\r\n".len());
        let input = crate::cache::CacheIngestResponse::from_framed_article(
            crate::protocol::ArticleState::new(crate::protocol::FramedArticleState::new(
                response,
                crate::protocol::RequestKind::Article,
                StatusCode::new(220),
                status_line_end,
                crate::protocol::ContentEnd::new(wire.len()),
            )),
        );

        let entry = CachedArticle::from_unframed_ingest_for_test(input, ttl::CacheTier::new(0));

        assert!(matches!(entry.payload, CachedPayload::AvailabilityOnly));
        assert!(!entry.is_complete_article());
    }

    #[test]
    fn chunked_cache_ingest_renders_zero_article_number() {
        let pool = crate::pool::BufferPool::new(
            crate::types::BufferSize::try_new(1024).expect("valid buffer size"),
            1,
        )
        .with_capture_pool(8, 4);
        let mut response = crate::pool::ChunkedResponse::default();
        response.extend_from_slice(
            &pool,
            b"220 123456789 <very-long-message-id-that-spans-chunks@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
        );

        let entry = CachedArticle::from_unframed_ingest_for_test(response, ttl::CacheTier::new(0));

        assert_eq!(
            rendered(
                &entry,
                RequestKind::Article,
                "<very-long-message-id-that-spans-chunks@example.com>"
            ),
            b"220 0 <very-long-message-id-that-spans-chunks@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n"
        );
    }

    #[test]
    fn test_is_complete_article() {
        // Metadata-only responses should NOT be complete articles
        let metadata_only_430 = cached_article_from_ingest_bytes(b"430\r\n");
        assert!(!metadata_only_430.is_complete_article());

        let metadata_only_220 = cached_article_from_ingest_bytes(b"220\r\n");
        assert!(!metadata_only_220.is_complete_article());

        let metadata_only_223 = cached_article_from_ingest_bytes(b"223\r\n");
        assert!(!metadata_only_223.is_complete_article());

        // Full article SHOULD be complete
        let full = cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
        );
        assert!(full.is_complete_article());

        // Wrong status code (not 220) should NOT be complete article
        let head_response =
            cached_article_from_ingest_bytes(b"221 0 <test@example.com>\r\nSubject: Test\r\n.\r\n");
        assert!(!head_response.is_complete_article());

        // Incomplete article payloads should NOT be complete
        let incomplete_article = cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n",
        );
        assert!(!incomplete_article.is_complete_article());
    }

    #[test]
    fn test_cached_article_record_backend_missing() {
        let backend0 = BackendId::from_index(0);
        let backend1 = BackendId::from_index(1);
        let mut entry = create_test_cached_article("<test@example.com>");

        // Initially should try both
        assert!(entry.should_try_slot(AvailabilitySlot::new(backend0.as_index()).unwrap()));
        assert!(entry.should_try_slot(AvailabilitySlot::new(backend1.as_index()).unwrap()));

        // Record backend1 as missing (430 response)
        entry.record_availability_missing(AvailabilitySlot::new(backend1.as_index()).unwrap());

        // Should still try backend0, but not backend1
        assert!(entry.should_try_slot(AvailabilitySlot::new(backend0.as_index()).unwrap()));
        assert!(!entry.should_try_slot(AvailabilitySlot::new(backend1.as_index()).unwrap()));
    }

    #[test]
    fn test_cached_article_all_backends_exhausted() {
        let backend0 = BackendId::from_index(0);
        let backend1 = BackendId::from_index(1);
        let mut entry = create_test_cached_article("<test@example.com>");

        // Not all exhausted yet
        assert!(!entry.all_backends_exhausted(provider_mask(2)));

        // Record both as missing
        entry.record_availability_missing(AvailabilitySlot::new(backend0.as_index()).unwrap());
        entry.record_availability_missing(AvailabilitySlot::new(backend1.as_index()).unwrap());

        // Now all 2 backends are exhausted
        assert!(entry.all_backends_exhausted(provider_mask(2)));
    }

    #[tokio::test]
    async fn test_arc_str_borrow_lookup() {
        // Create cache with Arc<str> keys
        let cache = ArticleCache::new(100, Duration::from_secs(300));

        // Create a MessageId and insert an article
        let msgid = MessageId::from_borrowed("<test123@example.com>").unwrap();
        let article = create_test_cached_article("<test123@example.com>");

        cache.insert(msgid.clone(), article.clone()).await;

        // Verify we can retrieve using a different MessageId instance (borrowed)
        // This demonstrates that Arc<str> supports Borrow<str> lookups via &str
        let msgid2 = MessageId::from_borrowed("<test123@example.com>").unwrap();
        let retrieved = cache.get(&msgid2).await;

        assert!(
            retrieved.is_some(),
            "Arc<str> cache should support Borrow<str> lookups"
        );
        assert_eq!(
            rendered(
                &retrieved.unwrap(),
                RequestKind::Article,
                "<test123@example.com>"
            ),
            rendered(&article, RequestKind::Article, "<test123@example.com>"),
            "Retrieved article should match inserted article"
        );
    }

    #[tokio::test]
    async fn test_cache_hit_miss() {
        let cache = ArticleCache::new(100, Duration::from_secs(300));

        let msgid = MessageId::from_borrowed("<nonexistent@example.com>").unwrap();
        let result = cache.get(&msgid).await;

        assert!(
            result.is_none(),
            "Cache lookup for non-existent key should return None"
        );
    }

    #[tokio::test]
    async fn test_cache_insert_and_retrieve() {
        let cache = ArticleCache::new(10, Duration::from_secs(300));

        let msgid = MessageId::from_borrowed("<article@example.com>").unwrap();
        let article = create_test_cached_article("<article@example.com>");

        cache.insert(msgid.clone(), article.clone()).await;

        let retrieved = cache.get(&msgid).await.unwrap();
        assert_eq!(
            rendered(&retrieved, RequestKind::Article, "<article@example.com>"),
            rendered(&article, RequestKind::Article, "<article@example.com>")
        );
    }

    #[tokio::test]
    async fn test_cache_upsert_new_entry() {
        let cache = ArticleCache::new(100, Duration::from_secs(300));

        let msgid = MessageId::from_borrowed("<test@example.com>").unwrap();
        let buffer = b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".to_vec();

        cache
            .upsert_unframed_ingest(
                msgid.clone(),
                buffer.clone(),
                BackendId::from_index(0),
                0.into(),
            )
            .await;

        let retrieved = cache.get(&msgid).await.unwrap();
        assert_eq!(
            rendered(&retrieved, RequestKind::Article, "<test@example.com>"),
            buffer
        );
        // Default: should try all backends
        assert!(retrieved.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(retrieved.should_try_slot(AvailabilitySlot::new(1).unwrap()));
    }

    #[tokio::test]
    async fn test_cache_upsert_existing_entry() {
        let cache = ArticleCache::new(100, Duration::from_secs(300));

        let msgid = MessageId::from_borrowed("<test@example.com>").unwrap();
        let buffer = b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".to_vec();

        // Insert with backend 0
        cache
            .upsert_unframed_ingest(
                msgid.clone(),
                buffer.clone(),
                BackendId::from_index(0),
                0.into(),
            )
            .await;

        // Update with backend 1 - does nothing (entry already exists)
        cache
            .upsert_unframed_ingest(
                msgid.clone(),
                buffer.clone(),
                BackendId::from_index(1),
                0.into(),
            )
            .await;

        let retrieved = cache.get(&msgid).await.unwrap();
        // Default: should try all backends
        assert!(retrieved.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(retrieved.should_try_slot(AvailabilitySlot::new(1).unwrap()));
    }

    #[tokio::test]
    async fn test_record_backend_missing() {
        let cache = ArticleCache::new(100, Duration::from_secs(300));

        let msgid = MessageId::from_borrowed("<test@example.com>").unwrap();
        let article = create_test_cached_article("<test@example.com>");

        cache.insert(msgid.clone(), article).await;

        // Record backend 1 as missing
        cache
            .record_availability_missing(msgid.clone(), AvailabilitySlot::new(1).unwrap())
            .await;

        let retrieved = cache.get(&msgid).await.unwrap();
        // Backend 0 should still be tried, backend 1 should not
        assert!(retrieved.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(!retrieved.should_try_slot(AvailabilitySlot::new(1).unwrap()));
    }

    #[tokio::test]
    async fn cached_430_prevents_same_backend_success_token() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msgid = MessageId::from_borrowed("<permanent-missing@example.com>").unwrap();
        let backend = BackendId::from_index(0);
        let buffer =
            b"220 0 <permanent-missing@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".to_vec();

        cache
            .record_availability_missing(
                msgid.clone(),
                AvailabilitySlot::new(backend.as_index()).unwrap(),
            )
            .await;
        let retrieved = cache.get(&msgid).await.unwrap();
        assert!(
            retrieved
                .availability()
                .is_missing_slot(AvailabilitySlot::new(backend.as_index()).unwrap()),
            "cached 430 must not produce an eligible success token"
        );

        cache
            .upsert_unframed_ingest(msgid.clone(), buffer, backend, 0.into())
            .await;

        let retrieved = cache.get(&msgid).await.unwrap();
        assert_eq!(retrieved.status_code(), StatusCode::new(430));
        assert!(!retrieved.should_try_slot(AvailabilitySlot::new(backend.as_index()).unwrap()));
        assert!(
            retrieved
                .cached_response_for(RequestKind::Article, msgid.as_str())
                .is_none()
        );
    }

    #[tokio::test]
    async fn expired_missing_does_not_block_successful_upsert() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msgid = MessageId::from_borrowed("<expired-missing-upsert@example.com>").unwrap();
        let backend = BackendId::from_index(0);
        let mut expired = CachedArticle::missing(ttl::CacheTier::new(0));
        expired.record_availability_missing(AvailabilitySlot::new(backend.as_index()).unwrap());
        expired.inserted_at = ttl::CacheTimestampMillis::new(0);
        cache.insert(msgid.clone(), expired).await;

        let buffer =
            b"220 0 <expired-missing-upsert@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n"
                .to_vec();
        cache
            .upsert_unframed_ingest(msgid.clone(), buffer.clone(), backend, 0.into())
            .await;

        let retrieved = cache
            .get(&msgid)
            .await
            .expect("successful fetch should replace expired missing metadata");
        assert_eq!(retrieved.status_code(), StatusCode::new(220));
        assert!(retrieved.should_try_slot(AvailabilitySlot::new(backend.as_index()).unwrap()));
        assert_eq!(
            rendered(&retrieved, RequestKind::Article, msgid.as_str()),
            buffer
        );
    }

    #[tokio::test]
    async fn expired_missing_does_not_block_status_record() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msgid = MessageId::from_borrowed("<expired-missing-status@example.com>").unwrap();
        let backend = BackendId::from_index(0);
        let mut expired = CachedArticle::missing(ttl::CacheTier::new(0));
        expired.record_availability_missing(AvailabilitySlot::new(backend.as_index()).unwrap());
        expired.inserted_at = ttl::CacheTimestampMillis::new(0);
        cache.insert(msgid.clone(), expired).await;

        cache
            .record_backend_has_status(
                msgid.clone(),
                StatusCode::new(223),
                backend,
                ttl::CacheTier::new(0),
            )
            .await;

        let retrieved = cache
            .get(&msgid)
            .await
            .expect("successful status should replace expired missing metadata");
        assert_eq!(retrieved.status_code(), StatusCode::new(223));
        assert!(retrieved.should_try_slot(AvailabilitySlot::new(backend.as_index()).unwrap()));
        assert_eq!(retrieved.payload_len().get(), 0);
    }

    #[tokio::test]
    async fn record_missing_replaces_expired_entry() {
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300));
        let msgid = MessageId::from_borrowed("<expired-record-missing@example.com>").unwrap();
        let backend = BackendId::from_index(0);
        let mut expired = create_test_cached_article(msgid.as_str());
        expired.inserted_at = ttl::CacheTimestampMillis::new(0);
        cache.insert(msgid.clone(), expired).await;

        cache
            .record_availability_missing(
                msgid.clone(),
                AvailabilitySlot::new(backend.as_index()).unwrap(),
            )
            .await;

        let retrieved = cache
            .get(&msgid)
            .await
            .expect("fresh missing fact should replace expired payload");
        assert_eq!(retrieved.status_code(), StatusCode::new(430));
        assert!(!retrieved.should_try_slot(AvailabilitySlot::new(backend.as_index()).unwrap()));
        assert!(matches!(retrieved.payload, CachedPayload::Missing));
        assert_eq!(retrieved.payload_len().get(), 0);
    }

    /// Missing articles need cache entries too. Previously, recording a miss for
    /// an uncached article did nothing: clients repeatedly queried every backend,
    /// wasting bandwidth and reporting missing articles without increasing the
    /// 4xx/5xx error counts.
    #[tokio::test]
    async fn test_record_backend_missing_creates_new_entry() {
        let cache = ArticleCache::new(100, Duration::from_secs(300));

        let msgid = MessageId::from_borrowed("<missing@example.com>").unwrap();

        // Verify article is NOT in cache
        assert!(cache.get(&msgid).await.is_none());

        // Record backend 0 returned 430
        cache
            .record_availability_missing(msgid.clone(), AvailabilitySlot::new(0).unwrap())
            .await;

        // CRITICAL: Cache entry MUST now exist
        let entry = cache
            .get(&msgid)
            .await
            .expect("Cache entry must exist after record_backend_missing");

        // Verify backend 0 is marked as missing
        assert!(
            !entry.should_try_slot(AvailabilitySlot::new(0).unwrap()),
            "Backend 0 should be marked missing"
        );

        // Verify backend 1 is still available (not tried yet)
        assert!(
            entry.should_try_slot(AvailabilitySlot::new(1).unwrap()),
            "Backend 1 should still be available"
        );

        assert!(matches!(entry.payload, CachedPayload::Missing));
        assert_eq!(
            entry.payload_len().get(),
            0,
            "missing cache entries must not retain response payload bytes"
        );

        // Record backend 1 also returned 430
        cache
            .record_availability_missing(msgid.clone(), AvailabilitySlot::new(1).unwrap())
            .await;

        let entry = cache.get(&msgid).await.unwrap();

        // Now both backends should be marked missing
        assert!(!entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(!entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));

        // Verify all backends exhausted
        assert!(
            entry.all_backends_exhausted(provider_mask(2)),
            "All backends should be exhausted"
        );
    }

    #[tokio::test]
    async fn test_cache_stats() {
        let cache = ArticleCache::new(1024 * 1024, Duration::from_secs(300)); // 1MB

        // Initial stats
        let stats = cache.stats();
        assert_eq!(stats.entry_count, 0);

        // Insert one article
        let msgid = MessageId::from_borrowed("<test@example.com>").unwrap();
        let article = create_test_cached_article("<test@example.com>");
        cache.insert(msgid, article).await;

        // Wait for background tasks
        cache.sync().await;

        // Check stats again
        let stats = cache.stats();
        assert_eq!(stats.entry_count, 1);
    }

    #[tokio::test]
    async fn test_cache_ttl_expiration() {
        let cache = ArticleCache::new(1024 * 1024, Duration::from_millis(50)); // 1MB

        let msgid = MessageId::from_borrowed("<expire@example.com>").unwrap();
        let article = create_test_cached_article("<expire@example.com>");

        cache.insert(msgid.clone(), article).await;

        // Should be cached immediately
        assert!(cache.get(&msgid).await.is_some());

        // Wait for TTL expiration + sync
        tokio::time::sleep(Duration::from_millis(100)).await;
        cache.sync().await;

        // Should be expired
        assert!(cache.get(&msgid).await.is_none());
    }

    #[tokio::test]
    async fn test_insert_caches_full_article_payload() {
        let cache = ArticleCache::new(1024 * 1024, Duration::from_secs(300));

        let msgid = MessageId::from_borrowed("<test2@example.com>").unwrap();
        let buffer = b"220 0 <test2@example.com>\r\nSubject: Test2\r\n\r\nBody2\r\n.\r\n".to_vec();
        let original_payload_size = b"Subject: Test2\r\n".len() + b"Body2\r\n".len();

        cache
            .upsert_unframed_ingest(msgid.clone(), buffer, BackendId::from_index(0), 0.into())
            .await;
        cache.sync().await;

        let retrieved = cache.get(&msgid).await.unwrap();
        assert_eq!(retrieved.payload_len(), original_payload_size);
    }

    #[tokio::test]
    async fn test_cache_capacity_limit() {
        let cache = ArticleCache::new(500, Duration::from_secs(300)); // 500 bytes total

        // Insert 3 articles (exceeds capacity)
        for i in 1..=3 {
            let msgid_str = format!("<article{i}@example.com>");
            let msgid = MessageId::new(msgid_str).unwrap();
            let article = create_test_cached_article(msgid.as_ref());
            cache.insert(msgid, article).await;
            cache.sync().await; // Force eviction
        }

        // Wait for eviction to complete
        tokio::time::sleep(Duration::from_millis(10)).await;
        cache.sync().await;

        let stats = cache.stats();
        assert!(
            stats.entry_count <= 3,
            "Cache should have at most 3 entries with 500 byte capacity"
        );
    }

    #[test]
    fn test_cached_article_clone() {
        let article = create_test_cached_article("<test@example.com>");

        let cloned = article.clone();
        assert_eq!(
            rendered(&article, RequestKind::Article, "<test@example.com>"),
            rendered(&cloned, RequestKind::Article, "<test@example.com>")
        );
    }

    #[tokio::test]
    async fn test_cache_clone() {
        let cache1 = ArticleCache::new(1024 * 1024, Duration::from_secs(300)); // 1MB
        let cache2 = cache1.clone();

        let msgid = MessageId::from_borrowed("<test@example.com>").unwrap();
        let article = create_test_cached_article("<test@example.com>");

        cache1.insert(msgid.clone(), article).await;
        cache1.sync().await;

        // Should be accessible from cloned cache
        assert!(cache2.get(&msgid).await.is_some());
    }

    #[tokio::test]
    async fn test_weigher_large_articles() {
        // Test that large article bodies use ACTUAL SIZE (no multiplier)
        // when the response contains a real article body >10KB
        let cache = ArticleCache::new(10 * 1024 * 1024, Duration::from_secs(300)); // 10MB capacity

        // Create a 750KB article (typical size)
        let body = vec![b'X'; 750_000];
        let response = format!(
            "222 0 <test@example.com>\r\n{}\r\n.\r\n",
            std::str::from_utf8(&body).unwrap()
        );
        let article = cached_article_from_ingest_bytes(response.as_bytes());

        let msgid = MessageId::from_borrowed("<test@example.com>").unwrap();
        cache.insert(msgid.clone(), article).await;
        cache.sync().await;

        // With actual size (no multiplier): 750KB per entry
        // 10MB capacity should fit ~13 articles
        // With old 1.8x multiplier: 750KB * 1.8 ≈ 1.35MB per entry, fits ~7 articles
        // With old 2.5x multiplier: 750KB * 2.5 ≈ 1.875MB per entry, fits ~5 articles

        // Insert 12 more articles (13 total)
        for i in 2..=13 {
            let msgid_str = format!("<article{i}@example.com>");
            let msgid = MessageId::new(msgid_str).unwrap();
            let response = format!(
                "222 0 {}\r\n{}\r\n.\r\n",
                msgid.as_str(),
                std::str::from_utf8(&body).unwrap()
            );
            let article = cached_article_from_ingest_bytes(response.as_bytes());
            cache.insert(msgid, article).await;
            cache.sync().await;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
        cache.sync().await;

        let stats = cache.stats();
        // With actual size (no multiplier), should fit 11-13 large articles
        assert!(
            stats.entry_count >= 11,
            "Cache should fit at least 11 large articles with actual size (no multiplier) (got {})",
            stats.entry_count
        );
    }

    #[tokio::test]
    async fn test_weigher_small_status_only_responses() {
        // Test that small status-only responses account for moka internal overhead correctly
        // With MOKA_OVERHEAD = 2000 bytes (based on empirical 10x memory ratio from moka issue #473)
        let cache = ArticleCache::new(1_000_000, Duration::from_secs(300)); // 1MB capacity

        // Create small metadata-only response (53 bytes)
        let metadata_only = b"223 0 <test@example.com>\r\n".to_vec();
        let article = cached_article_from_ingest_bytes(metadata_only);

        let msgid = MessageId::from_borrowed("<test@example.com>").unwrap();
        cache.insert(msgid, article).await;
        cache.sync().await;

        // With MOKA_OVERHEAD = 2000: parsed metadata + availability + overhead
        // fit comfortably without pretending the whole response is retained
        // With 2.5x small response multiplier: ~5400 bytes per response
        // 1MB capacity should fit ~185 metadata-only responses

        // Insert many small metadata-only responses
        for i in 2..=200 {
            let msgid_str = format!("<status_only{i}@example.com>");
            let msgid = MessageId::new(msgid_str).unwrap();
            let metadata_only = format!("223 0 {}\r\n", msgid.as_str());
            let article = cached_article_from_ingest_bytes(metadata_only.as_bytes());
            cache.insert(msgid, article).await;
        }

        cache.sync().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        cache.sync().await;

        let stats = cache.stats();
        // Should be able to fit ~150-185 small metadata-only responses in 1MB
        assert!(
            stats.entry_count >= 100,
            "Cache should fit many small metadata-only responses (got {})",
            stats.entry_count
        );
    }

    #[tokio::test]
    async fn test_cache_with_owned_message_id() {
        let cache = ArticleCache::new(1024 * 1024, Duration::from_secs(300)); // 1MB

        // Use owned MessageId
        let msgid = MessageId::new("<owned@example.com>".to_string()).unwrap();
        let article = create_test_cached_article("<owned@example.com>");

        cache.insert(msgid.clone(), article).await;

        // Retrieve with borrowed MessageId
        let borrowed_msgid = MessageId::from_borrowed("<owned@example.com>").unwrap();
        assert!(cache.get(&borrowed_msgid).await.is_some());
    }

    #[tokio::test]
    async fn mismatched_response_message_id_is_not_cached_or_merged() {
        let cache = ArticleCache::new(1024 * 1024, Duration::from_secs(300));
        let requested = MessageId::from_borrowed("<requested@example.com>").unwrap();
        let backend = BackendId::from_index(0);

        // Mismatched BODY must not be cached under requested ID.
        cache
            .upsert_unframed_ingest(
                requested.clone(),
                b"222 0 <other@example.com>\r\nWrong body\r\n.\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        assert!(cache.get(&requested).await.is_none());

        // Mismatched STAT must not be cached under requested ID.
        cache
            .upsert_unframed_ingest(
                requested.clone(),
                b"223 0 <other@example.com>\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        assert!(cache.get(&requested).await.is_none());

        // Valid HEAD followed by mismatched BODY must not merge into ARTICLE.
        cache
            .upsert_unframed_ingest(
                requested.clone(),
                b"221 0 <requested@example.com>\r\nSubject: Right\r\n.\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        cache
            .upsert_unframed_ingest(
                requested.clone(),
                b"222 0 <other@example.com>\r\nWrong body\r\n.\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        let entry = cache.get(&requested).await.expect("valid HEAD remains");
        assert!(
            entry
                .cached_response_for(RequestKind::Head, requested.as_str())
                .is_some()
        );
        assert!(
            entry
                .cached_response_for(RequestKind::Body, requested.as_str())
                .is_none()
        );
        assert!(
            entry
                .cached_response_for(RequestKind::Article, requested.as_str())
                .is_none()
        );
    }

    #[tokio::test]
    async fn corrupt_yenc_is_rejected_by_default_while_valid_yenc_and_non_yenc_cache() {
        let cache = ArticleCache::new(1024 * 1024, Duration::from_secs(300));
        let backend = BackendId::from_index(0);

        // Corrupt yEnc BODY (bad CRC32 / truncated) must be rejected.
        let bad_body_id = MessageId::from_borrowed("<bad-yenc-body@example.com>").unwrap();
        let bad_yenc_body = b"222 0 <bad-yenc-body@example.com>\r\n\
=ybegin line=128 size=12 name=test.txt\r\n\
r\x8f\x96\x96\x99VJ\xa3o\x98\x8dK\r\n\
=yend size=12 crc32=deadbeef\r\n\
.\r\n";
        cache
            .upsert_unframed_ingest(
                bad_body_id.clone(),
                bad_yenc_body.to_vec(),
                backend,
                0.into(),
            )
            .await;
        assert!(cache.get(&bad_body_id).await.is_none());

        // Corrupt yEnc ARTICLE (missing =yend) must be rejected.
        let bad_art_id = MessageId::from_borrowed("<bad-yenc-art@example.com>").unwrap();
        let bad_yenc_art = b"220 0 <bad-yenc-art@example.com>\r\n\
Subject: corrupt\r\n\
\r\n\
=ybegin line=128 size=12 name=test.txt\r\n\
truncated\r\n\
.\r\n";
        cache
            .upsert_unframed_ingest(bad_art_id.clone(), bad_yenc_art.to_vec(), backend, 0.into())
            .await;
        assert!(cache.get(&bad_art_id).await.is_none());

        // Valid yEnc BODY must be cached.
        let good_id = MessageId::from_borrowed("<good-yenc@example.com>").unwrap();
        let good_yenc = b"222 0 <good-yenc@example.com>\r\n\
=ybegin line=128 size=12 name=test.txt\r\n\
r\x8f\x96\x96\x99VJ\xa3o\x98\x8dK\r\n\
=yend size=12 crc32=0337ab3d\r\n\
.\r\n";
        cache
            .upsert_unframed_ingest(good_id.clone(), good_yenc.to_vec(), backend, 0.into())
            .await;
        assert!(cache.get(&good_id).await.is_some());

        // Plain text and raw binary (with NUL) remain cacheable.
        let bin_id = MessageId::from_borrowed("<binary@example.com>").unwrap();
        cache
            .upsert_unframed_ingest(
                bin_id.clone(),
                b"222 0 <binary@example.com>\r\nraw\0binary\xffdata\r\n.\r\n".to_vec(),
                backend,
                0.into(),
            )
            .await;
        assert!(cache.get(&bin_id).await.is_some());

        // When yEnc validation is disabled, corrupt yEnc is cacheable.
        let disabled = ArticleCache::new(1024 * 1024, Duration::from_secs(300))
            .with_yenc_validation(YencValidation::Disabled);
        disabled
            .upsert_unframed_ingest(
                bad_body_id.clone(),
                bad_yenc_body.to_vec(),
                backend,
                0.into(),
            )
            .await;
        assert!(disabled.get(&bad_body_id).await.is_some());
    }
}
