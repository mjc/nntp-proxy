//! yEnc validation utilities
//!
//! Validates yenc-encoded binary data structure and checksums.
//! Decodes wire dot stuffing and yEnc escapes in a single pass.

use super::ParseError;

/// Remove exactly one wire-level stuffed dot from a yEnc data line.
#[inline]
fn unstuff_wire_dot(input: &[u8]) -> &[u8] {
    if input.get(..2) == Some(b"..") {
        &input[1..]
    } else {
        input
    }
}

/// Decode a wire yEnc data line, removing one leading stuffed dot.
///
/// This is the lenient public decoder: a truncated escape or a raw control
/// byte is dropped instead of reported. Structured article decoding uses the
/// strict path so malformed payloads are rejected rather than silently
/// shortened.
#[inline]
#[must_use]
pub fn decode_yenc_line(input: &[u8]) -> Vec<u8> {
    let input = unstuff_wire_dot(input);
    let mut bytes = input.iter().copied();
    let mut output = Vec::with_capacity(input.len());
    while let Some(byte) = bytes.next() {
        let encoded = match byte {
            b'\r' | b'\n' | 0 => continue,
            b'=' => match bytes.next() {
                Some(escaped) => escaped.wrapping_sub(64),
                None => break,
            },
            byte => byte,
        };
        output.push(encoded.wrapping_sub(42));
    }
    output
}

/// Decode one wire yEnc data line, handing decoded chunks to `sink`.
///
/// The fixed stack chunk keeps this allocation-free for both the checksumming
/// validator and the `Vec` decoder.
#[inline]
fn decode_wire_line(line: &[u8], mut sink: impl FnMut(&[u8])) -> Result<usize, ParseError> {
    let input = unstuff_wire_dot(line);
    let mut bytes = input.iter().copied();
    let mut chunk = [0u8; 512];
    let mut chunk_len = 0usize;
    let mut total = 0usize;
    while let Some(byte) = bytes.next() {
        let encoded = match byte {
            b'\r' | b'\n' | 0 => {
                return Err(ParseError::InvalidYenc(
                    "Invalid raw byte in yEnc data line".to_string(),
                ));
            }
            b'=' => bytes
                .next()
                .filter(|escaped| !matches!(escaped, 0 | b'\r' | b'\n'))
                .ok_or_else(|| {
                    ParseError::InvalidYenc("Invalid or incomplete yEnc escape".to_string())
                })?
                .wrapping_sub(64),
            byte => byte,
        };
        chunk[chunk_len] = encoded.wrapping_sub(42);
        chunk_len += 1;
        if chunk_len == chunk.len() {
            sink(&chunk);
            total += chunk_len;
            chunk_len = 0;
        }
    }
    if chunk_len > 0 {
        sink(&chunk[..chunk_len]);
        total += chunk_len;
    }
    Ok(total)
}

/// yEnc header metadata extracted from =ybegin line
#[derive(Debug, Clone)]
struct YencHeader {
    /// Size of the complete file, not just this part.
    file_size: usize,
    /// One-based part number, present only for multipart bodies.
    part: Option<usize>,
}

impl YencHeader {
    /// Parse and validate the required `=ybegin` parameters.
    #[inline]
    fn parse(line: &[u8]) -> Result<Self, ParseError> {
        let file_size = find_param(line, "size")
            .and_then(parse_usize)
            .ok_or_else(|| {
                ParseError::InvalidYenc(
                    "Missing or invalid 'size' parameter in =ybegin".to_string(),
                )
            })?;

        if !matches!(find_param(line, "line").and_then(parse_usize), Some(width) if width > 0) {
            return Err(ParseError::InvalidYenc(
                "Missing or invalid 'line' parameter in =ybegin".to_string(),
            ));
        }

        match find_param(line, "name") {
            None => {
                return Err(ParseError::InvalidYenc(
                    "Missing 'name' parameter in =ybegin".to_string(),
                ));
            }
            Some([]) => {
                return Err(ParseError::InvalidYenc(
                    "Empty 'name' parameter in =ybegin".to_string(),
                ));
            }
            Some(_) => {}
        }

        let part = parse_optional_usize(line, "part")?;
        let total = parse_optional_usize(line, "total")?;
        // Older multipart encoders omit the recommended total count.
        if part == Some(0) || total.is_some_and(|count| part.is_none_or(|num| num > count)) {
            return Err(ParseError::InvalidYenc(
                "Invalid 'part'/'total' range in =ybegin".to_string(),
            ));
        }

        Ok(Self { file_size, part })
    }
}

/// Inclusive, one-based byte range within the complete file.
fn parse_part_size(line: &[u8], file_size: usize) -> Result<usize, ParseError> {
    let begin = find_param(line, "begin").and_then(parse_usize);
    let end = find_param(line, "end").and_then(parse_usize);
    match (begin, end) {
        (Some(begin), Some(end)) if begin > 0 && end >= begin && end <= file_size => {
            Ok(end - begin + 1)
        }
        _ => Err(ParseError::InvalidYenc(
            "Invalid =ypart byte range".to_string(),
        )),
    }
}

/// yEnc footer metadata extracted from =yend line
#[derive(Debug, Clone)]
struct YencFooter {
    size: usize,
    crc32: Option<u32>,
}

impl YencFooter {
    /// Parse and validate the `=yend` parameters against the header.
    #[inline]
    fn parse(line: &[u8], header: &YencHeader) -> Result<Self, ParseError> {
        let size = find_param(line, "size")
            .and_then(parse_usize)
            .ok_or_else(|| {
                ParseError::InvalidYenc("Missing or invalid 'size' parameter in =yend".to_string())
            })?;

        if parse_optional_usize(line, "part")? != header.part {
            return Err(ParseError::InvalidYenc(
                "Mismatched =ybegin and =yend part numbers".to_string(),
            ));
        }

        let crc_param = if header.part.is_some() {
            "pcrc32"
        } else {
            "crc32"
        };
        let crc32 = find_param(line, crc_param)
            .map(|value| {
                parse_crc(value).ok_or_else(|| {
                    ParseError::InvalidYenc(format!(
                        "Invalid {crc_param} value: {}",
                        String::from_utf8_lossy(value)
                    ))
                })
            })
            .transpose()?;

        Ok(Self { size, crc32 })
    }

    /// Validate CRC32 checksum if provided
    #[inline]
    fn validate_checksum(&self, checksum: &crc32fast::Hasher) -> Result<(), ParseError> {
        self.crc32
            .filter(|&expected| checksum.clone().finalize() != expected)
            .map_or(Ok(()), |expected| {
                Err(ParseError::InvalidYenc(format!(
                    "CRC mismatch: expected={:08x}, actual={:08x}",
                    expected,
                    checksum.clone().finalize()
                )))
            })
    }
}

/// yEnc line classification, shared by validation and decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YencLine<'a> {
    Begin(&'a [u8]),
    Part(&'a [u8]),
    End(&'a [u8]),
    Data(&'a [u8]),
}

impl<'a> YencLine<'a> {
    /// Classify a yenc line by its metadata keyword.
    ///
    /// A keyword must be the whole token or be followed by a separator, so a
    /// payload line such as `=ypartial` stays data.
    #[inline]
    fn classify(line: &'a [u8]) -> Self {
        if is_metadata_token(line, b"=ybegin") {
            Self::Begin(line)
        } else if is_metadata_token(line, b"=ypart") {
            Self::Part(line)
        } else if is_metadata_token(line, b"=yend") {
            Self::End(line)
        } else {
            Self::Data(line)
        }
    }
}

#[inline]
fn is_metadata_token(line: &[u8], token: &[u8]) -> bool {
    matches!(line.strip_prefix(token), Some([] | [b' ' | b'\t', ..]))
}

/// Zero-allocation line iterator over an in-memory yEnc body slice.
///
/// Yields each CRLF-terminated line without its terminator. Non-final lines and
/// bare LF endings are rejected; a final `=yend` footer with no CR or LF is
/// accepted because response capture strips the trailing CRLF as part of the
/// 5-byte NNTP terminator (`\r\n.\r\n`).
struct YencLines<'a> {
    rest: &'a [u8],
}

impl<'a> YencLines<'a> {
    #[inline]
    const fn new(body: &'a [u8]) -> Self {
        Self { rest: body }
    }
}

impl<'a> Iterator for YencLines<'a> {
    type Item = Result<YencLine<'a>, ParseError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let rest = self.rest;
        let end = memchr::memchr(b'\n', rest).map_or(rest.len(), |pos| pos + 1);
        let (line, remainder) = rest.split_at(end);
        self.rest = remainder;
        let content = match line {
            [.., b'\r', b'\n'] => &line[..line.len() - 2],
            _ if self.rest.is_empty() && !line.contains(&b'\n') && !line.contains(&b'\r') => {
                // `capture_payload_into` removes `\r\n.\r\n`, leaving the final
                // `=yend` footer without its trailing CRLF.
                match YencLine::classify(line) {
                    footer @ YencLine::End(_) => return Some(Ok(footer)),
                    _ => {
                        return Some(Err(ParseError::InvalidYenc(
                            "yEnc line must end with CRLF".to_string(),
                        )));
                    }
                }
            }
            _ => {
                return Some(Err(ParseError::InvalidYenc(
                    "yEnc line must end with CRLF".to_string(),
                )));
            }
        };
        Some(Ok(YencLine::classify(content)))
    }
}

/// Validate yenc structure in article body
///
/// Validates:
/// - `=ybegin` header line with required parameters (name, size)
/// - `=yend` footer line
/// - CRC32 checksums if provided (pcrc32 or crc32)
/// - Decoded size matches the part range (multipart) or file size (single part)
/// - Proper line encoding (validates actual yenc data)
///
/// Does NOT write to disk - validates in-memory only.
///
/// # Errors
/// Returns `ParseError` when the body is missing required yEnc structure, has
/// invalid footer/header metadata, or fails checksum/size validation.
pub fn validate_yenc_structure(body: &[u8]) -> Result<(), ParseError> {
    decode_body(body, |_| {})
}

/// Keep the validator and decoder on the same metadata and escape rules.
pub(super) fn decode_body(body: &[u8], mut emit: impl FnMut(&[u8])) -> Result<(), ParseError> {
    let mut lines = YencLines::new(body);

    // The body must open with `=ybegin`: scanning past leading lines would
    // accept a body that decoding (which treats line one as the header) does
    // not interpret the same way.
    let header = match lines.next() {
        Some(line) => match line? {
            YencLine::Begin(header) => YencHeader::parse(header)?,
            _ => {
                return Err(ParseError::InvalidYenc(
                    "yEnc body must start with =ybegin".to_string(),
                ));
            }
        },
        None => {
            return Err(ParseError::InvalidYenc(
                "Missing =ybegin header".to_string(),
            ));
        }
    };

    let mut expected_size = header.part.is_none().then_some(header.file_size);
    let mut checksum = crc32fast::Hasher::new();
    let mut decoded_size = 0usize;
    let mut footer = None;
    for line in lines {
        match line? {
            YencLine::Begin(_) => {
                return Err(ParseError::InvalidYenc(
                    "Unexpected =ybegin header".to_string(),
                ));
            }
            YencLine::Part(line) if header.part.is_some() && expected_size.is_none() => {
                expected_size = Some(parse_part_size(line, header.file_size)?);
            }
            YencLine::Part(_) => {
                return Err(ParseError::InvalidYenc(
                    "Unexpected =ypart header".to_string(),
                ));
            }
            YencLine::End(line) => {
                footer = Some(YencFooter::parse(line, &header)?);
                break;
            }
            YencLine::Data(line) => {
                if expected_size.is_none() {
                    return Err(ParseError::InvalidYenc("Missing =ypart header".to_string()));
                }
                decoded_size = decoded_size
                    .checked_add(decode_wire_line(line, |chunk| {
                        checksum.update(chunk);
                        emit(chunk);
                    })?)
                    .ok_or_else(|| ParseError::InvalidYenc("Decoded size overflow".to_string()))?;
            }
        }
    }
    let footer =
        footer.ok_or_else(|| ParseError::InvalidYenc("Missing =yend footer".to_string()))?;
    let expected_size = expected_size
        .ok_or_else(|| ParseError::InvalidYenc("Missing =ypart header".to_string()))?;
    if footer.size != expected_size || decoded_size != expected_size {
        return Err(ParseError::InvalidYenc(format!(
            "Size mismatch: expected={expected_size}, footer={}, decoded={decoded_size}",
            footer.size
        )));
    }
    footer.validate_checksum(&checksum)?;

    Ok(())
}

/// Find a parameter value in a yEnc metadata line.
///
/// Parameters are read left to right. `name` consumes the remainder of the
/// line, so words inside a file name such as `size=` or `part=` are never
/// mistaken for metadata.
#[inline]
fn find_param<'a>(line: &'a [u8], param: &str) -> Option<&'a [u8]> {
    for word in line.split(|&byte| byte == b' ' || byte == b'\t') {
        let Some(eq) = memchr::memchr(b'=', word) else {
            continue;
        };
        let key = &word[..eq];
        if key == param.as_bytes() {
            return Some(&word[eq + 1..]);
        }
        if key == b"name" {
            return None;
        }
    }
    None
}

/// Parse an unsigned decimal parameter without allocating.
#[inline]
fn parse_usize(value: &[u8]) -> Option<usize> {
    if value.is_empty() || !value.iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}

/// Parse a hexadecimal CRC32 parameter.
#[inline]
fn parse_crc(value: &[u8]) -> Option<u32> {
    u32::from_str_radix(std::str::from_utf8(value).ok()?, 16).ok()
}

/// Parse an optional numeric metadata parameter, rejecting non-numeric text.
#[inline]
fn parse_optional_usize(line: &[u8], param: &str) -> Result<Option<usize>, ParseError> {
    find_param(line, param)
        .map(|value| {
            parse_usize(value).ok_or_else(|| {
                ParseError::InvalidYenc(format!("Invalid '{param}' parameter in yEnc metadata"))
            })
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn encode_wire_yenc_line(data: &[u8]) -> Vec<u8> {
        let mut wire = Vec::new();
        for byte in data {
            let encoded = byte.wrapping_add(42);
            if [0, 10, 13, b'='].contains(&encoded) {
                wire.extend_from_slice(&[b'=', encoded.wrapping_add(64)]);
            } else {
                wire.push(encoded);
            }
        }
        if wire.first() == Some(&b'.') {
            wire.insert(0, b'.');
        }
        wire
    }

    fn encode_wire_yenc_payload(data: &[u8], line_width: usize) -> Vec<u8> {
        let mut body = Vec::new();
        for line in data.chunks(line_width) {
            body.extend(encode_wire_yenc_line(line));
            body.extend_from_slice(b"\r\n");
        }
        body
    }

    proptest! {
        #[test]
        fn prop_singlepart_yenc_checks_decoded_sizes_without_checksums(
            payload in prop_oneof![Just(Vec::new()), prop::collection::vec(any::<u8>(), 1..256)],
            line_width in 1usize..=64,
        ) {
            let encoded = encode_wire_yenc_payload(&payload, line_width);
            let size = payload.len();
            let mut valid = format!("=ybegin xsize={} xpart=9 line=128 size={size} name=property.bin\r\n", size + 1).into_bytes();
            valid.extend_from_slice(&encoded);
            valid.extend_from_slice(format!("=yend size={size}\r\n").as_bytes());
            prop_assert!(validate_yenc_structure(&valid).is_ok());
            let mut response = b"222 0 <property@example.com> body\r\n".to_vec();
            response.extend(valid);
            let article = super::super::Article::parse(&response, true).unwrap();
            let mut decoded = vec![0xff; payload.len() + 17];
            prop_assert!(article.decode_into(&mut decoded));
            prop_assert_eq!(&decoded, &payload);

            // Matching metadata must still fail when it disagrees with the payload.
            for (header_size, footer_size) in [(size + 1, size), (size, size + 1), (size + 1, size + 1)] {
                let mut body = format!("=ybegin line=128 size={header_size} name=property.bin\r\n").into_bytes();
                body.extend_from_slice(&encoded);
                body.extend_from_slice(format!("=yend size={footer_size}\r\n").as_bytes());
                prop_assert!(validate_yenc_structure(&body).is_err());
            }
        }

        #[test]
        fn prop_multipart_yenc_rejects_invalid_and_overflowing_ranges(
            payload in prop::collection::vec(any::<u8>(), 1..128),
            prefix_len in 1usize..64,
            suffix_len in 1usize..64,
        ) {
            let file_size = prefix_len + payload.len() + suffix_len;
            let begin = prefix_len + 1;
            let end = prefix_len + payload.len();
            let encoded = encode_wire_yenc_payload(&payload, 32);
            let part_lines = [
                format!("=ypart begin=0 end={end}\r\n"),
                format!("=ypart begin={} end={begin}\r\n", end + 1),
                format!("=ypart begin={begin} end={}\r\n", file_size + 1),
                format!("=ypart end={end}\r\n"),
                format!("=ypart begin={begin}\r\n"),
                format!("=ypart begin={}0 end={end}\r\n", usize::MAX),
                format!("=ypart begin={begin} end={}0\r\n", usize::MAX),
            ];
            for part_line in part_lines {
                let mut body = format!("=ybegin part=2 total=3 line=128 size={file_size} name=property.bin\r\n{part_line}").into_bytes();
                body.extend_from_slice(&encoded);
                body.extend_from_slice(format!("=yend size={} part=2\r\n", payload.len()).as_bytes());
                prop_assert!(validate_yenc_structure(&body).is_err());
            }
        }

        #[test]
        fn prop_multipart_yenc_requires_exactly_one_part_header_before_data(
            payload in prop::collection::vec(any::<u8>(), 1..128),
            prefix_len in 1usize..64,
        ) {
            let header = format!("=ybegin part=2 total=3 line=128 size={} name=property.bin\r\n", prefix_len + payload.len() + 1);
            let part = format!("=ypart begin={} end={}\r\n", prefix_len + 1, prefix_len + payload.len());
            let data = encode_wire_yenc_payload(&payload, 32);
            let footer = format!("=yend size={} part=2\r\n", payload.len());
            let valid = [header.as_bytes(), part.as_bytes(), &data, footer.as_bytes()].concat();
            prop_assert!(validate_yenc_structure(&valid).is_ok());
            for body in [
                [header.as_bytes(), &data, footer.as_bytes()].concat(),
                [header.as_bytes(), part.as_bytes(), part.as_bytes(), &data, footer.as_bytes()].concat(),
                [header.as_bytes(), &data, part.as_bytes(), footer.as_bytes()].concat(),
            ] {
                prop_assert!(validate_yenc_structure(&body).is_err());
            }
        }

        #[test]
        fn prop_yenc_checksum_parameters_are_scoped_to_part_kind(
            payload in prop::collection::vec(any::<u8>(), 1..256),
            line_width in 1usize..=64,
        ) {
            let data = encode_wire_yenc_payload(&payload, line_width);
            let size = payload.len();
            let crc = crc32fast::hash(&payload);
            let wrong = crc ^ 1;
            let single = format!("=ybegin line=128 size={size} name=property.bin\r\n");
            let multipart = format!("=ybegin part=1 total=2 line=128 size={} name=property.bin\r\n=ypart begin=1 end={size}\r\n", size + 1);
            for (header, valid_footer, invalid_footer) in [
                (single, format!("=yend size={size} pcrc32={wrong:08x} crc32={crc:08x}\r\n"), format!("=yend size={size} pcrc32={crc:08x} crc32={wrong:08x}\r\n")),
                (multipart, format!("=yend size={size} part=1 crc32={wrong:08x} pcrc32={crc:08x}\r\n"), format!("=yend size={size} part=1 crc32={crc:08x} pcrc32={wrong:08x}\r\n")),
            ] {
                let valid = [header.as_bytes(), &data, valid_footer.as_bytes()].concat();
                let invalid = [header.as_bytes(), &data, invalid_footer.as_bytes()].concat();
                prop_assert!(validate_yenc_structure(&valid).is_ok());
                prop_assert!(validate_yenc_structure(&invalid).is_err());
            }
        }

        #[test]
        fn prop_yenc_roundtrip_preserves_arbitrary_bytes(
            leading_dots in 0usize..5,
            payload in prop::collection::vec(any::<u8>(), 0..1024),
        ) {
            let mut plain = vec![4; leading_dots];
            plain.extend(payload);
            prop_assert_eq!(decode_yenc_line(&encode_wire_yenc_line(&plain)), plain);
        }

        #[test]
        fn prop_multipart_yenc_roundtrip_validates_part_checksum(
            payload in prop::collection::vec(any::<u8>(), 1..512),
            prefix_len in 0usize..1024,
            suffix_len in 0usize..1024,
        ) {
            let suffix_len = suffix_len.max(usize::from(prefix_len == 0));
            let part = if prefix_len == 0 { 1 } else { 2 };
            let total = part + usize::from(suffix_len != 0);
            let mut body = format!(
                "=ybegin part={part} total={total} line=128 size={} name=property.bin\r\n=ypart begin={} end={}\r\n",
                prefix_len + payload.len() + suffix_len,
                prefix_len + 1, prefix_len + payload.len(),
            ).into_bytes();
            // Escaping can double a line's length, so 64 decoded bytes fit line=128.
            for line in payload.chunks(64) {
                body.extend(encode_wire_yenc_line(line));
                body.extend_from_slice(b"\r\n");
            }
            let crc = crc32fast::hash(&payload);
            let footer = format!("=yend size={} part={part} pcrc32={crc:08x}\r\n", payload.len());
            let mut valid = body.clone();
            valid.extend_from_slice(footer.as_bytes());
            prop_assert!(validate_yenc_structure(&valid).is_ok());
            let mut response = b"222 0 <property@example.com> body\r\n".to_vec();
            response.extend(valid);
            let article = super::super::Article::parse(&response, true).unwrap();
            let decoded = article.decode().unwrap();
            prop_assert_eq!(&decoded, &payload);

            let wrong_crc = crc ^ 1;
            body.extend_from_slice(format!("=yend size={} part={part} pcrc32={wrong_crc:08x}\r\n", payload.len()).as_bytes());
            prop_assert!(validate_yenc_structure(&body).is_err());
        }

        // Guards yEnc 1.3 & validator/decoder equivalence bugs:
        // - extract_param parsed tokens inside `name=` (so `name=a part=2` became multipart)
        // - `=yend` never verified `part=` matched `=ybegin` `part=` (and `total=` is optional)
        // - dangling `=`, raw `\0`/`\r`/`\n`, and `=\0`/`=\r` were silently stripped
        // - malformed leading `=ybegin` was skipped by validator while decode_into only skipped line 1
        #[test]
        fn prop_yenc_adversarial_metadata_and_validator_decoder_equivalence(
            payload in prop::collection::vec(any::<u8>(), 1..128),
            name in "[a-zA-Z0-9._-]{1,8}( (part=2|size=999|total=3|[a-z]{1,4})){0,3}",
            include_total in any::<bool>(),
            is_multipart in any::<bool>(),
            fault in 0u8..10,
        ) {
            let size = payload.len();
            let part_attr = if is_multipart {
                if include_total { "part=2 total=3 " } else { "part=2 " }
            } else {
                ""
            };
            let file_size = if is_multipart { size + 2 } else { size };
            let header = format!("=ybegin {part_attr}line=128 size={file_size} name={name}\r\n");
            let ypart = if is_multipart {
                format!("=ypart begin=2 end={}\r\n", size + 1)
            } else {
                String::new()
            };
            let data = encode_wire_yenc_payload(&payload, 32);
            let footer_part = if is_multipart { " part=2" } else { "" };
            let footer = format!("=yend size={size}{footer_part}\r\n");

            let (body, expect_valid) = match fault {
                0 => ([header.as_bytes(), ypart.as_bytes(), &data, footer.as_bytes()].concat(), true),
                1 => (
                    [b"=ybegin size=1 name=bad\r\n".as_slice(), header.as_bytes(), ypart.as_bytes(), &data, footer.as_bytes()].concat(),
                    false,
                ),
                2 => (
                    [b"garbage\r\n".as_slice(), header.as_bytes(), ypart.as_bytes(), &data, footer.as_bytes()].concat(),
                    false,
                ),
                3 if is_multipart => (
                    [header.as_bytes(), ypart.as_bytes(), &data, format!("=yend size={size} part=99\r\n").as_bytes()].concat(),
                    false,
                ),
                3 => ([header.as_bytes(), ypart.as_bytes(), &data, footer.as_bytes()].concat(), true),
                4 if is_multipart => (
                    [header.as_bytes(), ypart.as_bytes(), &data, format!("=yend size={size}\r\n").as_bytes()].concat(),
                    false,
                ),
                4 => ([header.as_bytes(), ypart.as_bytes(), &data, footer.as_bytes()].concat(), true),
                5 => ([header.as_bytes(), ypart.as_bytes(), &data, b"=\r\n", footer.as_bytes()].concat(), false),
                6 => ([header.as_bytes(), ypart.as_bytes(), &data, b"=\0\r\n", footer.as_bytes()].concat(), false),
                7 => ([header.as_bytes(), ypart.as_bytes(), &data, b"=\r\r\n", footer.as_bytes()].concat(), false),
                8 => ([header.as_bytes(), ypart.as_bytes(), &data, b"a\0b\r\n", footer.as_bytes()].concat(), false),
                _ => ([header.as_bytes(), ypart.as_bytes(), &data, b"a\rb\r\n", footer.as_bytes()].concat(), false),
            };

            let valid = validate_yenc_structure(&body).is_ok();
            prop_assert_eq!(valid, expect_valid, "fault={} body={:?}", fault, body);

            let mut response = b"222 0 <adv@example.com> body\r\n".to_vec();
            response.extend_from_slice(&body);
            let article = super::super::Article::parse(&response, false).unwrap();
            let mut decoded = Vec::new();
            let decoded_ok = article.decode_into(&mut decoded);
            prop_assert_eq!(decoded_ok, valid, "validator/decoder mismatch for fault={}", fault);
            if expect_valid {
                prop_assert_eq!(&decoded, &payload);
            } else {
                prop_assert!(decoded.is_empty());
            }
        }
    }

    #[test]
    fn part_metadata_requires_a_multipart_header_and_one_range() {
        for header in [
            "=ybegin line=128 size=1 name=f.bin\r\n",
            "=ybegin part=1 total=2 line=128 size=3 name=f.bin\r\n=ypart begin=1 end=2\r\n",
        ] {
            let data = format!("{header}=ypart begin=1 end=1\r\n*\r\n=yend size=1\r\n");
            assert!(
                matches!(validate_yenc_structure(data.as_bytes()), Err(ParseError::InvalidYenc(reason)) if reason.contains("Unexpected =ypart"))
            );
        }
    }

    #[test]
    fn decoded_lines_flush_exact_chunks_and_remainders_without_loss() {
        for size in [511, 512, 513, 1024, 1025] {
            let mut plain = vec![4];
            plain.extend(
                [0, 214, 224, 227, 19, 255]
                    .into_iter()
                    .cycle()
                    .take(size - 1),
            );
            let line = encode_wire_yenc_line(&plain);
            let mut decoded = Vec::new();
            let count = decode_wire_line(&line, |chunk| decoded.extend_from_slice(chunk)).unwrap();
            assert_eq!(count, size);
            assert_eq!(decoded, plain);
        }
    }

    #[test]
    fn invalid_yenc_sizes_cannot_be_repaired_by_filename_tokens() {
        for size in ["", "+1", "-1", "1x", "18446744073709551616"] {
            let data =
                format!("=ybegin line=128 size={size} name=x size=1\r\n*\r\n=yend size=1\r\n");
            assert!(validate_yenc_structure(data.as_bytes()).is_err());
        }
        assert_eq!(
            find_param(b"line=128  size=1 name=x part=2", "size"),
            Some(b"1".as_slice())
        );
    }

    #[test]
    fn multipart_yenc_validates_part_sizes_and_checksums() {
        let crc = crc32fast::hash(b"ABCDEF");
        for (part, begin, end) in [(1, 1, 6), (2, 7, 12), (3, 13, 18)] {
            let body = format!(
                "=ybegin part={part} total=3 line=128 size=18 name=sample.bin\r\n=ypart begin={begin} end={end}\r\nklmnop\r\n=yend size=6 part={part} pcrc32={crc:08x} crc32=00000000\r\n"
            );
            validate_yenc_structure(body.as_bytes())
                .expect("part size differs from whole file size");
        }
    }

    #[test]
    fn yenc_rejects_payload_size_mismatches_without_checksums() {
        for body in [
            "=ybegin size=12 name=file\r\nklmnop\r\n=yend size=12\r\n",
            "=ybegin part=1 size=12 name=file\r\n=ypart begin=1 end=12\r\nklmnop\r\n=yend size=12\r\n",
            "=ybegin part=1 size=12 name=file\r\n=ypart begin=1 end=6\r\nklmnop\r\n=yend size=5\r\n",
            "=ybegin part=1 size=12 name=file\r\n=ypart begin=0 end=5\r\nklmnop\r\n=yend size=6\r\n",
            "=ybegin part=1 size=12 name=file\r\n=ypart begin=8 end=13\r\nklmnop\r\n=yend size=6\r\n",
            "=ybegin part=1 size=6 name=file\r\nklmnop\r\n=yend size=6\r\n",
        ] {
            assert!(
                validate_yenc_structure(body.as_bytes()).is_err(),
                "accepted {body:?}"
            );
        }
    }

    #[test]
    fn test_valid_yenc() {
        let data = b"=ybegin line=128 size=12 name=test.txt\r\nr\x8f\x96\x96\x99VJ\xa3o\x98\x8dK\r\n=yend size=12 crc32=0337ab3d\r\n";

        let result = validate_yenc_structure(data);
        assert!(result.is_ok());
    }

    #[test]
    fn decode_yenc_line_removes_one_wire_stuffed_leading_dot() {
        let once_stuffed = decode_yenc_line(b"..encoded");
        let twice_stuffed = decode_yenc_line(b"...encoded");

        assert_eq!(
            once_stuffed,
            [
                vec![4],
                b"encoded".iter().map(|b| b.wrapping_sub(42)).collect()
            ]
            .concat()
        );
        assert_eq!(
            twice_stuffed,
            [
                vec![4, 4],
                b"encoded".iter().map(|b| b.wrapping_sub(42)).collect()
            ]
            .concat()
        );
    }

    #[test]
    fn stuffed_leading_dots_contribute_to_the_yenc_checksum_once() {
        let mut actual = crc32fast::Hasher::new();
        decode_wire_line(b"..", |chunk| actual.update(chunk)).unwrap();

        let mut expected = crc32fast::Hasher::new();
        expected.update(&[4]);
        assert_eq!(actual.finalize(), expected.finalize());

        let mut two_bytes = crc32fast::Hasher::new();
        decode_wire_line(b"...", |chunk| two_bytes.update(chunk)).unwrap();
        let mut expected_two_bytes = crc32fast::Hasher::new();
        expected_two_bytes.update(&[4, 4]);
        assert_eq!(two_bytes.finalize(), expected_two_bytes.finalize());
    }

    #[test]
    fn validate_yenc_preserves_two_and_three_wire_leading_dots() {
        for wire_line in [b"..".as_slice(), b"...".as_slice()] {
            let decoded = decode_yenc_line(wire_line);
            let mut checksum = crc32fast::Hasher::new();
            checksum.update(&decoded);
            let crc = checksum.finalize();
            let body = format!(
                "=ybegin line=128 size={} name=dots.bin\r\n{}\r\n=yend size={} crc32={crc:08x}\r\n",
                decoded.len(),
                String::from_utf8_lossy(wire_line),
                decoded.len(),
            );

            validate_yenc_structure(body.as_bytes())
                .expect("wire dot stuffing must be removed exactly once");
        }
    }

    #[test]
    fn test_missing_yend() {
        let data = b"=ybegin part=1 size=1000 name=test.bin\r\n\
                     <data>\r\n";

        assert!(matches!(
            validate_yenc_structure(data),
            Err(ParseError::InvalidYenc(_))
        ));
    }

    #[test]
    fn test_missing_ybegin() {
        let data = b"<data>\r\n\
                     =yend size=1000\r\n";

        assert!(matches!(
            validate_yenc_structure(data),
            Err(ParseError::InvalidYenc(_))
        ));
    }

    #[test]
    fn test_invalid_crc() {
        // Valid structure but wrong CRC
        let data = b"=ybegin line=128 size=11 name=test.txt\r\n\
                     *+,-./01234\r\n\
                     =yend size=11 crc32=00000000\r\n";

        // Should fail due to CRC mismatch
        assert!(matches!(
            validate_yenc_structure(data),
            Err(ParseError::InvalidYenc(_))
        ));
    }

    #[test]
    fn yenc_rejects_malformed_crc_parameters() {
        let single_part =
            b"=ybegin line=128 size=6 name=sample.bin\r\nklmnop\r\n=yend size=6 crc32=ZZZZ\r\n";
        assert!(matches!(
            validate_yenc_structure(single_part),
            Err(ParseError::InvalidYenc(_))
        ));

        let multipart = b"=ybegin part=1 total=2 line=128 size=12 name=sample.bin\r\n=ypart begin=1 end=6\r\nklmnop\r\n=yend size=6 part=1 pcrc32=ZZZZ\r\n";
        assert!(matches!(
            validate_yenc_structure(multipart),
            Err(ParseError::InvalidYenc(_))
        ));

        let without_crc = b"=ybegin line=128 size=6 name=sample.bin\r\nklmnop\r\n=yend size=6\r\n";
        assert!(validate_yenc_structure(without_crc).is_ok());
    }

    #[test]
    fn yenc_rejects_bare_lf_line_endings() {
        for data in [
            b"=ybegin line=128 size=6 name=sample.bin\nklmnop\r\n=yend size=6\r\n".as_slice(),
            b"=ybegin line=128 size=6 name=sample.bin\r\nklmnop\n=yend size=6\r\n".as_slice(),
            b"=ybegin line=128 size=6 name=sample.bin\r\nklmnop\r\n=yend size=6\n".as_slice(),
            b"=ybegin line=128 size=6 name=sample.bin\r\nklmnop\r\n=yend size=6\r".as_slice(),
            b"=ybegin line=128 size=6 name=sample.bin\r\nklmnop".as_slice(),
        ] {
            assert!(matches!(
                validate_yenc_structure(data),
                Err(ParseError::InvalidYenc(_))
            ));
        }

        // Captured responses strip `\r\n.\r\n`, leaving the final `=yend` line without CRLF.
        let captured = b"=ybegin line=128 size=6 name=sample.bin\r\nklmnop\r\n=yend size=6";
        assert!(validate_yenc_structure(captured).is_ok());
    }

    #[test]
    fn yenc_rejects_missing_or_invalid_header_parameters() {
        for header in [
            "=ybegin size=6 name=file.bin\r\n",
            "=ybegin line=128 name=file.bin\r\n",
            "=ybegin line=128 size=6\r\n",
            "=ybegin line=0 size=6 name=file.bin\r\n",
            "=ybegin line=abc size=6 name=file.bin\r\n",
            "=ybegin line=128 size=6 name=\r\n",
            "=ybegin total=2 line=128 size=6 name=file.bin\r\n",
            "=ybegin part=0 total=2 line=128 size=6 name=file.bin\r\n",
            "=ybegin part=3 total=2 line=128 size=6 name=file.bin\r\n",
            "=ybegin part=x total=2 line=128 size=6 name=file.bin\r\n",
        ] {
            let body = format!("{header}=ypart begin=1 end=6\r\nklmnop\r\n=yend size=6 part=1\r\n");
            assert!(
                validate_yenc_structure(body.as_bytes()).is_err(),
                "accepted {header:?}"
            );
        }
    }
}
