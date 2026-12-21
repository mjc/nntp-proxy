//! NNTP response status parsing.
//!
//! This module parses the three-digit status indicator from NNTP responses.
//! Response shape is request-scoped and lives in
//! [`crate::protocol::RequestContext`]; the session framer handles response
//! boundaries. [`StatusCode`] describes the status line. Use the request context
//! to determine whether a multiline response follows.
//!
//! # NNTP Protocol References
//!
//! - **[RFC 3977 §3.2]** - Response format and status codes
//! - **[RFC 3977 §3.4.1]** - Multiline data blocks
//! - **[RFC 5536 §3.1.3]** - Message-ID format specification
//!
//! [RFC 3977 §3.2]: https://datatracker.ietf.org/doc/html/rfc3977#section-3.2
//! [RFC 3977 §3.4.1]: https://datatracker.ietf.org/doc/html/rfc3977#section-3.4.1
//! [RFC 5536 §3.1.3]: https://datatracker.ietf.org/doc/html/rfc5536#section-3.1.3
//!
//! # Response Format
//!
//! Per [RFC 3977 §3.2](https://datatracker.ietf.org/doc/html/rfc3977#section-3.2):
//! ```text
//! simple-response     = initial-response-line
//! multi-line-response = initial-response-line multi-line-data-block
//! initial-response-line = 3DIGIT *(SP response-argument) CRLF
//! ```
//!
//! See `docs/development.md` for the repository-level response handling split.

/// Raw NNTP status code (3-digit number)
///
/// Per [RFC 3977 §3.2](https://datatracker.ietf.org/doc/html/rfc3977#section-3.2),
/// all NNTP responses start with a 3-digit status code (100-599).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StatusCode(u16);

impl StatusCode {
    /// Lowest status code permitted by the NNTP wire format.
    pub const MIN: u16 = 100;

    /// Highest status code permitted by the NNTP wire format.
    pub const MAX: u16 = 599;

    /// Construct a status code, panicking if it is outside the NNTP range.
    #[must_use]
    pub const fn new(value: u16) -> Self {
        match Self::try_new(value) {
            Some(status) => status,
            None => panic!("NNTP status code must be in the range 100..=599"),
        }
    }

    /// Construct a status code only when it is valid for NNTP.
    #[must_use]
    pub const fn try_new(value: u16) -> Option<Self> {
        if value >= Self::MIN && value <= Self::MAX {
            Some(Self(value))
        } else {
            None
        }
    }

    /// Return the wrapped numeric status code.
    #[inline]
    #[must_use]
    pub const fn into_inner(self) -> u16 {
        self.0
    }

    /// Get the raw numeric value
    #[inline]
    #[must_use]
    pub const fn as_u16(&self) -> u16 {
        self.into_inner()
    }

    /// Check if this is a success code (2xx or 3xx)
    ///
    /// Per [RFC 3977 §3.2.1](https://datatracker.ietf.org/doc/html/rfc3977#section-3.2.1):
    /// - 2xx: Success
    /// - 3xx: Success so far, send more input
    #[inline]
    #[must_use]
    pub fn is_success(&self) -> bool {
        let code = self.into_inner();
        (200..400).contains(&code)
    }

    /// Check if this is an error code (4xx or 5xx)
    #[inline]
    #[must_use]
    pub fn is_error(&self) -> bool {
        let code = self.into_inner();
        (400..600).contains(&code)
    }

    /// Check if this is a continuation code (3xx)
    ///
    /// Per [RFC 3977 §3.2.1](https://datatracker.ietf.org/doc/html/rfc3977#section-3.2.1):
    /// - 3xx: Success so far, send more input
    #[inline]
    #[must_use]
    pub fn is_continuation(&self) -> bool {
        let code = self.into_inner();
        (300..400).contains(&code)
    }

    /// Check if this is an informational code (1xx)
    #[inline]
    #[must_use]
    pub fn is_informational(&self) -> bool {
        let code = self.into_inner();
        (100..200).contains(&code)
    }

    /// Backend greeting accepted by RFC 3977 connection setup.
    #[inline]
    #[must_use]
    pub fn is_greeting(&self) -> bool {
        matches!(self.into_inner(), 200 | 201)
    }

    /// AUTHINFO USER response asking for the password (RFC 4643 §2.3).
    ///
    /// Only `381` continues the exchange with `AUTHINFO PASS`. `480` means a
    /// command required authentication; it is not a password challenge, and a
    /// client must never answer it with `AUTHINFO PASS`.
    #[inline]
    #[must_use]
    pub fn is_auth_password_required(&self) -> bool {
        self.into_inner() == crate::protocol::codes::PASSWORD_REQUIRED
    }

    /// AUTHINFO response indicating a password or authentication is required.
    ///
    /// Prefer [`Self::is_auth_password_required`] when deciding whether to send
    /// `AUTHINFO PASS`: only `381` is a password challenge.
    #[inline]
    #[must_use]
    pub fn requires_auth_credentials(&self) -> bool {
        matches!(self.into_inner(), 381 | 480)
    }

    /// AUTHINFO response indicating authentication succeeded.
    #[inline]
    #[must_use]
    pub fn is_auth_accepted(&self) -> bool {
        self.into_inner() == 281
    }

    /// Article-not-found response.
    #[inline]
    #[must_use]
    pub fn is_article_missing(&self) -> bool {
        self.into_inner() == 430
    }

    /// Well-formed non-430 4xx/5xx refusal on a message-ID lookup.
    ///
    /// Authoritative `430` missing replies update negative availability; other
    /// `4xx`/`5xx` replies received before client delivery suppress only the
    /// refusing backend for same-tier failover.
    #[inline]
    #[must_use]
    pub const fn is_lookup_refusal(self) -> bool {
        let code = self.into_inner();
        code >= 400 && code < 600 && code != crate::protocol::codes::NO_SUCH_ARTICLE_ID
    }

    /// Response codes that conservatively retire the backend connection instead
    /// of returning it to the pool.
    ///
    /// Per RFC 3977 §3.2.1, only `400` (`SERVICE_UNAVAILABLE`) mandates closing
    /// the connection; `480..=483` and `502` are also treated as session-fatal
    /// here so auth or policy errors never return a tainted connection to the pool.
    #[inline]
    #[must_use]
    pub const fn is_session_fatal(self) -> bool {
        matches!(
            self.into_inner(),
            crate::protocol::codes::SERVICE_UNAVAILABLE
                | crate::protocol::codes::AUTH_REQUIRED
                | crate::protocol::codes::AUTH_REJECTED
                | crate::protocol::codes::AUTH_OUT_OF_SEQUENCE
                | crate::protocol::codes::ENCRYPTION_REQUIRED
                | crate::protocol::codes::ACCESS_DENIED
        )
    }
}

impl StatusCode {
    /// Parse a status code from response data
    ///
    /// Per [RFC 3977 §3.2](https://datatracker.ietf.org/doc/html/rfc3977#section-3.2),
    /// responses begin with a 3-digit status code (ASCII digits '0'-'9').
    ///
    /// **Optimization**: Direct byte-to-digit conversion without UTF-8 validation.
    /// Status codes are guaranteed to be ASCII digits per the RFC.
    #[inline]
    #[must_use]
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < 3 {
            return None;
        }

        // Fast path: Direct ASCII digit conversion without UTF-8 overhead
        // Per RFC 3977, status codes are exactly 3 ASCII digits
        let d0 = data[0].wrapping_sub(b'0');
        let d1 = data[1].wrapping_sub(b'0');
        let d2 = data[2].wrapping_sub(b'0');

        // Validate all three are digits (0-9)
        if d0 > 9 || d1 > 9 || d2 > 9 {
            return None;
        }

        // Per RFC 3977 §3.2, a 3-digit status code must be followed by SP or CRLF.
        if data.len() >= 4 {
            match data[3] {
                b' ' => {}
                b'\r' if data.len() == 4 || data[4] == b'\n' => {}
                _ => return None,
            }
        }

        // Combine into u16: d0*100 + d1*10 + d2
        let code = u16::from(d0) * 100 + u16::from(d1) * 10 + u16::from(d2);
        Self::try_new(code)
    }
}

impl AsRef<u16> for StatusCode {
    fn as_ref(&self) -> &u16 {
        &self.0
    }
}

impl std::ops::Deref for StatusCode {
    type Target = u16;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::fmt::Display for StatusCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_status_code_categories() {
        assert!(StatusCode::new(100).is_informational());
        assert!(StatusCode::new(200).is_success());
        assert!(StatusCode::new(381).is_success()); // 3xx counts as success
        assert!(StatusCode::new(400).is_error());
        assert!(StatusCode::new(500).is_error());
        assert!(!StatusCode::new(200).is_error());
    }

    #[test]
    fn test_status_code_parsing() {
        assert_eq!(StatusCode::parse(b"200"), Some(StatusCode::new(200)));
        assert_eq!(
            StatusCode::parse(b"200 Ready\r\n"),
            Some(StatusCode::new(200))
        );
        assert_eq!(
            StatusCode::parse(b"381 Password required\r\n"),
            Some(StatusCode::new(381))
        );
        assert_eq!(
            StatusCode::parse(b"500 Error\r\n"),
            Some(StatusCode::new(500))
        );
        assert_eq!(StatusCode::parse(b""), None);
        assert_eq!(StatusCode::parse(b"XX"), None);
        assert_eq!(StatusCode::parse(b"ABC Invalid\r\n"), None);
        assert_eq!(StatusCode::parse(b"20"), None);
        assert_eq!(StatusCode::parse(b"2X0 Error\r\n"), None);
        assert_eq!(StatusCode::parse(b"000 Invalid\r\n"), None);
        assert_eq!(StatusCode::parse(b"999 Invalid\r\n"), None);
        assert_eq!(StatusCode::parse(b"200X\r\n"), None);
        assert_eq!(StatusCode::parse(b"200\r"), Some(StatusCode::new(200)));
        assert_eq!(StatusCode::parse(b"200\r\n"), Some(StatusCode::new(200)));
        assert_eq!(StatusCode::parse(b"200\rX"), None);
    }

    #[test]
    fn test_status_code_validation() {
        assert_eq!(StatusCode::try_new(99), None);
        assert_eq!(StatusCode::try_new(100), Some(StatusCode::new(100)));
        assert_eq!(StatusCode::try_new(599), Some(StatusCode::new(599)));
        assert_eq!(StatusCode::try_new(600), None);
    }

    #[test]
    fn test_status_code_setup_helpers() {
        assert!(StatusCode::new(200).is_greeting());
        assert!(StatusCode::new(201).is_greeting());
        assert!(!StatusCode::new(205).is_greeting());

        assert!(StatusCode::new(381).is_auth_password_required());
        assert!(!StatusCode::new(480).is_auth_password_required());
        assert!(!StatusCode::new(281).is_auth_password_required());

        assert!(StatusCode::new(381).requires_auth_credentials());
        assert!(StatusCode::new(480).requires_auth_credentials());
        assert!(!StatusCode::new(281).requires_auth_credentials());

        assert!(StatusCode::new(281).is_auth_accepted());
        assert!(!StatusCode::new(381).is_auth_accepted());

        assert!(StatusCode::new(430).is_article_missing());
        assert!(!StatusCode::new(400).is_article_missing());

        assert!(!StatusCode::new(220).is_lookup_refusal());
        assert!(!StatusCode::new(381).is_lookup_refusal());
        assert!(!StatusCode::new(430).is_lookup_refusal());
        assert!(StatusCode::new(400).is_lookup_refusal());
        assert!(StatusCode::new(451).is_lookup_refusal());
        assert!(StatusCode::new(480).is_lookup_refusal());
        assert!(StatusCode::new(500).is_lookup_refusal());
        assert!(StatusCode::new(502).is_lookup_refusal());
        assert!(StatusCode::new(503).is_lookup_refusal());
    }

    #[test]
    fn test_session_fatal_retires_service_unavailable_and_auth_failures() {
        assert!(StatusCode::new(400).is_session_fatal());
        assert!(StatusCode::new(480).is_session_fatal());
        assert!(StatusCode::new(481).is_session_fatal());
        assert!(StatusCode::new(482).is_session_fatal());
        assert!(StatusCode::new(483).is_session_fatal());
        assert!(StatusCode::new(502).is_session_fatal());
        assert!(!StatusCode::new(200).is_session_fatal());
        assert!(!StatusCode::new(381).is_session_fatal());
        assert!(!StatusCode::new(430).is_session_fatal());
    }

    #[test]
    fn test_edge_cases() {
        // UTF-8 in responses
        let utf8_response = "200 Привет мир\r\n".as_bytes();
        assert_eq!(StatusCode::parse(utf8_response), Some(StatusCode::new(200)));

        // Response with binary data
        let with_null = b"200 Test\x00Message\r\n";
        assert_eq!(StatusCode::parse(with_null), Some(StatusCode::new(200)));

        // Boundary status codes
        assert_eq!(
            StatusCode::parse(b"100 Info\r\n"),
            Some(StatusCode::new(100))
        );
        assert_eq!(
            StatusCode::parse(b"599 Error\r\n"),
            Some(StatusCode::new(599))
        );
    }
}
