//! RFC 5322 compliant header parsing with zero-copy slicing

use super::error::ParseError;
use std::borrow::Cow;

/// Validated NNTP article headers (zero-copy)
///
/// Per [RFC 5322](https://datatracker.ietf.org/doc/html/rfc5322):
/// - Each header line: `name: value CRLF`
/// - Header names: no spaces, ASCII printable except colon
/// - Folded headers: continuation lines start with space/tab
/// - Headers end with blank line (CRLF CRLF)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Headers<'a> {
    raw: &'a [u8],
    transformation: super::HeaderTransformation,
}

impl<'a> Headers<'a> {
    pub(crate) fn from_validated(
        data: &'a [u8],
        transformation: super::HeaderTransformation,
    ) -> Self {
        Self::from_transformation(data, transformation)
    }

    pub(crate) fn validate(data: &[u8]) -> Result<super::HeaderTransformation, ParseError> {
        let transformation = Self::validate_headers(data)?;
        Ok(if transformation {
            super::HeaderTransformation::Unfold
        } else {
            super::HeaderTransformation::None
        })
    }

    fn from_transformation(data: &'a [u8], transformation: super::HeaderTransformation) -> Self {
        Self {
            raw: data,
            transformation,
        }
    }

    /// Parse and validate header block
    ///
    /// # Arguments
    /// * `data` - Raw header bytes (should NOT include the trailing blank line)
    ///
    /// # Returns
    /// Validated Headers or `ParseError`
    ///
    /// # Errors
    /// Returns `ParseError` when any header line violates RFC 5322 formatting rules.
    pub fn parse(data: &'a [u8]) -> Result<Self, ParseError> {
        let transformation = Self::validate(data)?;
        Ok(Self::from_transformation(data, transformation))
    }

    /// Validate header format per RFC 5322
    fn validate_headers(data: &[u8]) -> Result<bool, ParseError> {
        let mut pos = 0;
        let len = data.len();
        let mut folded = false;

        while pos < len {
            // Find end of line
            let line_end = Self::find_line_end(data, pos)?;
            let line = &data[pos..line_end];

            // Reject empty lines (a blank line terminates headers, not a header field)
            if line.is_empty() {
                return Err(ParseError::InvalidHeader(
                    "Empty line in header block".to_string(),
                ));
            }

            // Check for folded header (starts with space/tab)
            if line[0] == b' ' || line[0] == b'\t' {
                // Continuation line - valid only if not first line.
                // RFC 3977 §3.6 permits transferring articles with
                // whitespace-only folded continuation lines.
                if pos == 0 {
                    return Err(ParseError::InvalidHeader(
                        "Header cannot start with folding whitespace".to_string(),
                    ));
                }
                folded = true;
                pos = line_end + 2;
                continue;
            }

            // Find colon separator
            let colon_pos = crate::protocol::byte_scan::find_byte(b':', line).ok_or_else(|| {
                ParseError::InvalidHeader(format!(
                    "Header missing colon: {}",
                    String::from_utf8_lossy(line)
                ))
            })?;

            // Validate header name
            let name = &line[..colon_pos];
            if name.is_empty() {
                return Err(ParseError::InvalidHeader("Empty header name".to_string()));
            }

            // Header name must not contain spaces or invalid characters
            for &byte in name {
                if byte == b' ' || byte == b'\t' || !(33..=126).contains(&byte) {
                    return Err(ParseError::InvalidHeader(format!(
                        "Invalid character in header name: {}",
                        String::from_utf8_lossy(name)
                    )));
                }
            }

            pos = line_end + 2; // Move past CRLF
        }

        Ok(folded)
    }

    /// Find end of line (position of \r in \r\n)
    fn find_line_end(data: &[u8], start: usize) -> Result<usize, ParseError> {
        for i in start..data.len() {
            if data[i] == b'\n' {
                // Check if preceded by \r
                if i > 0 && data[i - 1] == b'\r' {
                    return Ok(i - 1); // Return position of \r
                }
                return Err(ParseError::InvalidHeader(
                    "LF not preceded by CR".to_string(),
                ));
            }
            if data[i] == b'\r' {
                // Check for \n following \r
                if i + 1 < data.len() && data[i + 1] == b'\n' {
                    return Ok(i);
                }
                return Err(ParseError::InvalidHeader(
                    "CR not followed by LF".to_string(),
                ));
            }
        }

        // No line ending found - return end of buffer (last line)
        Ok(data.len())
    }

    /// Get header value by name (case-insensitive, zero-copy).
    ///
    /// For folded headers, the returned slice spans all continuation lines in
    /// wire form (preserving embedded CRLF + folding whitespace). Use
    /// [`Headers::get_unfolded`] to obtain the RFC 5322 unfolded value.
    ///
    /// # Arguments
    /// * `name` - Header name (case-insensitive)
    ///
    /// # Returns
    /// Header value slice (with leading whitespace after `:` skipped) or `None`.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&'a [u8]> {
        let lookup = name.as_bytes();
        self.iter()
            .find(|(header_name, _)| header_name.eq_ignore_ascii_case(lookup))
            .map(|(_, value)| value)
    }

    /// Get header value by name with RFC 5322 continuation folding removed.
    ///
    /// Borrows directly from the raw header bytes when the value has no
    /// continuation lines, and allocates only when unfolding.
    #[must_use]
    pub fn get_unfolded(&self, name: &str) -> Option<Cow<'a, [u8]>> {
        let value = self.get(name)?;
        Some(unfold_header_value(value, self.transformation))
    }

    /// Iterate over all headers (zero-copy).
    ///
    /// Folded header values span all continuation lines in wire form.
    #[must_use]
    pub const fn iter(&self) -> HeaderIter<'a> {
        HeaderIter {
            data: self.raw,
            pos: 0,
        }
    }

    /// Iterate over all headers with RFC 5322 continuation folding removed.
    pub fn iter_unfolded(&self) -> impl Iterator<Item = (&'a [u8], Cow<'a, [u8]>)> {
        let transformation = self.transformation;
        self.iter()
            .map(move |(name, value)| (name, unfold_header_value(value, transformation)))
    }

    /// Get raw header bytes
    #[must_use]
    pub const fn as_bytes(&self) -> &'a [u8] {
        self.raw
    }

    /// Materialize RFC 5322 unfolding for the logical header block.
    ///
    /// Validated article views retain the wire bytes and transformation
    /// requirement without allocating. The allocation for folded headers is
    /// deferred until a caller explicitly asks for the unfolded block.
    #[must_use]
    pub fn unfolded_bytes(&self) -> Cow<'a, [u8]> {
        match self.transformation {
            super::HeaderTransformation::None => Cow::Borrowed(self.raw),
            super::HeaderTransformation::Unfold => unfold_continuations(self.raw),
        }
    }
}

fn unfold_header_value(value: &[u8], transformation: super::HeaderTransformation) -> Cow<'_, [u8]> {
    match transformation {
        super::HeaderTransformation::None => Cow::Borrowed(value),
        super::HeaderTransformation::Unfold => trim_leading_wsp(unfold_continuations(value)),
    }
}

fn trim_leading_wsp(value: Cow<'_, [u8]>) -> Cow<'_, [u8]> {
    let leading = value
        .iter()
        .take_while(|&&byte| byte == b' ' || byte == b'\t')
        .count();
    if leading == 0 {
        return value;
    }
    match value {
        Cow::Borrowed(bytes) => Cow::Borrowed(&bytes[leading..]),
        Cow::Owned(mut bytes) => {
            bytes.drain(..leading);
            Cow::Owned(bytes)
        }
    }
}

fn unfold_continuations(data: &[u8]) -> Cow<'_, [u8]> {
    let mut unfolded: Option<Vec<u8>> = None;
    let mut pos = 0;
    while pos < data.len() {
        if pos + 2 < data.len()
            && data[pos] == b'\r'
            && data[pos + 1] == b'\n'
            && matches!(data[pos + 2], b' ' | b'\t')
        {
            // RFC 5322 unfolding removes only CRLF; preserve the WSP that
            // begins the continuation line.
            unfolded.get_or_insert_with(|| {
                let mut buf = Vec::with_capacity(data.len());
                buf.extend_from_slice(&data[..pos]);
                buf
            });
            pos += 2;
        } else {
            if let Some(buf) = &mut unfolded {
                buf.push(data[pos]);
            }
            pos += 1;
        }
    }
    match unfolded {
        Some(buf) => Cow::Owned(buf),
        None => Cow::Borrowed(data),
    }
}

impl<'a> IntoIterator for &Headers<'a> {
    type Item = (&'a [u8], &'a [u8]);
    type IntoIter = HeaderIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Iterator over headers
pub struct HeaderIter<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Iterator for HeaderIter<'a> {
    type Item = (&'a [u8], &'a [u8]); // (name, value)

    fn next(&mut self) -> Option<Self::Item> {
        let len = self.data.len();
        while self.pos < len {
            // Find line end
            let line_end = Headers::find_line_end(self.data, self.pos).ok()?;
            let line = &self.data[self.pos..line_end];

            if line.is_empty() {
                self.pos = if line_end < len { line_end + 2 } else { len };
                continue;
            }

            // Skip stray folded lines (normally consumed by the owning header)
            if line[0] == b' ' || line[0] == b'\t' {
                self.pos = if line_end < len { line_end + 2 } else { len };
                continue;
            }

            // Find colon
            let colon_pos = crate::protocol::byte_scan::find_byte(b':', line)?;
            let name = &line[..colon_pos];
            let mut value_start = self.pos + colon_pos + 1;

            // Skip leading whitespace on the first line of the value
            while value_start < line_end
                && (self.data[value_start] == b' ' || self.data[value_start] == b'\t')
            {
                value_start += 1;
            }

            // Extend the value slice across all immediately following continuation lines.
            let mut field_end = line_end;
            let mut next_pos = if line_end < len { line_end + 2 } else { len };
            while next_pos < len && matches!(self.data[next_pos], b' ' | b'\t') {
                let cont_end = Headers::find_line_end(self.data, next_pos).ok()?;
                field_end = cont_end;
                next_pos = if cont_end < len { cont_end + 2 } else { len };
            }

            let value = &self.data[value_start..field_end];

            self.pos = next_pos;
            return Some((name, value));
        }

        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_headers() {
        let data = b"Subject: Test\r\nFrom: test@example.com\r\n";
        let headers = Headers::parse(data).unwrap();
        assert_eq!(headers.get("Subject"), Some(&b"Test"[..]));
        assert_eq!(headers.get("From"), Some(&b"test@example.com"[..]));
    }

    #[test]
    fn test_case_insensitive() {
        let data = b"Subject: Test\r\n";
        let headers = Headers::parse(data).unwrap();
        assert_eq!(headers.get("subject"), headers.get("Subject"));
        assert_eq!(headers.get("SUBJECT"), headers.get("Subject"));
    }

    #[test]
    fn header_lookup_and_iteration_reach_fields_after_folds() {
        let data =
            b"Subject: hello\r\n continued\r\n\tmore\r\nX-Empty: \t\r\nFrom:\tuser@example.com";
        let headers = Headers::parse(data).unwrap();
        assert_eq!(
            headers.get("subject"),
            Some(b"hello\r\n continued\r\n\tmore".as_slice())
        );
        assert_eq!(
            headers.get_unfolded("subject").as_deref(),
            Some(b"hello continued\tmore".as_slice())
        );
        assert_eq!(headers.get("x-empty"), Some(b"".as_slice()));
        assert_eq!(headers.get("from"), Some(b"user@example.com".as_slice()));
        assert!(matches!(
            headers.get_unfolded("from"),
            Some(Cow::Borrowed(b"user@example.com"))
        ));
        assert!(headers.get("continued").is_none());
        let fields = headers.iter().collect::<Vec<_>>();
        assert_eq!(fields.len(), 3);
        assert_eq!(
            fields[0],
            (
                b"Subject".as_slice(),
                b"hello\r\n continued\r\n\tmore".as_slice()
            )
        );
        assert_eq!(fields[1], (b"X-Empty".as_slice(), b"".as_slice()));
        assert_eq!(
            fields[2],
            (b"From".as_slice(), b"user@example.com".as_slice())
        );
        for invalid in [b' ', b'\t', 0, 31, 127, 255] {
            assert!(Headers::parse(&[b'X', invalid, b':', b' ', b'v']).is_err());
        }
    }

    #[test]
    fn test_missing_colon() {
        let data = b"Invalid Header\r\n";
        assert!(matches!(
            Headers::parse(data),
            Err(ParseError::InvalidHeader(_))
        ));
    }

    #[test]
    fn test_empty_name() {
        let data = b": Value\r\n";
        assert!(matches!(
            Headers::parse(data),
            Err(ParseError::InvalidHeader(_))
        ));
    }

    #[test]
    fn test_iteration() {
        let data = b"Subject: Test\r\nFrom: user@example.com\r\n";
        let headers = Headers::parse(data).unwrap();

        let items: Vec<_> = headers.iter().collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].0, b"Subject");
        assert_eq!(items[0].1, b"Test");
    }

    #[test]
    fn raw_and_unfolded_header_bytes_have_distinct_contracts() {
        let raw = b"Subject: first\r\n \t second\r\n";
        let headers = Headers::parse(raw).unwrap();
        let copied = headers;

        assert_eq!(headers.as_bytes(), raw);
        assert_eq!(copied.as_bytes(), raw);
        assert_eq!(
            headers.unfolded_bytes().as_ref(),
            b"Subject: first \t second\r\n"
        );
    }

    #[test]
    fn plain_unfolded_headers_borrow_the_wire_bytes() {
        let raw = b"Subject: first\r\n";
        let headers = Headers::parse(raw).unwrap();

        assert!(matches!(headers.unfolded_bytes(), Cow::Borrowed(bytes) if bytes == raw));
    }

    #[test]
    fn headers_reject_empty_line_in_header_block() {
        for raw in [
            b"Subject: Test\r\n\r\nFrom: user@example.com\r\n".as_slice(),
            b"\r\n".as_slice(),
        ] {
            assert!(matches!(
                Headers::parse(raw),
                Err(ParseError::InvalidHeader(_))
            ));
        }
    }

    #[test]
    fn headers_reject_bare_trailing_cr() {
        assert!(matches!(
            Headers::parse(b"Subject: Test\r"),
            Err(ParseError::InvalidHeader(_))
        ));
    }

    #[test]
    fn headers_accept_whitespace_only_folded_continuations() {
        let mid_space = b"Subject: first\r\n \r\n second\r\nFrom: a@example.com\r\n";
        let headers = Headers::parse(mid_space).expect("RFC 3977 permits whitespace-only folds");
        assert_eq!(headers.as_bytes(), mid_space);
        assert_eq!(
            headers.unfolded_bytes().as_ref(),
            b"Subject: first  second\r\nFrom: a@example.com\r\n"
        );
        assert_eq!(headers.get("From"), Some(&b"a@example.com"[..]));

        let trailing_tab = b"Subject: first\r\n\t\r\n";
        let headers = Headers::parse(trailing_tab).expect("tab-only continuation is valid");
        assert_eq!(headers.unfolded_bytes().as_ref(), b"Subject: first\t\r\n");

        // Leading folding whitespace on the very first line remains invalid.
        assert!(matches!(
            Headers::parse(b" \r\nSubject: first\r\n"),
            Err(ParseError::InvalidHeader(_))
        ));
    }

    #[test]
    fn folded_header_get_and_iter_expose_continuation_content() {
        let data = b"Subject: first\r\n second\r\n\tthird\r\nFrom: user@example.com\r\n";
        let headers = Headers::parse(data).unwrap();
        assert_eq!(headers.as_bytes(), data);
        assert_eq!(
            headers.unfolded_bytes().as_ref(),
            b"Subject: first second\tthird\r\nFrom: user@example.com\r\n"
        );
        assert_eq!(
            headers.get("Subject"),
            Some(&b"first\r\n second\r\n\tthird"[..])
        );
        assert_eq!(
            headers.get_unfolded("Subject").as_deref(),
            Some(&b"first second\tthird"[..])
        );
        let items: Vec<_> = headers.iter().collect();
        assert_eq!(
            items,
            vec![
                (
                    b"Subject".as_slice(),
                    b"first\r\n second\r\n\tthird".as_slice()
                ),
                (b"From".as_slice(), b"user@example.com".as_slice()),
            ]
        );
        let unfolded_items: Vec<_> = headers.iter_unfolded().collect();
        assert_eq!(
            unfolded_items,
            vec![
                (
                    b"Subject".as_slice(),
                    Cow::Owned(b"first second\tthird".to_vec())
                ),
                (
                    b"From".as_slice(),
                    Cow::Borrowed(b"user@example.com".as_slice())
                ),
            ]
        );

        let empty_first_line = b"Subject:\r\n continued\r\n";
        let headers = Headers::parse(empty_first_line).unwrap();
        assert_eq!(headers.get("Subject"), Some(&b"\r\n continued"[..]));
        assert_eq!(
            headers.get_unfolded("Subject").as_deref(),
            Some(&b"continued"[..])
        );
    }

    proptest::proptest! {
        // Guards RFC 3977 §3.6: folded continuation lines (including
        // whitespace-only continuations) are accepted and unfold cleanly while
        // `get`/`iter` expose the full continuation span.
        #[test]
        fn prop_headers_folded_continuations_unfold_and_expose_continuations(
            folds in proptest::collection::vec(
                (
                    "[ \t]{1,4}",
                    proptest::prop_oneof![
                        proptest::strategy::Just(String::new()),
                        "[a-zA-Z0-9]{1,8}",
                    ],
                ),
                1..=3,
            ),
        ) {
            let mut raw = b"Subject: Test".to_vec();
            let mut expected_raw_value = b"Test".to_vec();
            let mut expected_unfolded = b"Subject: Test".to_vec();
            let mut expected_unfolded_value = b"Test".to_vec();
            for (ws, content) in &folds {
                raw.extend_from_slice(b"\r\n");
                raw.extend_from_slice(ws.as_bytes());
                raw.extend_from_slice(content.as_bytes());
                expected_raw_value.extend_from_slice(b"\r\n");
                expected_raw_value.extend_from_slice(ws.as_bytes());
                expected_raw_value.extend_from_slice(content.as_bytes());
                expected_unfolded.extend_from_slice(ws.as_bytes());
                expected_unfolded.extend_from_slice(content.as_bytes());
                expected_unfolded_value.extend_from_slice(ws.as_bytes());
                expected_unfolded_value.extend_from_slice(content.as_bytes());
            }
            raw.extend_from_slice(b"\r\n");
            expected_unfolded.extend_from_slice(b"\r\n");

            let headers = Headers::parse(&raw).expect("valid folded header");
            let unfolded = headers.unfolded_bytes();
            proptest::prop_assert_eq!(unfolded.as_ref(), expected_unfolded.as_slice());
            proptest::prop_assert_eq!(headers.get("Subject"), Some(expected_raw_value.as_slice()));
            let unfolded_value = headers.get_unfolded("Subject");
            proptest::prop_assert_eq!(
                unfolded_value.as_deref(),
                Some(expected_unfolded_value.as_slice())
            );
            let fields: Vec<_> = headers.iter().collect();
            proptest::prop_assert_eq!(
                fields,
                vec![(b"Subject".as_slice(), expected_raw_value.as_slice())]
            );
        }
    }
}
