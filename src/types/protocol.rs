//! Protocol-related type-safe wrappers for NNTP primitives

use serde::{Deserialize, Serialize};
use std::borrow::{Borrow, Cow};
use std::fmt;
use std::str::FromStr;

use super::ValidationError;
const MIN_MESSAGE_ID_OCTETS: usize = 3;
const MAX_MESSAGE_ID_OCTETS: usize = 250;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ValidatedMessageId<'a>(Cow<'a, str>);

impl<'a> ValidatedMessageId<'a> {
    fn owned(s: String) -> Result<Self, ValidationError> {
        Self::validate(&s)?;
        Ok(Self(Cow::Owned(s)))
    }

    fn borrowed(s: &'a str) -> Result<Self, ValidationError> {
        Self::validate(s)?;
        Ok(Self(Cow::Borrowed(s)))
    }

    #[inline]
    fn validate(s: &str) -> Result<(), ValidationError> {
        if !MessageId::is_valid_bytes(s.as_bytes()) {
            return Err(ValidationError::InvalidMessageId(
                "must be 3..=250 printable US-ASCII octets enclosed in <...> except inner >"
                    .to_string(),
            ));
        }
        Ok(())
    }

    #[inline]
    fn as_str(&self) -> &str {
        &self.0
    }

    #[inline]
    fn without_brackets(&self) -> &str {
        self.0
            .strip_prefix('<')
            .and_then(|value| value.strip_suffix('>'))
            .expect("ValidatedMessageId invariant requires angle brackets")
    }

    fn into_owned(self) -> ValidatedMessageId<'static> {
        ValidatedMessageId(Cow::Owned(self.0.into_owned()))
    }

    fn to_owned(&self) -> ValidatedMessageId<'static> {
        ValidatedMessageId(Cow::Owned(self.0.clone().into_owned()))
    }
}

/// A validated NNTP message ID (RFC 3977 §3.6)
///
/// Message IDs must be enclosed in angle brackets.
/// Uses `Cow<'a, str>` for zero-copy parsing (borrowed) and owned storage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MessageId<'a>(ValidatedMessageId<'a>);

impl<'a> MessageId<'a> {
    /// Validate raw wire bytes against the RFC 3977 message-ID rules in a single pass.
    #[inline]
    #[must_use]
    pub(crate) fn is_valid_bytes(bytes: &[u8]) -> bool {
        if !(MIN_MESSAGE_ID_OCTETS..=MAX_MESSAGE_ID_OCTETS).contains(&bytes.len())
            || bytes[0] != b'<'
            || bytes[bytes.len() - 1] != b'>'
        {
            return false;
        }

        bytes[1..bytes.len() - 1]
            .iter()
            .all(|&byte| (0x21..=0x7e).contains(&byte) && byte != b'>')
    }

    #[inline]
    pub(crate) fn from_validated(s: &'a str) -> Self {
        debug_assert!(Self::is_valid_bytes(s.as_bytes()));
        Self(ValidatedMessageId(Cow::Borrowed(s)))
    }

    /// Create owned `MessageId` from String with validation
    ///
    /// # Errors
    /// Returns `ValidationError::InvalidMessageId` when the string is not a
    /// valid RFC-style NNTP message ID.
    pub fn new(s: String) -> Result<Self, ValidationError> {
        Ok(Self(ValidatedMessageId::owned(s)?))
    }

    /// Create borrowed `MessageId` from &str (zero-copy)
    #[inline]
    ///
    /// # Errors
    /// Returns `ValidationError::InvalidMessageId` when the string is not a
    /// valid RFC-style NNTP message ID.
    pub fn from_borrowed(s: &'a str) -> Result<Self, ValidationError> {
        Ok(Self(ValidatedMessageId::borrowed(s)?))
    }

    /// Create owned `MessageId`, auto-wrapping in angle brackets if needed
    ///
    /// # Errors
    /// Returns `ValidationError::InvalidMessageId` if the resulting wrapped
    /// value is still not a valid message ID.
    pub fn from_str_or_wrap(s: impl AsRef<str>) -> Result<MessageId<'static>, ValidationError> {
        let s = s.as_ref();
        if s.is_empty() {
            return Err(ValidationError::InvalidMessageId("empty".to_string()));
        }
        let wrapped = if Self::has_angle_brackets(s) {
            s.to_string()
        } else {
            format!("<{s}>")
        };
        MessageId::new(wrapped)
    }

    #[inline]
    fn has_angle_brackets(s: &str) -> bool {
        s.starts_with('<') && s.ends_with('>')
    }

    #[must_use]
    #[inline]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    #[must_use]
    #[inline]
    pub fn without_brackets(&self) -> &str {
        self.0.without_brackets()
    }

    #[must_use]
    pub fn into_owned(self) -> MessageId<'static> {
        MessageId(self.0.into_owned())
    }

    #[must_use]
    pub fn to_owned(&self) -> MessageId<'static> {
        MessageId(self.0.to_owned())
    }
}

impl FromStr for MessageId<'static> {
    type Err = ValidationError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        MessageId::new(s.to_string())
    }
}

impl AsRef<str> for MessageId<'_> {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::ops::Deref for MessageId<'_> {
    type Target = str;
    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl Borrow<str> for MessageId<'_> {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for MessageId<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl TryFrom<String> for MessageId<'static> {
    type Error = ValidationError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        MessageId::new(s)
    }
}

impl<'a> From<MessageId<'a>> for String {
    fn from(msgid: MessageId<'a>) -> Self {
        msgid.0.into_owned().0.into_owned()
    }
}

impl Serialize for MessageId<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MessageId<'static> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        MessageId::new(s).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_message_id_validation() {
        assert!(MessageId::new("<12345@example.com>".to_string()).is_ok());
        assert!(MessageId::new("missing-brackets".to_string()).is_err());
        assert!(MessageId::new("<>".to_string()).is_err());
        assert!(MessageId::new(String::new()).is_err());
    }

    #[test]
    fn test_message_id_without_brackets() {
        let msgid = MessageId::new("<test@example.com>".to_string()).unwrap();
        assert_eq!(msgid.without_brackets(), "test@example.com");
    }

    #[test]
    fn test_from_str_or_wrap() {
        assert_eq!(
            MessageId::from_str_or_wrap("<test@example.com>")
                .unwrap()
                .as_str(),
            "<test@example.com>"
        );
        assert_eq!(
            MessageId::from_str_or_wrap("test@example.com")
                .unwrap()
                .as_str(),
            "<test@example.com>"
        );
        // Empty string should error
        assert!(MessageId::from_str_or_wrap("").is_err());
        assert!(MessageId::from_str_or_wrap("<>").is_err());
    }

    #[test]
    fn test_from_borrowed() {
        let s = "<borrowed@example.com>";
        let msgid = MessageId::from_borrowed(s).unwrap();
        assert_eq!(msgid.as_str(), s);

        // Invalid borrowed should error
        assert!(MessageId::from_borrowed("no-brackets").is_err());
        assert!(MessageId::from_borrowed("<>").is_err());
    }

    #[test]
    fn test_as_str() {
        let msgid = MessageId::new("<test@example.com>".to_string()).unwrap();
        assert_eq!(msgid.as_str(), "<test@example.com>");
    }

    #[test]
    fn test_into_owned() {
        let s = "<borrowed@example.com>";
        let msgid = MessageId::from_borrowed(s).unwrap();
        let owned = msgid.into_owned();
        assert_eq!(owned.as_str(), s);
    }

    #[test]
    fn test_to_owned() {
        let s = "<borrowed@example.com>";
        let msgid = MessageId::from_borrowed(s).unwrap();
        let owned = msgid.to_owned();
        assert_eq!(owned.as_str(), s);
        // Original still valid
        assert_eq!(msgid.as_str(), s);
    }

    #[test]
    fn test_from_str() {
        let msgid: MessageId = "<test@example.com>".parse().unwrap();
        assert_eq!(msgid.as_str(), "<test@example.com>");

        assert!("invalid".parse::<MessageId>().is_err());
    }

    #[test]
    fn test_try_from_string() {
        let msgid = MessageId::try_from("<test@example.com>".to_string()).unwrap();
        assert_eq!(msgid.as_str(), "<test@example.com>");

        assert!(MessageId::try_from("invalid".to_string()).is_err());
    }

    #[test]
    fn test_into_string() {
        let msgid = MessageId::new("<test@example.com>".to_string()).unwrap();
        let s: String = msgid.into();
        assert_eq!(s, "<test@example.com>");
    }

    #[test]
    fn test_validation_edge_cases() {
        // Too short (len < 3)
        assert!(MessageId::new("<>".to_string()).is_err());
        assert!(MessageId::new("<a".to_string()).is_err());
        assert!(MessageId::new("a>".to_string()).is_err());

        // Missing brackets
        assert!(MessageId::new("<no-end".to_string()).is_err());
        assert!(MessageId::new("no-start>".to_string()).is_err());

        // Valid minimal
        assert!(MessageId::new("<a>".to_string()).is_ok());
    }

    #[test]
    fn test_message_id_enforces_rfc3977_wire_invariant() {
        for message_id in ["<a>b>", "<a b>", "<a\tb>", "<a\nb>", "<é>"] {
            assert!(
                MessageId::new(message_id.to_string()).is_err(),
                "accepted invalid message ID {message_id:?}"
            );
        }

        let max_length = format!("<{}>", "a".repeat(248));
        assert!(MessageId::new(max_length).is_ok());

        let too_long = format!("<{}>", "a".repeat(249));
        assert!(MessageId::new(too_long).is_err());
    }
}
