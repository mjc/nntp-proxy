//! Disk cache entry type and foyer codec.
//!
//! `DiskCachedArticle` is the historical type name for the disk entry that
//! stores typed ARTICLE/BODY/HEAD/STAT cache metadata, optional retained
//! payload sections, and negative availability facts.
//!
//! # Wire Format
//!
//! ```text
//! V10: [magic:u32][status:u16][availability-epoch:u64][missing:u64]
//!      [negative-timestamps:u64 * MAX_BACKENDS][timestamp:u64][tier:u8][payload-kind:u8]...
//! V6-V9 also stored an 8-byte backend-local article number after `payload-kind`
//! for STAT/ARTICLE/HEAD/BODY entries (skipped on decode).
//! V6/V7 omit the per-backend timestamp array and use the entry timestamp for
//! negative-availability expiration.
//! ```

use crate::protocol::StatusCode;
use foyer::Code;
use std::io::{Read, Write};
use std::mem::size_of;

use super::AvailabilitySlot;
use super::article::parse_payload;
use super::article::{CachedPayload, parse_framed_chunked_payload};
use super::availability::ArticleAvailability;
use super::ttl;

const DISK_ENTRY_MAGIC_V6: u32 = 0x4e50_4336; // "NPC6"
const DISK_ENTRY_MAGIC_V7: u32 = 0x4e50_4337; // "NPC7"
const DISK_ENTRY_MAGIC_V8: u32 = 0x4e50_4338; // "NPC8"
const DISK_ENTRY_MAGIC_V9: u32 = 0x4e50_4339; // "NPC9"
const DISK_ENTRY_MAGIC_V10: u32 = 0x4e50_4341; // "NPCA"
const PAYLOAD_MISSING: u8 = 0;
const PAYLOAD_AVAILABILITY_ONLY: u8 = 1;
const PAYLOAD_ARTICLE: u8 = 2;
const PAYLOAD_HEAD: u8 = 3;
const PAYLOAD_BODY: u8 = 4;
const PAYLOAD_STAT: u8 = 5;
const DISK_ENTRY_FIXED_SIZE: usize = size_of::<u32>()
    + size_of::<u16>()
    + size_of::<u64>()
    + size_of::<u64>() * super::MAX_BACKENDS
    + size_of::<u64>()
    + size_of::<u64>()
    + size_of::<u8>();

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CachedSectionLen(u32);

impl CachedSectionLen {
    const MAX: usize = 4 * 1024 * 1024;

    fn try_from_usize(value: usize) -> foyer::Result<Self> {
        if value > Self::MAX {
            return Err(foyer::Error::io_error(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Cached article section too large: {value} bytes"),
            )));
        }
        let len = u32::try_from(value).map_err(|_| {
            foyer::Error::io_error(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Cached article section too large: {value} bytes"),
            ))
        })?;
        Ok(Self(len))
    }

    fn from_wire(value: u32) -> foyer::Result<Self> {
        if value as usize > Self::MAX {
            return Err(foyer::Error::io_error(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Cached article section too large: {value} bytes"),
            )));
        }
        Ok(Self(value))
    }

    const fn get(self) -> u32 {
        self.0
    }

    const fn as_usize(self) -> usize {
        self.0 as usize
    }
}

/// Valid NNTP status codes for cache entries.
///
/// Using an enum instead of raw `u16` makes invalid states unrepresentable.
/// The `repr(u16)` allows efficient serialization as a 2-byte wire format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum CacheableStatusCode {
    /// 220 — Full article (headers + body)
    Article = 220,
    /// 221 — Headers only
    Head = 221,
    /// 222 — Body only
    Body = 222,
    /// 223 — Article exists (STAT response)
    Stat = 223,
    /// 430 — Article not found
    Missing = 430,
}

impl CacheableStatusCode {
    /// Get the raw u16 value
    #[inline]
    #[must_use]
    pub(crate) const fn as_u16(self) -> u16 {
        self as u16
    }
}

impl TryFrom<u16> for CacheableStatusCode {
    type Error = u16;

    fn try_from(code: u16) -> Result<Self, Self::Error> {
        match code {
            220 => Ok(Self::Article),
            221 => Ok(Self::Head),
            222 => Ok(Self::Body),
            223 => Ok(Self::Stat),
            430 => Ok(Self::Missing),
            other => Err(other),
        }
    }
}

/// Typed response/availability entry stored by the disk cache.
///
/// INVARIANT: Every entry has a valid NNTP status code (220, 221, 222, 223, 430).
/// This is enforced at construction - `new()` returns `Option<Self>`.
///
/// Implements foyer's `Code` trait manually for efficient serialization:
/// - Pre-allocates buffer on decode (no vec resizing)
/// - Simple binary format:
///   V8/V9 store one negative-availability timestamp per provider slot immediately
///   after the missing-bitset, before the entry timestamp and tier. Older V6/V7
///   entries omit that array and are decoded with their entry timestamp copied
///   into every slot.
#[derive(Clone, Debug)]
pub struct DiskCachedArticle {
    /// Validated NNTP status code; only cacheable outcomes are representable.
    status_code: CacheableStatusCode,
    /// Layout epoch identifying the provider slots used by persisted missing bits.
    availability_epoch: u64,
    /// Provider-slot availability tracking (authoritative missing bitset)
    pub(super) availability: ArticleAvailability,
    /// Separate timestamps prevent one provider's miss from renewing another's TTL.
    /// In V8/V9 these are persisted in provider-slot order after `availability`.
    negative_timestamps: [ttl::CacheTimestampMillis; super::MAX_BACKENDS],
    /// Unix timestamp when availability info was last updated (milliseconds since epoch)
    /// Used to expire stale availability-only entries (missing articles, STAT responses)
    /// and for tier-aware TTL calculation
    pub(super) timestamp: ttl::CacheTimestampMillis,
    /// Server tier used by tier-aware TTL calculation.
    tier: ttl::CacheTier,
    payload: CachedPayload,
}

/// Manual Code implementation to avoid bincode's vec resizing overhead
impl Code for DiskCachedArticle {
    fn encode(&self, writer: &mut impl Write) -> foyer::Result<()> {
        writer
            .write_all(&DISK_ENTRY_MAGIC_V10.to_le_bytes())
            .map_err(foyer::Error::io_error)?;
        writer
            .write_all(&self.status_code.as_u16().to_le_bytes())
            .map_err(foyer::Error::io_error)?;
        writer
            .write_all(&self.availability_epoch.to_le_bytes())
            .map_err(foyer::Error::io_error)?;
        writer
            .write_all(&availability_bits_to_wire(self.availability.missing_bits())?.to_le_bytes())
            .map_err(foyer::Error::io_error)?;
        for timestamp in &self.negative_timestamps {
            writer
                .write_all(&timestamp.get().to_le_bytes())
                .map_err(foyer::Error::io_error)?;
        }
        writer
            .write_all(&self.timestamp.get().to_le_bytes())
            .map_err(foyer::Error::io_error)?;
        writer
            .write_all(&[self.tier.get()])
            .map_err(foyer::Error::io_error)?;
        encode_payload(writer, &self.payload)?;
        Ok(())
    }

    fn decode(reader: &mut impl Read) -> foyer::Result<Self> {
        let mut magic = [0u8; 4];
        reader
            .read_exact(&mut magic)
            .map_err(foyer::Error::io_error)?;
        let magic = u32::from_le_bytes(magic);
        if magic != DISK_ENTRY_MAGIC_V6
            && magic != DISK_ENTRY_MAGIC_V7
            && magic != DISK_ENTRY_MAGIC_V8
            && magic != DISK_ENTRY_MAGIC_V9
            && magic != DISK_ENTRY_MAGIC_V10
        {
            return Err(foyer::Error::io_error(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "old hybrid cache entry format",
            )));
        }

        // Read status code
        let mut status_bytes = [0u8; 2];
        reader
            .read_exact(&mut status_bytes)
            .map_err(foyer::Error::io_error)?;
        let raw_code = u16::from_le_bytes(status_bytes);

        // Validate status code on decode - reject corrupted entries
        let status_code = CacheableStatusCode::try_from(raw_code).map_err(|code| {
            foyer::Error::io_error(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("Invalid cached status code: {code}"),
            ))
        })?;

        let availability_epoch = if magic == DISK_ENTRY_MAGIC_V7
            || magic == DISK_ENTRY_MAGIC_V8
            || magic == DISK_ENTRY_MAGIC_V9
            || magic == DISK_ENTRY_MAGIC_V10
        {
            let mut epoch_bytes = [0u8; 8];
            reader
                .read_exact(&mut epoch_bytes)
                .map_err(foyer::Error::io_error)?;
            u64::from_le_bytes(epoch_bytes)
        } else {
            0
        };

        // ArticleAvailability is negative-only: 430 facts are authoritative,
        // positive observations remain request-cache metadata.
        let mut missing_bytes = [0u8; size_of::<u64>()];
        reader
            .read_exact(&mut missing_bytes)
            .map_err(foyer::Error::io_error)?;

        let missing_bits = availability_bits_from_wire(u64::from_le_bytes(missing_bytes))?;
        let has_negative_timestamps = magic == DISK_ENTRY_MAGIC_V8
            || magic == DISK_ENTRY_MAGIC_V9
            || magic == DISK_ENTRY_MAGIC_V10;
        let mut negative_timestamps = if has_negative_timestamps {
            let mut timestamps = [ttl::CacheTimestampMillis::new(0); super::MAX_BACKENDS];
            for timestamp in &mut timestamps {
                let mut bytes = [0u8; 8];
                reader
                    .read_exact(&mut bytes)
                    .map_err(foyer::Error::io_error)?;
                *timestamp = ttl::CacheTimestampMillis::new(u64::from_le_bytes(bytes));
            }
            timestamps
        } else {
            [ttl::CacheTimestampMillis::new(0); super::MAX_BACKENDS]
        };

        // Read timestamp
        let mut timestamp_bytes = [0u8; 8];
        reader
            .read_exact(&mut timestamp_bytes)
            .map_err(foyer::Error::io_error)?;
        let timestamp = ttl::CacheTimestampMillis::new(u64::from_le_bytes(timestamp_bytes));
        if !has_negative_timestamps {
            negative_timestamps = [timestamp; super::MAX_BACKENDS];
        }

        // Read tier
        let mut tier_byte = [0u8; 1];
        reader
            .read_exact(&mut tier_byte)
            .map_err(foyer::Error::io_error)?;
        let tier = ttl::CacheTier::new(tier_byte[0]);

        let normalize_legacy_sections =
            magic != DISK_ENTRY_MAGIC_V9 && magic != DISK_ENTRY_MAGIC_V10;
        let has_legacy_article_number = magic != DISK_ENTRY_MAGIC_V10;
        let payload = decode_payload(reader, normalize_legacy_sections, has_legacy_article_number)?;

        Ok(Self {
            status_code,
            availability_epoch,
            availability: ArticleAvailability::from_missing_bits(missing_bits),
            negative_timestamps,
            timestamp,
            tier,
            payload,
        })
    }

    fn estimated_size(&self) -> usize {
        self.encoded_len()
    }
}

fn availability_bits_to_wire(bits: usize) -> foyer::Result<u64> {
    u64::try_from(bits).map_err(|_| {
        foyer::Error::io_error(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "availability bitmap exceeds u64 wire format",
        ))
    })
}

fn availability_bits_from_wire(bits: u64) -> foyer::Result<usize> {
    usize::try_from(bits).map_err(|_| {
        foyer::Error::io_error(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "availability bitmap exceeds usize on this target",
        ))
    })
}

fn encode_payload(writer: &mut impl Write, payload: &CachedPayload) -> foyer::Result<()> {
    match payload {
        CachedPayload::Missing => writer
            .write_all(&[PAYLOAD_MISSING])
            .map_err(foyer::Error::io_error),
        CachedPayload::AvailabilityOnly => writer
            .write_all(&[PAYLOAD_AVAILABILITY_ONLY])
            .map_err(foyer::Error::io_error),
        CachedPayload::Stat => writer
            .write_all(&[PAYLOAD_STAT])
            .map_err(foyer::Error::io_error),
        CachedPayload::Article { headers, body } => {
            writer
                .write_all(&[PAYLOAD_ARTICLE])
                .map_err(foyer::Error::io_error)?;
            write_section(writer, headers)?;
            write_section(writer, body)
        }
        CachedPayload::Head { headers } => {
            writer
                .write_all(&[PAYLOAD_HEAD])
                .map_err(foyer::Error::io_error)?;
            write_section(writer, headers)
        }
        CachedPayload::Body { body } => {
            writer
                .write_all(&[PAYLOAD_BODY])
                .map_err(foyer::Error::io_error)?;
            write_section(writer, body)
        }
    }
}

fn decode_payload(
    reader: &mut impl Read,
    normalize_legacy_sections: bool,
    has_legacy_article_number: bool,
) -> foyer::Result<CachedPayload> {
    let mut kind = [0u8; 1];
    reader
        .read_exact(&mut kind)
        .map_err(foyer::Error::io_error)?;
    match kind[0] {
        PAYLOAD_MISSING => Ok(CachedPayload::Missing),
        PAYLOAD_AVAILABILITY_ONLY => Ok(CachedPayload::AvailabilityOnly),
        PAYLOAD_STAT => {
            if has_legacy_article_number {
                skip_legacy_article_number(reader)?;
            }
            Ok(CachedPayload::Stat)
        }
        PAYLOAD_ARTICLE => {
            if has_legacy_article_number {
                skip_legacy_article_number(reader)?;
            }
            let headers = normalize_section(read_section(reader)?, normalize_legacy_sections)?;
            let body = normalize_section(read_section(reader)?, normalize_legacy_sections)?;
            Ok(CachedPayload::Article { headers, body })
        }
        PAYLOAD_HEAD => {
            if has_legacy_article_number {
                skip_legacy_article_number(reader)?;
            }
            let headers = normalize_section(read_section(reader)?, normalize_legacy_sections)?;
            Ok(CachedPayload::Head { headers })
        }
        PAYLOAD_BODY => {
            if has_legacy_article_number {
                skip_legacy_article_number(reader)?;
            }
            let body = normalize_section(read_section(reader)?, normalize_legacy_sections)?;
            Ok(CachedPayload::Body { body })
        }
        other => Err(foyer::Error::io_error(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("Invalid cached payload kind: {other}"),
        ))),
    }
}

fn normalize_section(mut data: Vec<u8>, legacy: bool) -> foyer::Result<std::sync::Arc<[u8]>> {
    if legacy {
        // Historical V6-V8 stripped the final CRLF, collapsing truly empty
        // sections (`""`) and single-blank-line sections (`"\r\n"`) to the
        // same 0-byte encoding. Reject ambiguous empty legacy sections cleanly
        // so callers treat them as a miss rather than replaying corrupted data.
        if data.is_empty() {
            return Err(foyer::Error::io_error(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ambiguous empty legacy hybrid cache section",
            )));
        }
        data.extend(crate::protocol::CRLF.iter().copied());
    }
    Ok(std::sync::Arc::from(data.into_boxed_slice()))
}

fn skip_legacy_article_number(reader: &mut impl Read) -> foyer::Result<()> {
    let mut bytes = [0u8; 8];
    reader
        .read_exact(&mut bytes)
        .map_err(foyer::Error::io_error)
}

fn write_section(writer: &mut impl Write, data: &[u8]) -> foyer::Result<()> {
    let len = CachedSectionLen::try_from_usize(data.len())?;
    writer
        .write_all(&len.get().to_le_bytes())
        .map_err(foyer::Error::io_error)?;
    writer.write_all(data).map_err(foyer::Error::io_error)
}

fn read_section(reader: &mut impl Read) -> foyer::Result<Vec<u8>> {
    let mut len_bytes = [0u8; 4];
    reader
        .read_exact(&mut len_bytes)
        .map_err(foyer::Error::io_error)?;
    let len = CachedSectionLen::from_wire(u32::from_le_bytes(len_bytes))?.as_usize();
    let mut data = Vec::with_capacity(len);
    reader
        .take(len as u64)
        .read_to_end(&mut data)
        .map_err(foyer::Error::io_error)?;
    if data.len() != len {
        return Err(foyer::Error::io_error(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("Expected {} bytes, got {}", len, data.len()),
        )));
    }
    Ok(data)
}

fn encoded_payload_size(payload: &CachedPayload) -> usize {
    match payload {
        CachedPayload::Missing | CachedPayload::AvailabilityOnly | CachedPayload::Stat => 1,
        CachedPayload::Article { headers, body } => 1 + 4 + headers.len() + 4 + body.len(),
        CachedPayload::Head { headers } => 1 + 4 + headers.len(),
        CachedPayload::Body { body } => 1 + 4 + body.len(),
    }
}

impl DiskCachedArticle {
    /// Parse a contiguous ingest response into typed cache metadata and payload.
    ///
    /// Returns `None` if the status code is invalid or not cacheable. The entry
    /// stores semantic payload sections, not the original response.
    #[must_use]
    fn from_contiguous_ingest_with_tier(
        response: impl AsRef<[u8]>,
        tier: ttl::CacheTier,
    ) -> Option<Self> {
        let response = response.as_ref();
        let raw_code = StatusCode::parse(response)?.as_u16();
        let status_code = CacheableStatusCode::try_from(raw_code).ok()?;
        let payload = parse_payload(StatusCode::new(raw_code), response);

        Some(Self {
            status_code,
            availability_epoch: 0,
            availability: ArticleAvailability::new(),
            negative_timestamps: [ttl::CacheTimestampMillis::new(0); super::MAX_BACKENDS],
            timestamp: ttl::CacheTimestampMillis::now(),
            tier,
            payload,
        })
    }

    pub(super) fn from_framed_chunked_with_tier(
        response: super::FramedChunkedResponse,
        tier: ttl::CacheTier,
    ) -> Option<Self> {
        let super::FramedChunkedResponse {
            state,
            status_line_end: _,
            payload_end,
        } = response;
        let framed = state.into_inner();
        let status = framed.status();
        let status_line_end = framed.status_line_end();
        let response = framed.into_bytes();
        let status_code = CacheableStatusCode::try_from(status.as_u16()).ok()?;
        let payload = parse_framed_chunked_payload(status, status_line_end, &response, payload_end);

        Some(Self {
            status_code,
            availability_epoch: 0,
            availability: ArticleAvailability::new(),
            negative_timestamps: [ttl::CacheTimestampMillis::new(0); super::MAX_BACKENDS],
            timestamp: ttl::CacheTimestampMillis::now(),
            tier,
            payload,
        })
    }

    #[must_use]
    pub(crate) fn from_unframed_ingest_for_test(
        buffer: super::CacheIngestResponse,
        tier: ttl::CacheTier,
    ) -> Option<Self> {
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

    #[must_use]
    pub(crate) fn availability_only(
        status_code: CacheableStatusCode,
        tier: ttl::CacheTier,
    ) -> Self {
        Self {
            status_code,
            availability_epoch: 0,
            availability: ArticleAvailability::new(),
            negative_timestamps: [ttl::CacheTimestampMillis::new(0); super::MAX_BACKENDS],
            timestamp: ttl::CacheTimestampMillis::now(),
            tier,
            payload: CachedPayload::AvailabilityOnly,
        }
    }

    #[must_use]
    pub(crate) fn stat(tier: ttl::CacheTier) -> Self {
        Self {
            status_code: CacheableStatusCode::Stat,
            availability_epoch: 0,
            availability: ArticleAvailability::new(),
            negative_timestamps: [ttl::CacheTimestampMillis::new(0); super::MAX_BACKENDS],
            timestamp: ttl::CacheTimestampMillis::now(),
            tier,
            payload: CachedPayload::Stat,
        }
    }

    #[must_use]
    pub(crate) fn missing(tier: ttl::CacheTier) -> Self {
        Self {
            status_code: CacheableStatusCode::Missing,
            availability_epoch: 0,
            availability: ArticleAvailability::new(),
            negative_timestamps: [ttl::CacheTimestampMillis::new(0); super::MAX_BACKENDS],
            timestamp: ttl::CacheTimestampMillis::now(),
            tier,
            payload: CachedPayload::Missing,
        }
    }

    #[must_use]
    #[cfg(test)]
    pub(crate) fn cached_response_for(
        &self,
        request_kind: crate::protocol::RequestKind,
        message_id: &str,
    ) -> Option<super::article::CachedResponseWire<'_>> {
        super::article::cached_response_for_payload(&self.payload, request_kind, message_id)
    }

    pub(crate) fn validate_yenc(
        &self,
        policy: crate::protocol::YencValidation,
    ) -> Result<(), crate::protocol::ParseError> {
        self.payload.validate_yenc(policy)
    }

    #[must_use]
    pub(crate) fn payload_len(&self) -> super::article::CachedPayloadLen {
        self.payload.len()
    }

    #[must_use]
    pub(super) fn keep_over_same_completeness(&self, new: &Self) -> bool {
        super::article::keep_same_completeness(
            self.payload_len(),
            new.payload_len(),
            &self.payload,
            &new.payload,
        )
    }

    /// Size of the serialized value, including metadata and payload framing.
    #[must_use]
    pub(crate) fn encoded_len(&self) -> usize {
        DISK_ENTRY_FIXED_SIZE + encoded_payload_size(&self.payload)
    }

    #[must_use]
    pub(crate) fn into_cached_article(self) -> super::article::CachedArticle {
        super::article::CachedArticle::from_parts(
            StatusCode::new(self.status_code.as_u16()),
            self.payload,
            self.availability,
            self.tier,
            self.timestamp.get(),
            self.negative_timestamps
                .into_iter()
                .enumerate()
                .filter_map(|(index, timestamp)| {
                    let slot = AvailabilitySlot::new(index)?;
                    self.availability
                        .is_missing_slot(slot)
                        .then_some((slot, timestamp))
                })
                .collect(),
        )
    }

    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) fn status_code(&self) -> StatusCode {
        StatusCode::new(self.status_code.as_u16())
    }

    /// Check if we should try fetching from this backend
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) fn should_try_slot(&self, slot: AvailabilitySlot) -> bool {
        self.availability.should_try_slot(slot)
    }

    pub(crate) fn record_availability_missing(&mut self, slot: AvailabilitySlot) {
        let now = ttl::CacheTimestampMillis::now();
        self.availability.record_missing_slot(slot);
        self.negative_timestamps[slot.index()] = self.negative_timestamps[slot.index()].max(now);
        if matches!(self.payload, CachedPayload::Missing) {
            self.timestamp = self.timestamp.max(now);
        }
    }

    pub(crate) fn set_availability_epoch(&mut self, epoch: u64) {
        self.availability_epoch = epoch;
    }

    pub(crate) fn clear_availability(&mut self) {
        self.availability = ArticleAvailability::new();
        self.negative_timestamps = [ttl::CacheTimestampMillis::new(0); super::MAX_BACKENDS];
    }

    pub(crate) fn merge_compatible_sections(&mut self, other: &Self) -> bool {
        let merged = match (&self.payload, &other.payload) {
            (CachedPayload::Head { headers }, CachedPayload::Body { body })
            | (CachedPayload::Body { body }, CachedPayload::Head { headers }) => {
                Some(CachedPayload::Article {
                    headers: super::article::normalized_merged_headers(headers),
                    body: std::sync::Arc::clone(body),
                })
            }
            _ => None,
        };

        let Some(payload) = merged else {
            return false;
        };
        self.status_code = CacheableStatusCode::Article;
        self.tier = self.tier.max(other.tier);
        self.payload = payload;
        self.timestamp = ttl::CacheTimestampMillis::now();
        true
    }

    pub(crate) fn set_negative_timestamps(
        &mut self,
        timestamps: [ttl::CacheTimestampMillis; super::MAX_BACKENDS],
    ) {
        self.negative_timestamps = timestamps;
    }

    #[must_use]
    pub(crate) const fn negative_timestamps(
        &self,
    ) -> [ttl::CacheTimestampMillis; super::MAX_BACKENDS] {
        self.negative_timestamps
    }

    pub(crate) fn expire_stale_availability(&mut self, base_ttl: ttl::CacheTtlMillis) {
        let mut missing_bits = self.availability.missing_bits();
        let mut latest_fresh_negative: Option<ttl::CacheTimestampMillis> = None;
        for index in 0..super::MAX_BACKENDS {
            let Some(slot) = AvailabilitySlot::new(index) else {
                continue;
            };
            if self.availability.is_missing_slot(slot) {
                let ts = self.negative_timestamps[index];
                if ttl::is_expired(ts, base_ttl, ttl::CacheTier::new(0)) {
                    missing_bits &= !slot.bit();
                    self.negative_timestamps[index] = ttl::CacheTimestampMillis::new(0);
                } else {
                    latest_fresh_negative =
                        Some(latest_fresh_negative.map_or(ts, |prev| prev.max(ts)));
                }
            }
        }
        self.availability = ArticleAvailability::from_missing_bits(missing_bits);
        if let Some(latest_neg) = latest_fresh_negative
            && !matches!(self.payload, CachedPayload::Missing)
            && self.is_expired(base_ttl)
        {
            // Positive payload expired while at least one 430 observation
            // remains fresh: drop the positive payload and preserve the 430s.
            self.status_code = CacheableStatusCode::Missing;
            self.payload = CachedPayload::Missing;
            self.tier = ttl::CacheTier::new(0);
            self.timestamp = latest_neg;
        }
    }

    #[must_use]
    pub(crate) const fn availability_epoch(&self) -> u64 {
        self.availability_epoch
    }

    /// Record successful provider-slot availability without storing response payload bytes.
    pub(super) fn record_backend_has_status(
        &mut self,
        status_code: CacheableStatusCode,
        tier: ttl::CacheTier,
    ) {
        if matches!(
            self.payload,
            CachedPayload::Missing | CachedPayload::AvailabilityOnly
        ) {
            self.status_code = status_code;
            self.payload = CachedPayload::AvailabilityOnly;
            self.tier = tier;
        }
        self.timestamp = ttl::CacheTimestampMillis::now();
    }

    pub(super) fn record_backend_stat(&mut self, tier: ttl::CacheTier) {
        if matches!(
            self.payload,
            CachedPayload::Missing | CachedPayload::AvailabilityOnly
        ) {
            self.status_code = CacheableStatusCode::Stat;
            self.payload = CachedPayload::Stat;
            self.tier = tier;
        }
        self.timestamp = ttl::CacheTimestampMillis::now();
    }

    /// Check if this entry can be served as an article.
    ///
    /// A `220` ARTICLE qualifies even when both sections are empty: RFC 3977
    /// §6.2.1.2 still requires the header/body separator. A `222` BODY or a
    /// `221` HEAD does not qualify on its own.
    #[inline]
    #[must_use]
    pub(crate) fn is_complete_article(&self) -> bool {
        self.status_code.as_u16() == 220 && matches!(self.payload, CachedPayload::Article { .. })
    }

    /// Get provider-slot availability as an `ArticleAvailability` value.
    #[inline]
    #[must_use]
    pub(crate) const fn availability(&self) -> ArticleAvailability {
        self.availability
    }

    /// Check if this entry has expired based on tier-aware TTL
    ///
    /// See [`super::ttl`] for the TTL formula.
    #[inline]
    #[must_use]
    pub(crate) fn is_expired(&self, base_ttl: ttl::CacheTtlMillis) -> bool {
        ttl::is_expired(self.timestamp, base_ttl, self.tier)
    }

    /// Get the tier of the backend that provided this article
    #[inline]
    #[must_use]
    #[cfg(test)]
    pub(crate) const fn tier(&self) -> ttl::CacheTier {
        self.tier
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::RequestKind;
    use futures::executor::block_on;
    use proptest::prelude::*;

    fn assert_entry_eq(original: &DiskCachedArticle, decoded: &DiskCachedArticle) {
        assert_eq!(original.status_code, decoded.status_code);
        assert_eq!(original.availability, decoded.availability);
        assert_eq!(original.negative_timestamps, decoded.negative_timestamps);
        assert_eq!(original.timestamp, decoded.timestamp);
        assert_eq!(original.tier, decoded.tier);
        assert_eq!(original.payload, decoded.payload);
    }

    fn render_response(
        entry: &DiskCachedArticle,
        request_kind: RequestKind,
        message_id: &str,
    ) -> Option<Vec<u8>> {
        let response = entry.cached_response_for(request_kind, message_id)?;
        let mut out = Vec::with_capacity(response.wire_len().get());
        block_on(response.write_to(&mut out)).ok()?;
        Some(out)
    }

    // =========================================================================
    // CacheableStatusCode enum tests
    // =========================================================================

    proptest! {
        #[test]
        fn prop_hybrid_positive_tiers_preserve_negative_fact_lifetimes(
            observations in prop::collection::vec((any::<bool>(), any::<bool>()), 0..=crate::cache::MAX_BACKENDS),
            tiers in prop::collection::vec(any::<u8>(), 1..16),
        ) {
            let mut entry = disk_cached_article_from_ingest_bytes(b"430 missing\r\n").unwrap();
            for (index, &(missing, fresh)) in observations.iter().enumerate() {
                if missing {
                    entry.record_availability_missing(AvailabilitySlot::new(index).unwrap());
                    entry.negative_timestamps[index] = ttl::CacheTimestampMillis::new(if fresh { u64::MAX } else { 0 });
                }
            }
            for tier in tiers {
                entry.record_backend_has_status(CacheableStatusCode::Head, tier.into());
                entry.expire_stale_availability(ttl::CacheTtlMillis::new(300_000));
                for (index, &(missing, fresh)) in observations.iter().enumerate() {
                    prop_assert_eq!(!entry.should_try_slot(AvailabilitySlot::new(index).unwrap()), missing && fresh);
                }
            }
        }

        #[test]
        fn prop_disk_per_slot_430_ttl_expiration_across_interleaved_observations(
            ttl_ms in 1_000u64..=20_000,
            ops in prop::collection::vec(
                (
                    prop_oneof![0usize..6, Just(crate::cache::MAX_BACKENDS - 1)],
                    0u64..=30_000,
                    prop_oneof![Just(None), (0u8..=2).prop_map(Some)],
                ),
                1..32,
            ),
        ) {
            use foyer::Code;

            let mut now = 1_000_000u64;
            let clock = ttl::hold_now_millis(now);
            let base_ttl = ttl::CacheTtlMillis::new(ttl_ms);
            let article_bytes = b"220 0 <disk-430@example.com>\r\nSubject: T\r\n\r\nBody\r\n.\r\n";

            let mut entry: Option<DiskCachedArticle> = None;
            let mut slot_missing_until = [None::<u64>; crate::cache::MAX_BACKENDS];
            let mut positive_until: Option<u64> = None;

            for (slot_idx, delta, positive_tier) in ops {
                now = now.saturating_add(delta);
                clock.set(now);

                for expiry in &mut slot_missing_until {
                    if expiry.is_some_and(|until| now >= until) {
                        *expiry = None;
                    }
                }
                if positive_until.is_some_and(|until| now >= until) {
                    positive_until = None;
                }

                if let Some(existing) = entry.as_mut() {
                    existing.expire_stale_availability(base_ttl);
                    if existing.is_expired(base_ttl) {
                        entry = None;
                    }
                }

                let slot = AvailabilitySlot::new(slot_idx).unwrap();
                match positive_tier {
                    None => {
                        let target = entry.get_or_insert_with(|| DiskCachedArticle::missing(0.into()));
                        target.record_availability_missing(slot);
                        slot_missing_until[slot_idx] = Some(now.saturating_add(ttl_ms));
                    }
                    Some(tier) => {
                        if let Some(existing) = entry.as_mut() {
                            if !existing.availability().is_missing_slot(slot)
                                && !existing.is_complete_article()
                            {
                                let mut replacement = disk_cached_article_from_ingest_bytes(article_bytes).unwrap();
                                replacement.tier = ttl::CacheTier::new(tier);
                                replacement.availability = existing.availability();
                                replacement.set_negative_timestamps(existing.negative_timestamps());
                                *existing = replacement;
                                let eff = ttl::effective_ttl(base_ttl, ttl::CacheTier::new(tier)).get();
                                positive_until = Some(now.saturating_add(eff));
                            }
                        } else {
                            let mut created = disk_cached_article_from_ingest_bytes(article_bytes).unwrap();
                            created.tier = ttl::CacheTier::new(tier);
                            entry = Some(created);
                            let eff = ttl::effective_ttl(base_ttl, ttl::CacheTier::new(tier)).get();
                            positive_until = Some(now.saturating_add(eff));
                        }
                    }
                }

                // Round-trip encode/decode through foyer::Code on every step.
                if let Some(current) = entry.take() {
                    let mut encoded = Vec::new();
                    current.encode(&mut encoded).unwrap();
                    let mut decoded = DiskCachedArticle::decode(&mut encoded.as_slice()).unwrap();
                    decoded.expire_stale_availability(base_ttl);
                    if !decoded.is_expired(base_ttl) {
                        entry = Some(decoded);
                    }
                }

                let expected_any_missing = slot_missing_until.iter().any(Option::is_some);
                if positive_until.is_none() && !expected_any_missing {
                    prop_assert!(entry.is_none(), "expected disk entry expired at now={now}");
                } else {
                    let current = entry.as_ref().expect("disk entry should remain alive while positive or any 430 is unexpired");
                    for (idx, until) in slot_missing_until.iter().enumerate() {
                        let s = AvailabilitySlot::new(idx).unwrap();
                        prop_assert_eq!(
                            current.availability().is_missing_slot(s),
                            until.is_some(),
                            "disk slot {} mismatch at now={}",
                            idx,
                            now
                        );
                    }
                    if positive_until.is_some() {
                        prop_assert!(current.is_complete_article());
                        prop_assert_eq!(current.status_code(), StatusCode::new(220));
                    } else {
                        prop_assert!(!current.is_complete_article());
                        prop_assert_eq!(current.status_code(), StatusCode::new(430));
                    }
                }
            }
        }
    }

    #[test]
    fn higher_tier_positive_does_not_extend_a_negative_observation() {
        let mut entry = disk_cached_article_from_ingest_bytes(b"430 missing\r\n").unwrap();
        let slot = AvailabilitySlot::new(0).unwrap();
        entry.record_availability_missing(slot);
        entry.negative_timestamps[0] =
            ttl::CacheTimestampMillis::new(ttl::now_millis().saturating_sub(2000));
        entry.record_backend_has_status(CacheableStatusCode::Head, ttl::CacheTier::new(3));
        entry.expire_stale_availability(ttl::CacheTtlMillis::new(1000));
        assert!(entry.should_try_slot(slot));
    }

    #[test]
    fn backward_clock_step_does_not_expire_fresh_430_early_on_disk_missing_entry() {
        let clock = ttl::hold_now_millis(2_000);
        let base_ttl = ttl::CacheTtlMillis::new(1_000);
        let slot_a = AvailabilitySlot::new(0).unwrap();
        let slot_b = AvailabilitySlot::new(1).unwrap();
        let mut entry = DiskCachedArticle::missing(0.into());
        entry.record_availability_missing(slot_a);

        // Simulated backward wall-clock jump before re-recording slot_a and recording slot_b.
        clock.set(1_500);
        entry.record_availability_missing(slot_a);
        entry.record_availability_missing(slot_b);

        // At t = 2500, slot_a (recorded at 2000) and slot_b (1500+1000 -> expires at 2500)
        // must preserve slot_a without invalidating the whole Missing entry early.
        clock.set(2_500);
        entry.expire_stale_availability(base_ttl);
        assert!(!entry.is_expired(base_ttl));
        assert!(!entry.should_try_slot(slot_a));
        assert!(entry.should_try_slot(slot_b));
    }

    #[test]
    fn head_body_merge_and_stat_preserve_independent_per_slot_430_ttls() {
        let clock = ttl::hold_now_millis(10_000);
        let base_ttl = ttl::CacheTtlMillis::new(1_000);
        let slot0 = AvailabilitySlot::new(0).unwrap();
        let slot1 = AvailabilitySlot::new(1).unwrap();

        let mut head = DiskCachedArticle::from_contiguous_ingest_with_tier(
            b"221 0 <hb@example.com>\r\nSubject: H\r\n\r\n.\r\n",
            ttl::CacheTier::new(0),
        )
        .unwrap();
        head.record_availability_missing(slot0);

        clock.set(10_500);
        let body = DiskCachedArticle::from_contiguous_ingest_with_tier(
            b"222 0 <hb@example.com>\r\nBody\r\n.\r\n",
            ttl::CacheTier::new(1),
        )
        .unwrap();
        assert!(head.merge_compatible_sections(&body));
        head.record_availability_missing(slot1);
        head.record_backend_has_status(CacheableStatusCode::Stat, ttl::CacheTier::new(2));

        // Both merged 220 and slot0 (10_000+1000=11_000) expire at 11_000? Notice tier=1 extends 220!
        clock.set(11_000);
        head.expire_stale_availability(base_ttl);
        assert!(!head.is_expired(base_ttl));
        assert!(head.should_try_slot(slot0));
        assert!(!head.should_try_slot(slot1));
    }

    #[test]
    fn test_cacheable_status_code_as_u16() {
        assert_eq!(CacheableStatusCode::Article.as_u16(), 220);
        assert_eq!(CacheableStatusCode::Head.as_u16(), 221);
        assert_eq!(CacheableStatusCode::Body.as_u16(), 222);
        assert_eq!(CacheableStatusCode::Stat.as_u16(), 223);
        assert_eq!(CacheableStatusCode::Missing.as_u16(), 430);
    }

    #[test]
    fn test_cacheable_status_code_try_from_valid() {
        assert_eq!(
            CacheableStatusCode::try_from(220),
            Ok(CacheableStatusCode::Article)
        );
        assert_eq!(
            CacheableStatusCode::try_from(221),
            Ok(CacheableStatusCode::Head)
        );
        assert_eq!(
            CacheableStatusCode::try_from(222),
            Ok(CacheableStatusCode::Body)
        );
        assert_eq!(
            CacheableStatusCode::try_from(223),
            Ok(CacheableStatusCode::Stat)
        );
        assert_eq!(
            CacheableStatusCode::try_from(430),
            Ok(CacheableStatusCode::Missing)
        );
    }

    #[test]
    fn test_cacheable_status_code_try_from_invalid() {
        assert_eq!(CacheableStatusCode::try_from(219), Err(219));
        assert_eq!(CacheableStatusCode::try_from(224), Err(224));
        assert_eq!(CacheableStatusCode::try_from(429), Err(429));
        assert_eq!(CacheableStatusCode::try_from(431), Err(431));
        assert_eq!(CacheableStatusCode::try_from(200), Err(200));
        assert_eq!(CacheableStatusCode::try_from(201), Err(201));
        assert_eq!(CacheableStatusCode::try_from(211), Err(211));
        assert_eq!(CacheableStatusCode::try_from(411), Err(411));
        assert_eq!(CacheableStatusCode::try_from(480), Err(480));
        assert_eq!(CacheableStatusCode::try_from(500), Err(500));
        assert_eq!(CacheableStatusCode::try_from(0), Err(0));
        assert_eq!(CacheableStatusCode::try_from(u16::MAX), Err(u16::MAX));
    }

    #[test]
    fn test_cacheable_status_code_roundtrip() {
        for code in [
            CacheableStatusCode::Article,
            CacheableStatusCode::Head,
            CacheableStatusCode::Body,
            CacheableStatusCode::Stat,
            CacheableStatusCode::Missing,
        ] {
            let raw = code.as_u16();
            let back = CacheableStatusCode::try_from(raw).unwrap();
            assert_eq!(code, back);
        }
    }

    #[test]
    fn test_cacheable_status_code_clone_copy() {
        let a = CacheableStatusCode::Article;
        let b = a; // Copy
        assert_eq!(a, b);
    }

    #[test]
    fn test_cacheable_status_code_debug() {
        let dbg = format!("{:?}", CacheableStatusCode::Article);
        assert!(dbg.contains("Article"));
        let dbg = format!("{:?}", CacheableStatusCode::Missing);
        assert!(dbg.contains("Missing"));
    }

    #[test]
    fn test_cacheable_status_code_eq() {
        assert_eq!(CacheableStatusCode::Article, CacheableStatusCode::Article);
        assert_ne!(CacheableStatusCode::Article, CacheableStatusCode::Body);
        assert_ne!(CacheableStatusCode::Head, CacheableStatusCode::Missing);
    }

    #[test]
    fn test_cacheable_status_code_repr_u16_size() {
        use std::mem::size_of;
        assert_eq!(size_of::<CacheableStatusCode>(), size_of::<u16>());
    }

    #[test]
    fn test_cached_section_len_rejects_oversized_sections() {
        assert_eq!(
            CachedSectionLen::try_from_usize(CachedSectionLen::MAX)
                .unwrap()
                .get(),
            CachedSectionLen::MAX as u32
        );
        assert!(CachedSectionLen::try_from_usize(CachedSectionLen::MAX + 1).is_err());
        assert!(CachedSectionLen::from_wire((CachedSectionLen::MAX + 1) as u32).is_err());
    }

    // =========================================================================
    // DiskCachedArticle tests
    // =========================================================================

    fn disk_cached_article_from_ingest_bytes(
        buffer: impl AsRef<[u8]>,
    ) -> Option<DiskCachedArticle> {
        DiskCachedArticle::from_contiguous_ingest_with_tier(buffer, ttl::CacheTier::new(0))
    }

    #[test]
    fn test_disk_cached_article_basic() {
        let buffer = b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".to_vec();
        let mut entry =
            disk_cached_article_from_ingest_bytes(buffer.clone()).expect("valid status code");

        assert_eq!(
            render_response(&entry, RequestKind::Article, "<test@example.com>").unwrap(),
            buffer
        );
        assert_eq!(entry.status_code().as_u16(), 220);

        assert!(entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));

        entry.record_availability_missing(AvailabilitySlot::new(1).unwrap());
        assert!(entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(!entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));
    }

    #[test]
    fn disk_cached_article_ingests_contiguous_ingest_by_name() {
        let entry = disk_cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
        )
        .expect("valid status code");

        assert_eq!(entry.status_code().as_u16(), 220);
        assert!(matches!(entry.payload, CachedPayload::Article { .. }));
    }

    #[test]
    fn disk_cached_article_ingests_borrowed_ingest() {
        let entry = disk_cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".as_slice(),
        )
        .expect("valid status code");

        assert_eq!(entry.status_code().as_u16(), 220);
        assert!(matches!(entry.payload, CachedPayload::Article { .. }));
    }

    #[test]
    fn disk_cached_article_ingests_cache_ingest_response_without_required_vec() {
        let entry = DiskCachedArticle::from_unframed_ingest_for_test(
            crate::cache::CacheIngestResponse::Inline(smallvec::SmallVec::<[u8; 128]>::from_slice(
                b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
            )),
            ttl::CacheTier::new(0),
        )
        .expect("valid status code");

        assert_eq!(entry.status_code().as_u16(), 220);
        assert!(matches!(entry.payload, CachedPayload::Article { .. }));
    }

    #[test]
    fn disk_cached_article_ingests_chunked_cache_ingest_response() {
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

        let entry = DiskCachedArticle::from_unframed_ingest_for_test(
            crate::cache::CacheIngestResponse::Chunked(response),
            ttl::CacheTier::new(0),
        )
        .expect("valid status code");

        assert_eq!(entry.status_code().as_u16(), 220);
        match entry.payload {
            CachedPayload::Article { headers, body, .. } => {
                assert_eq!(headers.as_ref(), b"Subject: Test\r\n");
                assert_eq!(body.as_ref(), b"Body\r\n");
            }
            other => panic!("expected article payload, got {other:?}"),
        }
    }

    #[test]
    fn decodes_legacy_sections_with_the_new_content_boundary() {
        let mut entry = disk_cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n",
        )
        .expect("valid status code");
        if let CachedPayload::Article { headers, body } = &mut entry.payload {
            *headers = std::sync::Arc::from(b"Subject: Test".as_slice());
            *body = std::sync::Arc::from(b"Body".as_slice());
        } else {
            panic!("expected article payload");
        }

        let mut encoded = Vec::new();
        entry.encode(&mut encoded).unwrap();
        encoded[..4].copy_from_slice(&DISK_ENTRY_MAGIC_V8.to_le_bytes());
        // V8/V9 stored an 8-byte article number right after the payload-kind byte.
        let kind_pos = DISK_ENTRY_FIXED_SIZE;
        encoded.splice(kind_pos + 1..kind_pos + 1, 7u64.to_le_bytes());

        let decoded = DiskCachedArticle::decode(&mut encoded.as_slice()).unwrap();
        match decoded.payload {
            CachedPayload::Article { headers, body } => {
                assert_eq!(headers.as_ref(), b"Subject: Test\r\n");
                assert_eq!(body.as_ref(), b"Body\r\n");
            }
            other => panic!("expected article payload, got {other:?}"),
        }
    }

    #[test]
    fn legacy_empty_sections_are_rejected_while_v9_preserves_wire_boundary() {
        let article = b"220 0 <test@example.com>\r\n\r\n.\r\n";
        let head = crate::session::multiline_framing::empty_multiline_response_fixture(221);
        let body = crate::session::multiline_framing::empty_multiline_response_fixture(222);
        let cases = [
            (RequestKind::Article, article.as_slice()),
            (RequestKind::Head, head.as_slice()),
            (RequestKind::Body, body.as_slice()),
        ];

        for (request_kind, expected) in cases {
            let entry = disk_cached_article_from_ingest_bytes(expected)
                .expect("valid empty multiline response");
            let mut encoded_v8 = Vec::new();
            entry.encode(&mut encoded_v8).unwrap();
            encoded_v8[..4].copy_from_slice(&DISK_ENTRY_MAGIC_V8.to_le_bytes());
            let kind_pos = DISK_ENTRY_FIXED_SIZE;
            encoded_v8.splice(kind_pos + 1..kind_pos + 1, u64::MAX.to_le_bytes());
            assert!(
                DiskCachedArticle::decode(&mut encoded_v8.as_slice()).is_err(),
                "V8 empty section for {request_kind:?} is ambiguous and must fail decode"
            );

            let mut encoded_v9 = encoded_v8;
            encoded_v9[..4].copy_from_slice(&DISK_ENTRY_MAGIC_V9.to_le_bytes());
            let decoded = DiskCachedArticle::decode(&mut encoded_v9.as_slice()).unwrap();
            assert_eq!(
                render_response(&decoded, request_kind, "<test@example.com>").unwrap(),
                expected,
                "{request_kind:?}"
            );
        }
    }

    #[test]
    fn test_disk_cached_article_response_do_not_clone_payload() {
        let buffer = b"220 7 <test@example.com>\r\nSubject: Test\r\n\r\nBody\r\n.\r\n".to_vec();
        let entry = disk_cached_article_from_ingest_bytes(buffer).expect("valid status code");

        let response = entry
            .cached_response_for(RequestKind::Head, "<test@example.com>")
            .expect("article cache entry can serve HEAD");

        let mut rendered = Vec::with_capacity(response.wire_len().get());
        block_on(response.write_to(&mut rendered)).unwrap();
        assert_eq!(
            rendered,
            b"221 0 <test@example.com>\r\nSubject: Test\r\n.\r\n"
        );
    }

    #[test]
    fn test_disk_cached_article_availability() {
        let mut entry = disk_cached_article_from_ingest_bytes(b"220 ok\r\n").expect("valid");

        for i in 0..8 {
            assert!(entry.should_try_slot(AvailabilitySlot::new(i).unwrap()));
        }

        entry.record_availability_missing(AvailabilitySlot::new(0).unwrap());
        entry.record_availability_missing(AvailabilitySlot::new(2).unwrap());
        entry.record_availability_missing(AvailabilitySlot::new(4).unwrap());

        assert!(!entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));
        assert!(!entry.should_try_slot(AvailabilitySlot::new(2).unwrap()));
        assert!(entry.should_try_slot(AvailabilitySlot::new(3).unwrap()));
        assert!(!entry.should_try_slot(AvailabilitySlot::new(4).unwrap()));

        let avail = entry.availability();
        assert!(avail.is_missing_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(!avail.is_missing_slot(AvailabilitySlot::new(1).unwrap()));
    }

    #[test]
    fn test_disk_cached_article_command_matching() {
        let article =
            disk_cached_article_from_ingest_bytes(b"220 0 <id>\r\nH: V\r\n\r\nB\r\n.\r\n")
                .expect("valid");
        assert!(
            article
                .cached_response_for(RequestKind::Article, "<id>")
                .is_some()
        );
        assert!(
            article
                .cached_response_for(RequestKind::Body, "<id>")
                .is_some()
        );
        assert!(
            article
                .cached_response_for(RequestKind::Head, "<id>")
                .is_some()
        );

        let body =
            disk_cached_article_from_ingest_bytes(b"222 0 <id>\r\nB\r\n.\r\n").expect("valid");
        assert!(
            body.cached_response_for(RequestKind::Article, "<id>")
                .is_none()
        );
        assert!(
            body.cached_response_for(RequestKind::Body, "<id>")
                .is_some()
        );
        assert!(
            body.cached_response_for(RequestKind::Head, "<id>")
                .is_none()
        );

        let head =
            disk_cached_article_from_ingest_bytes(b"221 0 <id>\r\nH: V\r\n.\r\n").expect("valid");
        assert!(
            head.cached_response_for(RequestKind::Article, "<id>")
                .is_none()
        );
        assert!(
            head.cached_response_for(RequestKind::Body, "<id>")
                .is_none()
        );
        assert!(
            head.cached_response_for(RequestKind::Head, "<id>")
                .is_some()
        );
    }

    #[test]
    fn test_disk_cached_article_rejects_invalid() {
        assert!(disk_cached_article_from_ingest_bytes(b"999 invalid\r\n").is_none());
        assert!(disk_cached_article_from_ingest_bytes(vec![]).is_none());
        assert!(disk_cached_article_from_ingest_bytes(b"20").is_none());
        assert!(disk_cached_article_from_ingest_bytes(b"abc\r\n").is_none());

        assert!(disk_cached_article_from_ingest_bytes(b"220 article\r\n").is_some());
        assert!(disk_cached_article_from_ingest_bytes(b"221 head\r\n").is_some());
        assert!(disk_cached_article_from_ingest_bytes(b"222 body\r\n").is_some());
        assert!(disk_cached_article_from_ingest_bytes(b"223 stat\r\n").is_some());
        assert!(disk_cached_article_from_ingest_bytes(b"430 not found\r\n").is_some());
    }

    // =========================================================================
    // Entry status_code field uses enum
    // =========================================================================

    #[test]
    fn test_entry_status_code_returns_protocol_status_code() {
        let entry = disk_cached_article_from_ingest_bytes(b"220 0 <id>\r\n").unwrap();
        let sc = entry.status_code();
        assert_eq!(sc.as_u16(), 220);

        let entry = disk_cached_article_from_ingest_bytes(b"430 not found\r\n").unwrap();
        let sc = entry.status_code();
        assert_eq!(sc.as_u16(), 430);
    }

    #[test]
    fn test_entry_each_cacheable_code() {
        let cases: &[(&[u8], u16)] = &[
            (b"220 article\r\n", 220),
            (b"221 head\r\n", 221),
            (b"222 body\r\n", 222),
            (b"223 stat\r\n", 223),
            (b"430 missing\r\n", 430),
        ];
        for (buf, expected) in cases {
            let entry = disk_cached_article_from_ingest_bytes(buf)
                .unwrap_or_else(|| panic!("should accept code {expected}"));
            assert_eq!(entry.status_code().as_u16(), *expected);
        }
    }

    #[test]
    fn test_entry_rejects_non_cacheable_nntp_codes() {
        for code in [200, 201, 211, 411, 480, 500, 502] {
            let buf = format!("{code} response\r\n").into_bytes();
            assert!(
                disk_cached_article_from_ingest_bytes(buf).is_none(),
                "code {code} should be rejected"
            );
        }
    }

    // =========================================================================
    // Code encode/decode roundtrip
    // =========================================================================

    #[test]
    fn test_code_encode_decode_roundtrip_article() {
        let entry = disk_cached_article_from_ingest_bytes(
            b"220 0 <t@x>\r\nSubject: T\r\n\r\nBody\r\n.\r\n",
        )
        .unwrap();
        let mut buf = Vec::new();
        entry.encode(&mut buf).unwrap();
        let decoded = DiskCachedArticle::decode(&mut buf.as_slice()).unwrap();

        assert_eq!(decoded.status_code().as_u16(), 220);
        assert_entry_eq(&entry, &decoded);
    }

    #[test]
    fn test_code_encode_decode_roundtrip_all_codes() {
        let buffers: &[&[u8]] = &[
            b"220 article\r\n",
            b"221 head\r\n",
            b"222 body\r\n",
            b"223 stat\r\n",
            b"430 missing\r\n",
        ];
        for raw in buffers {
            let entry = disk_cached_article_from_ingest_bytes(raw).unwrap();
            let mut encoded = Vec::new();
            entry.encode(&mut encoded).unwrap();
            let decoded = DiskCachedArticle::decode(&mut encoded.as_slice()).unwrap();
            assert_eq!(decoded.status_code().as_u16(), entry.status_code().as_u16());
            assert_entry_eq(&entry, &decoded);
        }
    }

    #[test]
    fn test_code_decode_rejects_invalid_status() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&DISK_ENTRY_MAGIC_V6.to_le_bytes());
        buf.extend_from_slice(&999u16.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.extend_from_slice(&0u64.to_le_bytes());
        buf.push(0);
        buf.extend_from_slice(&5u32.to_le_bytes());
        buf.extend_from_slice(b"hello");

        let result = DiskCachedArticle::decode(&mut buf.as_slice());
        assert!(result.is_err());
    }

    #[test]
    fn test_code_decode_rejects_non_current_magic() {
        let entry = disk_cached_article_from_ingest_bytes(b"220 article\r\n").unwrap();
        let mut encoded = Vec::new();
        entry.encode(&mut encoded).unwrap();
        encoded[..4].copy_from_slice(&0x4e50_4335u32.to_le_bytes());

        let result = DiskCachedArticle::decode(&mut encoded.as_slice());
        assert!(result.is_err());
    }

    #[test]
    fn test_code_encode_decode_preserves_tier() {
        let entry = DiskCachedArticle::from_contiguous_ingest_with_tier(
            b"220 article\r\n",
            ttl::CacheTier::new(3),
        )
        .unwrap();
        assert_eq!(entry.tier().get(), 3);

        let mut encoded = Vec::new();
        entry.encode(&mut encoded).unwrap();
        let decoded = DiskCachedArticle::decode(&mut encoded.as_slice()).unwrap();
        assert_eq!(decoded.tier().get(), 3);
    }

    #[test]
    fn test_code_encode_decode_preserves_availability() {
        let mut entry = disk_cached_article_from_ingest_bytes(b"220 ok\r\n").unwrap();
        entry.record_availability_missing(AvailabilitySlot::new(2).unwrap());

        let mut encoded = Vec::new();
        entry.encode(&mut encoded).unwrap();
        let decoded = DiskCachedArticle::decode(&mut encoded.as_slice()).unwrap();

        assert!(decoded.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(decoded.should_try_slot(AvailabilitySlot::new(1).unwrap()));
        assert!(!decoded.should_try_slot(AvailabilitySlot::new(2).unwrap()));
    }

    #[test]
    fn test_code_encode_decode_preserves_negative_timestamps() {
        let mut entry = disk_cached_article_from_ingest_bytes(b"220 ok\r\n").unwrap();
        entry.record_availability_missing(AvailabilitySlot::new(1).unwrap());
        let mut timestamps = [ttl::CacheTimestampMillis::new(0); crate::cache::MAX_BACKENDS];
        timestamps[1] = ttl::CacheTimestampMillis::new(123_456);
        entry.set_negative_timestamps(timestamps);

        let mut encoded = Vec::new();
        entry.encode(&mut encoded).unwrap();
        let decoded = DiskCachedArticle::decode(&mut encoded.as_slice()).unwrap();

        assert_eq!(decoded.negative_timestamps(), timestamps);
        assert!(!decoded.should_try_slot(AvailabilitySlot::new(1).unwrap()));
    }

    #[test]
    fn negative_availability_expires_per_backend_after_positive_update() {
        let mut entry = disk_cached_article_from_ingest_bytes(b"220 ok\r\n").unwrap();
        entry.record_availability_missing(AvailabilitySlot::new(0).unwrap());
        entry.record_availability_missing(AvailabilitySlot::new(1).unwrap());
        entry.negative_timestamps[0] = ttl::CacheTimestampMillis::new(0);
        entry.negative_timestamps[1] =
            ttl::CacheTimestampMillis::new(ttl::now_millis().saturating_add(60_000));

        entry.record_backend_has_status(CacheableStatusCode::Stat, ttl::CacheTier::new(0));
        entry.expire_stale_availability(ttl::CacheTtlMillis::new(1));

        assert!(entry.should_try_slot(AvailabilitySlot::new(0).unwrap()));
        assert!(!entry.should_try_slot(AvailabilitySlot::new(1).unwrap()));
    }

    #[test]
    fn test_code_estimated_size() {
        let entry = disk_cached_article_from_ingest_bytes(b"220 article\r\n").unwrap();
        let expected = entry.encoded_len();
        assert_eq!(entry.estimated_size(), expected);
    }

    // =========================================================================
    // is_complete_article
    // =========================================================================

    #[test]
    fn test_is_complete_article_220() {
        let entry = disk_cached_article_from_ingest_bytes(
            b"220 0 <t@x>\r\nSubject: T\r\n\r\nBody\r\n.\r\n",
        )
        .unwrap();
        assert!(entry.is_complete_article());
    }

    #[test]
    fn test_is_complete_article_222() {
        let entry =
            disk_cached_article_from_ingest_bytes(b"222 0 <t@x>\r\n\r\nBody content\r\n.\r\n")
                .unwrap();
        assert!(!entry.is_complete_article());
    }

    #[test]
    fn test_is_complete_article_false_for_head() {
        let entry =
            disk_cached_article_from_ingest_bytes(b"221 0 <t@x>\r\nSubject: T\r\n.\r\n").unwrap();
        assert!(!entry.is_complete_article());
    }

    #[test]
    fn successful_status_update_preserves_cached_head() {
        let head = b"221 0 <id>\r\nH: V\r\n.\r\n";
        let mut entry = disk_cached_article_from_ingest_bytes(head).unwrap();

        entry.record_backend_has_status(CacheableStatusCode::Stat, ttl::CacheTier::new(0));

        assert_eq!(
            render_response(&entry, RequestKind::Head, "<id>").as_deref(),
            Some(head.as_slice())
        );
    }

    #[test]
    fn compatible_head_and_body_sections_merge() {
        let head_bytes = b"221 0 <id>\r\nH: V\r\n.\r\n";
        let body_bytes = b"222 0 <id>\r\nB\r\n.\r\n";
        let mut head = disk_cached_article_from_ingest_bytes(head_bytes).unwrap();
        let body = disk_cached_article_from_ingest_bytes(body_bytes).unwrap();

        assert!(head.merge_compatible_sections(&body));
        assert_eq!(
            render_response(&head, RequestKind::Head, "<id>").as_deref(),
            Some(head_bytes.as_slice())
        );
        assert_eq!(
            render_response(&head, RequestKind::Body, "<id>").as_deref(),
            Some(body_bytes.as_slice())
        );
        assert_eq!(
            render_response(&head, RequestKind::Article, "<id>").as_deref(),
            Some(b"220 0 <id>\r\nH: V\r\n\r\nB\r\n.\r\n".as_slice())
        );
    }

    #[test]
    fn compatible_body_then_head_sections_merge() {
        let head_bytes = b"221 0 <id>\r\nH: V\r\n.\r\n";
        let body_bytes = b"222 0 <id>\r\nB\r\n.\r\n";
        let mut body = disk_cached_article_from_ingest_bytes(body_bytes).unwrap();
        let head = disk_cached_article_from_ingest_bytes(head_bytes).unwrap();

        assert!(body.merge_compatible_sections(&head));
        assert_eq!(
            render_response(&body, RequestKind::Head, "<id>").as_deref(),
            Some(head_bytes.as_slice())
        );
        assert_eq!(
            render_response(&body, RequestKind::Body, "<id>").as_deref(),
            Some(body_bytes.as_slice())
        );
        assert_eq!(
            render_response(&body, RequestKind::Article, "<id>").as_deref(),
            Some(b"220 0 <id>\r\nH: V\r\n\r\nB\r\n.\r\n".as_slice())
        );
    }

    #[test]
    fn merging_sections_keeps_the_longer_tier_ttl() {
        let mut head = DiskCachedArticle::from_contiguous_ingest_with_tier(
            b"221 0 <id>\r\nH: V\r\n.\r\n",
            ttl::CacheTier::new(1),
        )
        .unwrap();
        let body = DiskCachedArticle::from_contiguous_ingest_with_tier(
            b"222 0 <id>\r\nB\r\n.\r\n",
            ttl::CacheTier::new(3),
        )
        .unwrap();

        assert!(head.merge_compatible_sections(&body));
        assert_eq!(head.tier(), ttl::CacheTier::new(3));
    }

    #[test]
    fn disagreeing_article_numbers_merge_without_either_number() {
        let mut head = DiskCachedArticle::from_contiguous_ingest_with_tier(
            b"221 10 <id>\r\nH: V\r\n.\r\n",
            ttl::CacheTier::new(0),
        )
        .unwrap();
        let body = DiskCachedArticle::from_contiguous_ingest_with_tier(
            b"222 11 <id>\r\nB\r\n.\r\n",
            ttl::CacheTier::new(0),
        )
        .unwrap();

        assert!(head.merge_compatible_sections(&body));
        assert_eq!(
            render_response(&head, RequestKind::Head, "<id>").as_deref(),
            Some(b"221 0 <id>\r\nH: V\r\n.\r\n".as_slice())
        );
        assert_eq!(
            render_response(&head, RequestKind::Body, "<id>").as_deref(),
            Some(b"222 0 <id>\r\nB\r\n.\r\n".as_slice())
        );
        assert_eq!(
            render_response(&head, RequestKind::Article, "<id>").as_deref(),
            Some(b"220 0 <id>\r\nH: V\r\n\r\nB\r\n.\r\n".as_slice())
        );
    }

    #[test]
    fn merging_head_with_trailing_blank_line_emits_single_separator() {
        let head_bytes = b"221 0 <hb@example.com>\r\nSubject: H\r\n\r\n.\r\n";
        let body_bytes = b"222 0 <hb@example.com>\r\nBody\r\n.\r\n";
        let expected_article = b"220 0 <hb@example.com>\r\nSubject: H\r\n\r\nBody\r\n.\r\n";

        let mut head = disk_cached_article_from_ingest_bytes(head_bytes).unwrap();
        let body = disk_cached_article_from_ingest_bytes(body_bytes).unwrap();
        assert!(head.merge_compatible_sections(&body));
        assert_eq!(
            render_response(&head, RequestKind::Article, "<hb@example.com>").as_deref(),
            Some(expected_article.as_slice())
        );

        let mut body_first = disk_cached_article_from_ingest_bytes(body_bytes).unwrap();
        let head_second = disk_cached_article_from_ingest_bytes(head_bytes).unwrap();
        assert!(body_first.merge_compatible_sections(&head_second));
        assert_eq!(
            render_response(&body_first, RequestKind::Article, "<hb@example.com>").as_deref(),
            Some(expected_article.as_slice())
        );
    }

    proptest::proptest! {
        // Guards disk cache merge & V9/V10 backward-compat bugs:
        // - merging empty or blank-only/repeated-blank 221 HEAD with 222 BODY corrupted ARTICLE
        // - V9 entries carried an 8-byte article number that must be skipped cleanly and render as 0
        #[test]
        fn prop_disk_article_merge_and_legacy_decode_roundtrip(
            headers in prop::collection::vec(
                (prop_oneof![Just("Subject"), Just("From")], "[a-zA-Z0-9 -]{1,12}"),
                0..=2,
            ),
            trailing_blanks in 0usize..=3,
            body_lines in prop::collection::vec("[a-zA-Z0-9 ]{0,12}", 0..=3),
            legacy_v9 in any::<bool>(),
            head_first in any::<bool>(),
        ) {
            let msg_id = "<disk@example.com>";
            let hdr_bytes: Vec<u8> = headers
                .iter()
                .flat_map(|(k, v)| format!("{k}: {v}\r\n").into_bytes())
                .collect();
            let body_bytes: Vec<u8> = body_lines
                .iter()
                .flat_map(|l| format!("{l}\r\n").into_bytes())
                .collect();
            let extra_blanks = b"\r\n".repeat(trailing_blanks);

            let head_wire = [b"221 7 ".as_slice(), msg_id.as_bytes(), b"\r\n", &hdr_bytes, &extra_blanks, b".\r\n"].concat();
            let body_wire = [b"222 9 ".as_slice(), msg_id.as_bytes(), b"\r\n", &body_bytes, b".\r\n"].concat();
            let expected_article = [b"220 0 ".as_slice(), msg_id.as_bytes(), b"\r\n", &hdr_bytes, b"\r\n", &body_bytes, b".\r\n"].concat();
            let expected_head = [b"221 0 ".as_slice(), msg_id.as_bytes(), b"\r\n", &hdr_bytes, b".\r\n"].concat();
            let expected_body = [b"222 0 ".as_slice(), msg_id.as_bytes(), b"\r\n", &body_bytes, b".\r\n"].concat();

            let (mut first, second) = if head_first {
                (disk_cached_article_from_ingest_bytes(&head_wire).unwrap(), disk_cached_article_from_ingest_bytes(&body_wire).unwrap())
            } else {
                (disk_cached_article_from_ingest_bytes(&body_wire).unwrap(), disk_cached_article_from_ingest_bytes(&head_wire).unwrap())
            };
            prop_assert!(first.merge_compatible_sections(&second));
            prop_assert!(first.is_complete_article());

            let mut encoded = Vec::new();
            first.encode(&mut encoded).unwrap();
            if legacy_v9 {
                encoded[..4].copy_from_slice(&DISK_ENTRY_MAGIC_V9.to_le_bytes());
                let kind_pos = DISK_ENTRY_FIXED_SIZE;
                encoded.splice(kind_pos + 1..kind_pos + 1, 7u64.to_le_bytes());
            }
            let decoded = DiskCachedArticle::decode(&mut encoded.as_slice()).unwrap();
            prop_assert!(decoded.is_complete_article());
            let expected_stat = format!("223 0 {msg_id}\r\n");
            let rendered_article = render_response(&decoded, RequestKind::Article, msg_id);
            let rendered_head = render_response(&decoded, RequestKind::Head, msg_id);
            let rendered_body = render_response(&decoded, RequestKind::Body, msg_id);
            let rendered_stat = render_response(&decoded, RequestKind::Stat, msg_id);
            prop_assert_eq!(rendered_article.as_deref(), Some(expected_article.as_slice()));
            prop_assert_eq!(rendered_head.as_deref(), Some(expected_head.as_slice()));
            prop_assert_eq!(rendered_body.as_deref(), Some(expected_body.as_slice()));
            prop_assert_eq!(rendered_stat.as_deref(), Some(expected_stat.as_bytes()));
        }
    }

    #[test]
    fn separator_less_article_is_availability_only() {
        let entry = disk_cached_article_from_ingest_bytes(
            b"220 0 <test@example.com>\r\nSubject: H\r\n.\r\n",
        )
        .unwrap();

        assert!(matches!(entry.payload, CachedPayload::AvailabilityOnly));
        assert!(!entry.is_complete_article());
        for request_kind in [
            RequestKind::Article,
            RequestKind::Head,
            RequestKind::Body,
            RequestKind::Stat,
        ] {
            assert!(
                render_response(&entry, request_kind, "<test@example.com>").is_none(),
                "{request_kind:?}"
            );
        }
    }

    #[test]
    fn merged_sections_always_render_article_number_zero() {
        let mut head = disk_cached_article_from_ingest_bytes(b"221 <id>\r\nH: V\r\n.\r\n").unwrap();
        let body = disk_cached_article_from_ingest_bytes(b"222 7 <id>\r\nB\r\n.\r\n").unwrap();

        assert!(head.merge_compatible_sections(&body));
        assert_eq!(
            render_response(&head, RequestKind::Article, "<id>").as_deref(),
            Some(b"220 0 <id>\r\nH: V\r\n\r\nB\r\n.\r\n".as_slice())
        );
    }

    #[test]
    fn test_is_complete_article_false_for_stat() {
        let entry = disk_cached_article_from_ingest_bytes(b"223 0 <t@x>\r\n").unwrap();
        assert!(!entry.is_complete_article());
    }

    #[test]
    fn test_is_complete_article_false_for_430() {
        let entry = disk_cached_article_from_ingest_bytes(b"430 not found\r\n").unwrap();
        assert!(!entry.is_complete_article());
    }

    #[test]
    fn test_is_complete_article_false_for_too_small_buffer() {
        let entry = disk_cached_article_from_ingest_bytes(b"220 ok\r\n.\r\n").unwrap();
        assert!(!entry.is_complete_article());
    }

    // =========================================================================
    // cached_response_for
    // =========================================================================

    #[test]
    fn test_cached_response_for_stat_from_220() {
        let entry = disk_cached_article_from_ingest_bytes(
            b"220 0 <t@x>\r\nSubject: T\r\n\r\nBody\r\n.\r\n",
        )
        .unwrap();
        let resp = render_response(&entry, RequestKind::Stat, "<t@x>").expect("should serve STAT");
        assert_eq!(resp, b"223 0 <t@x>\r\n");
    }

    #[test]
    fn test_cached_response_for_stat_from_221() {
        let entry =
            disk_cached_article_from_ingest_bytes(b"221 0 <t@x>\r\nSubject: T\r\n.\r\n").unwrap();
        let resp = render_response(&entry, RequestKind::Stat, "<t@x>")
            .expect("should serve STAT from head");
        assert_eq!(resp, b"223 0 <t@x>\r\n");
    }

    #[test]
    fn test_cached_response_for_stat_from_222() {
        let entry =
            disk_cached_article_from_ingest_bytes(b"222 0 <t@x>\r\n\r\nBody content\r\n.\r\n")
                .unwrap();
        let resp = render_response(&entry, RequestKind::Stat, "<t@x>")
            .expect("should serve STAT from body");
        assert_eq!(resp, b"223 0 <t@x>\r\n");
    }

    #[test]
    fn test_cached_response_for_stat_not_from_430() {
        let entry = disk_cached_article_from_ingest_bytes(b"430 not found\r\n").unwrap();
        assert!(render_response(&entry, RequestKind::Stat, "<t@x>").is_none());
    }

    #[test]
    fn test_cached_response_for_article_direct() {
        let buf = b"220 0 <t@x>\r\nSubject: T\r\n\r\nBody\r\n.\r\n".to_vec();
        let entry = disk_cached_article_from_ingest_bytes(buf.clone()).unwrap();
        let resp =
            render_response(&entry, RequestKind::Article, "<t@x>").expect("should serve ARTICLE");
        assert_eq!(resp, buf);

        let response = entry
            .cached_response_for(RequestKind::Article, "<t@x>")
            .expect("should serve ARTICLE by request kind");
        let mut out = Vec::with_capacity(response.wire_len().get());
        block_on(response.write_to(&mut out)).unwrap();
        assert_eq!(out, buf);
    }

    #[test]
    fn test_cached_response_for_body_from_220() {
        let buf = b"220 0 <t@x>\r\nSubject: T\r\n\r\nBody\r\n.\r\n".to_vec();
        let entry = disk_cached_article_from_ingest_bytes(buf).unwrap();
        let resp = render_response(&entry, RequestKind::Body, "<t@x>").expect("220 can serve BODY");
        assert_eq!(resp, b"222 0 <t@x>\r\nBody\r\n.\r\n");
    }

    #[test]
    fn test_cached_response_for_head_from_220() {
        let buf = b"220 0 <t@x>\r\nSubject: T\r\n\r\nBody\r\n.\r\n".to_vec();
        let entry = disk_cached_article_from_ingest_bytes(buf).unwrap();
        let resp = render_response(&entry, RequestKind::Head, "<t@x>").expect("220 can serve HEAD");
        assert_eq!(resp, b"221 0 <t@x>\r\nSubject: T\r\n.\r\n");
    }

    #[test]
    fn test_cached_response_for_body_cannot_serve_article() {
        let entry =
            disk_cached_article_from_ingest_bytes(b"222 0 <t@x>\r\n\r\nBody content\r\n.\r\n")
                .unwrap();
        assert!(render_response(&entry, RequestKind::Article, "<t@x>").is_none());
    }

    #[test]
    fn test_cached_response_for_head_cannot_serve_body() {
        let entry =
            disk_cached_article_from_ingest_bytes(b"221 0 <t@x>\r\nSubject: T\r\n.\r\n").unwrap();
        assert!(render_response(&entry, RequestKind::Body, "<t@x>").is_none());
    }

    #[test]
    fn test_with_tier_sets_tier() {
        let entry = DiskCachedArticle::from_contiguous_ingest_with_tier(
            b"220 ok\r\n",
            ttl::CacheTier::new(5),
        )
        .unwrap();
        assert_eq!(entry.tier().get(), 5);
    }

    #[test]
    fn test_with_tier_zero_default() {
        let entry = disk_cached_article_from_ingest_bytes(b"220 ok\r\n").unwrap();
        assert_eq!(entry.tier().get(), 0);
    }

    #[test]
    fn test_with_tier_rejects_invalid_code() {
        assert!(
            DiskCachedArticle::from_contiguous_ingest_with_tier(
                b"999 bad\r\n",
                ttl::CacheTier::new(0)
            )
            .is_none()
        );
    }

    // =========================================================================
    // Property tests for DiskCachedArticle codec
    // =========================================================================

    #[test]
    fn prop_disk_cached_article_encode_decode_roundtrip_220() {
        let original = disk_cached_article_from_ingest_bytes(
            b"220 article\r\nMid: <test@example.com>\r\n\r\nbody\r\n.\r\n",
        )
        .unwrap();

        let mut buffer = Vec::new();
        original.encode(&mut buffer).unwrap();

        let mut reader = std::io::Cursor::new(buffer);
        let decoded = DiskCachedArticle::decode(&mut reader).unwrap();

        assert_entry_eq(&original, &decoded);
        assert_eq!(original.tier().get(), decoded.tier().get());
    }

    #[test]
    fn prop_disk_cached_article_encode_decode_roundtrip_221() {
        let original = disk_cached_article_from_ingest_bytes(
            b"221 headers\r\nMid: <test@example.com>\r\n\r\n.\r\n",
        )
        .unwrap();

        let mut buffer = Vec::new();
        original.encode(&mut buffer).unwrap();

        let mut reader = std::io::Cursor::new(buffer);
        let decoded = DiskCachedArticle::decode(&mut reader).unwrap();

        assert_entry_eq(&original, &decoded);
    }

    #[test]
    fn prop_disk_cached_article_encode_decode_roundtrip_222() {
        let original =
            disk_cached_article_from_ingest_bytes(b"222 body\r\n\r\nbody content\r\n.\r\n")
                .unwrap();

        let mut buffer = Vec::new();
        original.encode(&mut buffer).unwrap();

        let mut reader = std::io::Cursor::new(buffer);
        let decoded = DiskCachedArticle::decode(&mut reader).unwrap();

        assert_entry_eq(&original, &decoded);
    }

    #[test]
    fn prop_disk_cached_article_encode_decode_roundtrip_223() {
        let original = disk_cached_article_from_ingest_bytes(b"223 stat\r\n.\r\n").unwrap();

        let mut buffer = Vec::new();
        original.encode(&mut buffer).unwrap();

        let mut reader = std::io::Cursor::new(buffer);
        let decoded = DiskCachedArticle::decode(&mut reader).unwrap();

        assert_entry_eq(&original, &decoded);
    }

    #[test]
    fn prop_disk_cached_article_encode_decode_roundtrip_430() {
        let original = disk_cached_article_from_ingest_bytes(b"430 missing\r\n.\r\n").unwrap();

        let mut buffer = Vec::new();
        original.encode(&mut buffer).unwrap();

        let mut reader = std::io::Cursor::new(buffer);
        let decoded = DiskCachedArticle::decode(&mut reader).unwrap();

        assert_entry_eq(&original, &decoded);
    }

    #[test]
    fn prop_disk_cached_article_estimated_size_matches_encoded() {
        let codes: Vec<&[u8]> = vec![
            b"220 article\r\nMid: <test@example.com>\r\n\r\nbody\r\n.\r\n",
            b"221 headers\r\nMid: <test@example.com>\r\n\r\n.\r\n",
            b"222 body\r\nbody content\r\n.\r\n",
            b"223 stat\r\n.\r\n",
            b"430 missing\r\n.\r\n",
        ];

        for code in &codes {
            let entry = disk_cached_article_from_ingest_bytes(code).unwrap();
            let estimated = entry.estimated_size();

            let mut buffer = Vec::new();
            entry.encode(&mut buffer).unwrap();

            assert_eq!(
                estimated,
                buffer.len(),
                "estimated_size mismatch for {:?}",
                std::str::from_utf8(code)
            );
        }
    }

    #[test]
    fn prop_disk_cached_article_decode_rejects_invalid_status_code() {
        // Create a valid encoding but with an invalid status code
        let mut buffer = Vec::new();

        // Write invalid status code (500)
        buffer.extend_from_slice(&500u16.to_le_bytes());
        // Write dummy header bytes
        buffer.extend_from_slice(&[0u8, 0u8]);
        // Write dummy timestamp
        buffer.extend_from_slice(&0u64.to_le_bytes());
        // Write dummy tier
        buffer.push(0u8);
        // Write dummy length
        buffer.extend_from_slice(&0u32.to_le_bytes());

        let mut reader = std::io::Cursor::new(buffer);
        let result = DiskCachedArticle::decode(&mut reader);

        assert!(result.is_err(), "Should reject invalid status code 500");
    }

    #[test]
    fn prop_disk_cached_article_preserves_tier() {
        for tier in [0u8, 1, 5, 10, 255] {
            let entry = DiskCachedArticle::from_contiguous_ingest_with_tier(
                b"220 article\r\nMid: <test@example.com>\r\n\r\nbody\r\n.\r\n",
                ttl::CacheTier::new(tier),
            )
            .unwrap();

            let mut buffer = Vec::new();
            entry.encode(&mut buffer).unwrap();

            let mut reader = std::io::Cursor::new(buffer);
            let decoded = DiskCachedArticle::decode(&mut reader).unwrap();

            assert_eq!(tier, decoded.tier().get(), "Tier mismatch");
        }
    }

    #[test]
    fn prop_disk_cached_article_preserves_availability() {
        let entry = disk_cached_article_from_ingest_bytes(
            b"220 article\r\nMid: <test@example.com>\r\n\r\nbody\r\n.\r\n",
        )
        .unwrap();

        let mut buffer = Vec::new();
        entry.encode(&mut buffer).unwrap();

        let mut reader = std::io::Cursor::new(buffer);
        let decoded = DiskCachedArticle::decode(&mut reader).unwrap();

        assert_eq!(
            entry.availability.missing_bits(),
            decoded.availability.missing_bits(),
            "Missing bits mismatch"
        );
    }

    #[test]
    fn legacy_v6_to_v8_rejects_ambiguous_empty_sections_while_v9_v10_stay_lossless() {
        let encode_legacy_entry = |magic: u32, payload: &[u8]| -> Vec<u8> {
            let entry = disk_cached_article_from_ingest_bytes(payload).expect("valid payload");
            let mut v10 = Vec::new();
            entry.encode(&mut v10).unwrap();
            let mut out = Vec::new();
            out.extend_from_slice(&magic.to_le_bytes());
            // status_code (2)
            out.extend_from_slice(&v10[4..6]);
            // availability_epoch (8) for V7/V8/V9
            if magic != DISK_ENTRY_MAGIC_V6 {
                out.extend_from_slice(&v10[6..14]);
            }
            // missing bits (8)
            out.extend_from_slice(&v10[14..22]);
            // negative_timestamps (8 * MAX_BACKENDS) for V8/V9
            let neg_end = 22 + 8 * crate::cache::MAX_BACKENDS;
            if magic == DISK_ENTRY_MAGIC_V8 || magic == DISK_ENTRY_MAGIC_V9 {
                out.extend_from_slice(&v10[22..neg_end]);
            }
            // timestamp (8) + tier (1)
            out.extend_from_slice(&v10[neg_end..neg_end + 9]);
            // payload kind (1)
            let kind_pos = DISK_ENTRY_FIXED_SIZE;
            out.push(v10[kind_pos]);
            // legacy article number (8)
            out.extend_from_slice(&0u64.to_le_bytes());
            // remaining section bytes
            out.extend_from_slice(&v10[kind_pos + 1..]);
            out
        };

        let ambiguous_payloads: &[&[u8]] = &[
            b"222 0 <empty-body@example.com>\r\n.\r\n",
            b"221 0 <empty-head@example.com>\r\n.\r\n",
            b"220 0 <empty-art@example.com>\r\n\r\n.\r\n",
            b"220 0 <empty-art-body@example.com>\r\nSubject: H\r\n\r\n.\r\n",
            b"220 0 <empty-art-head@example.com>\r\n\r\nBody\r\n.\r\n",
        ];

        for magic in [
            DISK_ENTRY_MAGIC_V6,
            DISK_ENTRY_MAGIC_V7,
            DISK_ENTRY_MAGIC_V8,
        ] {
            for payload in ambiguous_payloads {
                let encoded = encode_legacy_entry(magic, payload);
                assert!(
                    DiskCachedArticle::decode(&mut encoded.as_slice()).is_err(),
                    "legacy magic {magic:#x} must reject ambiguous empty section for {:?}",
                    String::from_utf8_lossy(payload)
                );
            }
        }

        // V9 and V10 must losslessly distinguish empty vs blank-line bodies and articles.
        let lossless_cases: &[(RequestKind, &str, &[u8])] = &[
            (
                RequestKind::Body,
                "<empty-body@example.com>",
                b"222 0 <empty-body@example.com>\r\n.\r\n",
            ),
            (
                RequestKind::Body,
                "<blank-body@example.com>",
                b"222 0 <blank-body@example.com>\r\n\r\n.\r\n",
            ),
            (
                RequestKind::Article,
                "<empty-art@example.com>",
                b"220 0 <empty-art@example.com>\r\n\r\n.\r\n",
            ),
            (
                RequestKind::Article,
                "<blank-art-body@example.com>",
                b"220 0 <blank-art-body@example.com>\r\nSubject: H\r\n\r\n\r\n.\r\n",
            ),
        ];
        for &(kind, msg_id, wire) in lossless_cases {
            let entry = disk_cached_article_from_ingest_bytes(wire).unwrap();
            let mut v10 = Vec::new();
            entry.encode(&mut v10).unwrap();
            let decoded_v10 = DiskCachedArticle::decode(&mut v10.as_slice()).unwrap();
            assert_eq!(
                render_response(&decoded_v10, kind, msg_id).as_deref(),
                Some(wire)
            );

            let v9 = encode_legacy_entry(DISK_ENTRY_MAGIC_V9, wire);
            let decoded_v9 = DiskCachedArticle::decode(&mut v9.as_slice()).unwrap();
            assert_eq!(
                render_response(&decoded_v9, kind, msg_id).as_deref(),
                Some(wire)
            );
        }
    }
}
