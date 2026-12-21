//! Command handling with action types
//!
//! This module provides a `CommandHandler` that processes NNTP commands
//! and returns actions to be taken, separating command interpretation
//! from command execution.
//!
//! # NNTP Response Codes
//!
//! Response codes follow RFC 3977 Section 3.2:
//! <https://www.rfc-editor.org/rfc/rfc3977.html#section-3.2>
//!
//! ## Codes Used
//!
//! - `480` Authentication required
//!   <https://www.rfc-editor.org/rfc/rfc4643.html#section-2.4.1>
//! - `503` Feature not supported\
//!   <https://www.rfc-editor.org/rfc/rfc3977.html#section-3.2.1>
//!   Used when this proxy cannot provide a feature, such as reader state in
//!   per-command routing.
//! - `500` Command not recognized\
//!   <https://www.rfc-editor.org/rfc/rfc3977.html#section-3.2.1>
//!   Used for unimplemented transit/streaming commands and unknown
//!   per-command verbs.

use crate::config::RoutingMode;
use crate::protocol::{
    RequestContext, RequestKind, RequestResponseMetadata, RequestRouteClass, StatusCode, codes,
};

/// Evidence-bearing request for article-cache policy.
///
/// The private constructor keeps capability minting inside the canonical
/// command classifier.
///
/// Construction is intentionally restricted to the canonical classifier.
///
/// ```compile_fail
/// use nntp_proxy::command::ArticleLookupRequest;
/// use nntp_proxy::protocol::RequestContext;
///
/// let request = RequestContext::parse(b"ARTICLE <article@example.com>\\r\\n").unwrap();
/// let _ = ArticleLookupRequest { request: &request };
/// ```
#[derive(Debug, Clone, Copy)]
pub struct ArticleLookupRequest<'a> {
    request: &'a RequestContext,
}

impl<'a> ArticleLookupRequest<'a> {
    fn new(request: &'a RequestContext) -> Option<Self> {
        (request.route_class() == RequestRouteClass::ArticleByMessageId).then_some(Self { request })
    }

    #[must_use]
    pub const fn request(&self) -> &'a RequestContext {
        self.request
    }

    #[must_use]
    pub fn message_id(&self) -> crate::types::MessageId<'a> {
        self.request
            .message_id_value()
            .expect("article lookup capability always has a valid message id")
    }
}

/// Evidence-bearing request for the stateful handoff.
///
/// The private constructor prevents callers from manufacturing a stateful
/// handoff from an arbitrary request context.
///
/// Construction is intentionally restricted to the canonical classifier.
///
/// ```compile_fail
/// use nntp_proxy::command::StatefulRequest;
/// use nntp_proxy::protocol::RequestContext;
///
/// let request = RequestContext::parse(b"GROUP alt.test\\r\\n").unwrap();
/// let _ = StatefulRequest { request: &request };
/// ```
#[derive(Debug, Clone, Copy)]
pub struct StatefulRequest<'a> {
    request: &'a RequestContext,
}

impl<'a> StatefulRequest<'a> {
    fn new(request: &'a RequestContext) -> Self {
        Self { request }
    }

    #[must_use]
    pub const fn request(&self) -> &'a RequestContext {
        self.request
    }
}

impl PartialEq for StatefulRequest<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.request, other.request)
    }
}

/// A classifier-approved request that owns the bytes needed for a stateful handoff.
///
/// The command classifier is the only constructor, so an arbitrary parsed request
/// cannot enter the stateful loop through this type.
#[derive(Debug)]
pub(crate) struct StatefulHandoff {
    request: RequestContext,
}

impl StatefulHandoff {
    pub(crate) fn new(request: RequestContext) -> Self {
        Self { request }
    }

    #[must_use]
    pub(crate) const fn request(&self) -> &RequestContext {
        &self.request
    }
}

/// Authentication access available to the current client session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthenticationAccess {
    /// The backend requires a successful client authentication.
    Required,
    /// The client has successfully authenticated.
    Authenticated,
    /// The backend does not require client authentication.
    Unrestricted,
}

impl AuthenticationAccess {
    #[must_use]
    pub const fn from_auth_enabled(auth_enabled: bool) -> Self {
        if auth_enabled {
            Self::Required
        } else {
            Self::Unrestricted
        }
    }

    #[must_use]
    pub const fn can_access_backend(self) -> bool {
        !matches!(self, Self::Required)
    }

    #[must_use]
    pub const fn auth_enabled(self) -> bool {
        !matches!(self, Self::Unrestricted)
    }

    #[must_use]
    pub const fn after_success(self) -> Self {
        match self {
            Self::Required => Self::Authenticated,
            Self::Authenticated | Self::Unrestricted => self,
        }
    }
}

/// Payload-bearing plan produced by the canonical command classifier.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum CommandPlan<'a> {
    /// Intercept and send an authentication response to the client.
    InterceptAuth(AuthAction<'a>),
    /// Reject the request with an NNTP response.
    Reject(RejectResponse),
    /// Forward the request to the backend selected by the current session mode.
    Forward,
    /// Require authentication before handling the request.
    RequireAuth,
    /// Switch from hybrid per-command routing to stateful routing.
    SwitchToStateful(StatefulRequest<'a>),
    /// Intercept CAPABILITIES and return a synthetic proxy-accurate capability list.
    InterceptCapabilities,
}

/// Compatibility name for callers that only need the plan action type.
pub type CommandAction<'a> = CommandPlan<'a>;

/// Static local reject response with typed status metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectResponse {
    status: StatusCode,
    wire: &'static str,
}

impl RejectResponse {
    #[must_use]
    pub const fn new(status: StatusCode, wire: &'static str) -> Self {
        assert!(wire_status(wire) == status.as_u16());
        Self { status, wire }
    }

    #[must_use]
    pub fn status(self) -> StatusCode {
        self.status
    }

    #[must_use]
    pub(crate) fn metadata(self) -> RequestResponseMetadata {
        RequestResponseMetadata::new(self.status(), self.len().into())
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.wire
    }

    #[must_use]
    pub const fn as_bytes(self) -> &'static [u8] {
        self.wire.as_bytes()
    }

    #[must_use]
    pub const fn len(self) -> usize {
        self.wire.len()
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.wire.is_empty()
    }
}

impl std::ops::Deref for RejectResponse {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.wire
    }
}

impl std::fmt::Display for RejectResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.wire.fmt(f)
    }
}

const POST_REJECT: RejectResponse =
    RejectResponse::new(StatusCode::new(440), "440 Posting not permitted\r\n");
const TRANSIT_REJECT: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::COMMAND_NOT_RECOGNIZED),
    "500 Transit commands not supported\r\n",
);
const TAKETHIS_REJECT: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::COMMAND_NOT_RECOGNIZED),
    "500 TAKETHIS not supported\r\n",
);
const STATEFUL_REJECT: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::FEATURE_NOT_SUPPORTED),
    "503 Feature not supported in stateless proxy mode\r\n",
);
const COMMAND_SYNTAX_REJECT: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::COMMAND_SYNTAX_ERROR),
    "501 Command syntax error\r\n",
);
const STARTTLS_REJECT: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::ACCESS_DENIED),
    "502 STARTTLS not supported\r\n",
);
const TRANSPORT_REJECT: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::FEATURE_NOT_SUPPORTED),
    "503 Transport-changing command not supported\r\n",
);
const COMPRESS_UNSUPPORTED: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::COMMAND_NOT_RECOGNIZED),
    "500 COMPRESS not supported\r\n",
);
const MODE_READER_ACCEPTED: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::NO_POSTING),
    "201 Posting prohibited\r\n",
);
const MODE_READER_UNAVAILABLE: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::ACCESS_DENIED),
    "502 Reader mode unavailable\r\n",
);
const MODE_READER_AFTER_AUTH: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::ACCESS_DENIED),
    "502 MODE READER not permitted after authentication\r\n",
);
const MODE_STREAM_UNSUPPORTED: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::COMMAND_NOT_RECOGNIZED),
    "500 MODE STREAM not supported\r\n",
);
const UNKNOWN_COMMAND_REJECT: RejectResponse = RejectResponse::new(
    StatusCode::new(codes::COMMAND_NOT_RECOGNIZED),
    "500 Command not recognized\r\n",
);

const fn wire_status(wire: &str) -> u16 {
    let bytes = wire.as_bytes();
    if bytes.len() < 3 {
        return 0;
    }

    let d0 = bytes[0].wrapping_sub(b'0');
    let d1 = bytes[1].wrapping_sub(b'0');
    let d2 = bytes[2].wrapping_sub(b'0');
    if d0 > 9 || d1 > 9 || d2 > 9 {
        return 0;
    }

    (d0 as u16) * 100 + (d1 as u16) * 10 + (d2 as u16)
}

/// Specific authentication action
#[derive(Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum AuthAction<'a> {
    /// Send password required response (UTF-8 username provided)
    RequestPassword(&'a str),
    /// Send password required response for a non-UTF-8 username
    RequestPasswordBytes(&'a [u8]),
    /// Validate UTF-8 credentials and send appropriate response
    ValidateAndRespond { password: &'a str },
    /// Validate non-UTF-8 password bytes and send appropriate response
    ValidateAndRespondBytes { password: &'a [u8] },
    /// AUTHINFO with an unrecognized subcommand — reject with 501 per RFC 4643 §2.3.1
    UnknownSubcommand,
}

impl std::fmt::Debug for AuthAction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RequestPassword(_) => f
                .debug_tuple("RequestPassword")
                .field(&"[redacted]")
                .finish(),
            Self::RequestPasswordBytes(_) => f
                .debug_tuple("RequestPasswordBytes")
                .field(&"[redacted]")
                .finish(),
            Self::ValidateAndRespond { .. } => f
                .debug_struct("ValidateAndRespond")
                .field("password", &"[redacted]")
                .finish(),
            Self::ValidateAndRespondBytes { .. } => f
                .debug_struct("ValidateAndRespondBytes")
                .field("password", &"[redacted]")
                .finish(),
            Self::UnknownSubcommand => f.write_str("UnknownSubcommand"),
        }
    }
}

/// Handler for processing commands and determining actions
pub struct CommandHandler;

impl CommandHandler {
    pub(crate) fn article_lookup_request<'a>(
        request: &'a RequestContext,
    ) -> Option<ArticleLookupRequest<'a>> {
        ArticleLookupRequest::new(request)
    }

    #[expect(
        clippy::result_large_err,
        reason = "the non-handoff path retains the parsed request without allocating"
    )]
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn prepare_stateful_handoff(
        request: RequestContext,
        auth_access: AuthenticationAccess,
        routing_mode: RoutingMode,
    ) -> Result<StatefulHandoff, RequestContext> {
        match Self::classify_request(&request, auth_access, routing_mode) {
            CommandPlan::SwitchToStateful(_) => Ok(StatefulHandoff::new(request)),
            _ => Err(request),
        }
    }

    /// Classify an already parsed request context into an execution plan.
    #[must_use]
    pub fn classify_request(
        request: &RequestContext,
        auth_access: AuthenticationAccess,
        routing_mode: RoutingMode,
    ) -> CommandPlan<'_> {
        match request.kind() {
            RequestKind::AuthInfo => CommandPlan::InterceptAuth(classify_auth(request.args())),
            RequestKind::Capabilities => {
                if valid_capabilities_args(request.args()) {
                    CommandPlan::InterceptCapabilities
                } else {
                    CommandPlan::Reject(COMMAND_SYNTAX_REJECT)
                }
            }
            RequestKind::StartTls => {
                if request.args().is_empty() {
                    CommandPlan::Reject(STARTTLS_REJECT)
                } else {
                    CommandPlan::Reject(COMMAND_SYNTAX_REJECT)
                }
            }
            RequestKind::Mode => {
                CommandPlan::Reject(classify_mode(request.args(), auth_access, routing_mode))
            }
            RequestKind::Compress => CommandPlan::Reject(classify_compress(request)),
            RequestKind::Ihave | RequestKind::Check => CommandPlan::Reject(TRANSIT_REJECT),
            RequestKind::TakeThis => CommandPlan::Reject(TAKETHIS_REJECT),
            RequestKind::Quit => {
                if request.args().is_empty() {
                    CommandPlan::Forward
                } else {
                    CommandPlan::Reject(COMMAND_SYNTAX_REJECT)
                }
            }
            RequestKind::Post => {
                if request.args().is_empty() {
                    if auth_access.can_access_backend() {
                        CommandPlan::Reject(POST_REJECT)
                    } else {
                        CommandPlan::RequireAuth
                    }
                } else {
                    CommandPlan::Reject(COMMAND_SYNTAX_REJECT)
                }
            }
            _ => match request.route_class() {
                RequestRouteClass::ArticleByMessageId | RequestRouteClass::Stateless => {
                    if auth_access.can_access_backend() {
                        CommandPlan::Forward
                    } else {
                        CommandPlan::RequireAuth
                    }
                }
                RequestRouteClass::Stateful if routing_mode == RoutingMode::Hybrid => {
                    if auth_access.can_access_backend() {
                        CommandPlan::SwitchToStateful(StatefulRequest::new(request))
                    } else {
                        CommandPlan::RequireAuth
                    }
                }
                RequestRouteClass::Stateful if routing_mode == RoutingMode::Stateful => {
                    if !auth_access.can_access_backend() {
                        CommandPlan::RequireAuth
                    } else {
                        CommandPlan::Reject(rejection_for(request))
                    }
                }
                RequestRouteClass::Stateful | RequestRouteClass::Reject => {
                    if !auth_access.can_access_backend() {
                        CommandPlan::RequireAuth
                    } else if request.kind() == RequestKind::Unknown
                        && routing_mode == RoutingMode::PerCommand
                    {
                        CommandPlan::Reject(UNKNOWN_COMMAND_REJECT)
                    } else {
                        CommandPlan::Reject(rejection_for(request))
                    }
                }
                RequestRouteClass::Local => {
                    if routing_mode == RoutingMode::Stateful {
                        CommandPlan::Forward
                    } else {
                        CommandPlan::Reject(STATEFUL_REJECT)
                    }
                }
            },
        }
    }
}

fn classify_auth(args: &[u8]) -> AuthAction<'_> {
    match strip_authinfo_arg(args, b"USER") {
        Some(Ok(username)) => AuthAction::RequestPassword(username),
        Some(Err(username)) => AuthAction::RequestPasswordBytes(username),
        None => match strip_authinfo_arg(args, b"PASS") {
            Some(Ok(password)) => AuthAction::ValidateAndRespond { password },
            Some(Err(password)) => AuthAction::ValidateAndRespondBytes { password },
            None => AuthAction::UnknownSubcommand,
        },
    }
}

/// Classify `MODE` without consulting a backend.
///
/// `MODE READER` is answered locally. Reader service is unavailable in
/// per-command routing (502), and a client that has already authenticated is
/// refused with 502 because RFC 4643 §2.2 forbids `MODE READER` after auth.
/// Otherwise it succeeds with 201. `MODE STREAM` is a transit-only mode this
/// proxy does not implement, so it is reported as 500.
fn classify_mode(
    args: &[u8],
    auth_access: AuthenticationAccess,
    routing_mode: crate::config::RoutingMode,
) -> RejectResponse {
    match single_argument(args) {
        Some(mode) if mode.eq_ignore_ascii_case(b"READER") => {
            if auth_access == AuthenticationAccess::Authenticated {
                MODE_READER_AFTER_AUTH
            } else if routing_mode == crate::config::RoutingMode::PerCommand {
                MODE_READER_UNAVAILABLE
            } else {
                MODE_READER_ACCEPTED
            }
        }
        Some(mode) if mode.eq_ignore_ascii_case(b"STREAM") => MODE_STREAM_UNSUPPORTED,
        _ => COMMAND_SYNTAX_REJECT,
    }
}

/// Classify `COMPRESS`/`XFEATURE COMPRESS` without consulting a backend.
fn classify_compress(request: &RequestContext) -> RejectResponse {
    if !request.verb().eq_ignore_ascii_case(b"COMPRESS") {
        return TRANSPORT_REJECT;
    }
    match single_argument(request.args()) {
        Some(_algorithm) => COMPRESS_UNSUPPORTED,
        None => COMMAND_SYNTAX_REJECT,
    }
}

/// Return the argument when it is exactly one token, with no internal or
/// trailing NNTP whitespace. Leading separator whitespace is tolerated.
fn single_argument(args: &[u8]) -> Option<&[u8]> {
    let args = trim_leading_ws(args);
    if args.is_empty() || args.iter().any(|byte| is_nntp_ws(*byte)) {
        return None;
    }
    Some(args)
}

fn rejection_for(request: &RequestContext) -> RejectResponse {
    match request.kind() {
        RequestKind::Post => POST_REJECT,
        RequestKind::Ihave | RequestKind::Check => TRANSIT_REJECT,
        RequestKind::TakeThis => TAKETHIS_REJECT,
        RequestKind::Compress => TRANSPORT_REJECT,
        RequestKind::StartTls => STARTTLS_REJECT,
        _ => match request.route_class() {
            RequestRouteClass::Stateful => STATEFUL_REJECT,
            _ => TRANSIT_REJECT,
        },
    }
}

fn is_nntp_ws(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

fn trim_leading_ws(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| !is_nntp_ws(*byte))
        .unwrap_or(bytes.len());
    &bytes[start..]
}

fn trim_ws(bytes: &[u8]) -> &[u8] {
    let bytes = trim_leading_ws(bytes);
    let end = bytes
        .iter()
        .rposition(|byte| !is_nntp_ws(*byte))
        .map_or(0, |index| index + 1);
    &bytes[..end]
}

fn valid_capabilities_args(args: &[u8]) -> bool {
    let keyword = trim_ws(args);
    if keyword.is_empty() {
        return true;
    }
    keyword.len() >= 3
        && keyword[0].is_ascii_alphabetic()
        && keyword[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
}

/// Extract an `AUTHINFO` argument without altering its bytes.
///
/// Returns `None` when the subcommand does not match or the argument is
/// missing, `Ok` for a UTF-8 argument, and `Err` for a non-UTF-8 argument that
/// is otherwise syntactically valid (`B-CHAR`, RFC 4643 §4). Trailing and
/// Unicode spaces are part of the credential and are preserved exactly.
fn strip_authinfo_arg<'a>(args: &'a [u8], subcommand: &[u8]) -> Option<Result<&'a str, &'a [u8]>> {
    let args = trim_leading_ws(args);
    let split = args
        .iter()
        .position(|byte| is_nntp_ws(*byte))
        .unwrap_or(args.len());
    let head = &args[..split];
    if !head.eq_ignore_ascii_case(subcommand) {
        return None;
    }
    let tail = trim_leading_ws(args.get(split..).unwrap_or_default());
    if tail.is_empty() || memchr::memchr3(0, b'\r', b'\n', tail).is_some() {
        return None;
    }
    Some(std::str::from_utf8(tail).map_err(|_| tail))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classify(command: &str) -> CommandAction<'static> {
        RequestContext::parse(command.as_bytes()).map_or(
            CommandAction::Reject(STATEFUL_REJECT),
            |request| {
                CommandHandler::classify_request(
                    Box::leak(Box::new(request)),
                    AuthenticationAccess::Authenticated,
                    crate::config::RoutingMode::PerCommand,
                )
            },
        )
    }

    fn classify_bytes(command: &[u8]) -> CommandAction<'static> {
        RequestContext::parse(command).map_or(CommandAction::Reject(STATEFUL_REJECT), |request| {
            CommandHandler::classify_request(
                Box::leak(Box::new(request)),
                AuthenticationAccess::Authenticated,
                crate::config::RoutingMode::PerCommand,
            )
        })
    }

    fn classify_as(
        command: &str,
        auth_access: AuthenticationAccess,
        routing_mode: crate::config::RoutingMode,
    ) -> CommandAction<'static> {
        RequestContext::parse(command.as_bytes()).map_or(
            CommandAction::Reject(STATEFUL_REJECT),
            |request| {
                CommandHandler::classify_request(
                    Box::leak(Box::new(request)),
                    auth_access,
                    routing_mode,
                )
            },
        )
    }

    #[test]
    fn test_auth_user_command() {
        let action = classify("AUTHINFO USER test");
        assert!(matches!(
            action,
            CommandAction::InterceptAuth(AuthAction::RequestPassword(username)) if username == "test"
        ));
    }

    #[test]
    fn test_auth_pass_command() {
        let action = classify("AUTHINFO PASS secret");
        assert!(matches!(
            action,
            CommandAction::InterceptAuth(AuthAction::ValidateAndRespond { password }) if password == "secret"
        ));
    }

    #[test]
    fn authinfo_preserves_non_separator_credential_bytes() {
        for value in ["\x0b", "\x0c", "\x01", "\x7f"] {
            assert_eq!(
                classify(&format!("AUTHINFO USER {value}\r\n")),
                CommandAction::InterceptAuth(AuthAction::RequestPassword(value))
            );
            assert_eq!(
                classify(&format!("AUTHINFO PASS {value}\r\n")),
                CommandAction::InterceptAuth(AuthAction::ValidateAndRespond { password: value })
            );
        }
        assert!(matches!(
            classify("AUTHINFO USER \u{00A0}\r\n"),
            CommandAction::InterceptAuth(AuthAction::RequestPassword("\u{00A0}"))
        ));
        assert!(matches!(
            classify("AUTHINFO PASS \u{00A0}\r\n"),
            CommandAction::InterceptAuth(AuthAction::ValidateAndRespond {
                password: "\u{00A0}"
            })
        ));
    }

    #[test]
    fn test_stateful_command_rejected() {
        let action = classify("GROUP alt.test");
        assert!(
            matches!(action, CommandAction::Reject(msg) if msg.contains("stateless")),
            "Expected Reject with 'stateless' in message"
        );
    }

    #[test]
    fn stateful_handoff_keeps_the_classified_request_and_requires_auth() {
        let handoff = CommandHandler::prepare_stateful_handoff(
            RequestContext::parse(b"GROUP alt.test\r\n").expect("valid request"),
            AuthenticationAccess::Unrestricted,
            crate::config::RoutingMode::Hybrid,
        )
        .expect("unrestricted GROUP starts a hybrid handoff");
        assert_eq!(handoff.request().kind(), RequestKind::Group);
        assert_eq!(handoff.request().args(), b"alt.test");

        let blocked = CommandHandler::prepare_stateful_handoff(
            RequestContext::parse(b"GROUP alt.test\r\n").expect("valid request"),
            AuthenticationAccess::Required,
            crate::config::RoutingMode::Hybrid,
        );
        assert!(
            blocked.is_err(),
            "GROUP must not hand off before authentication"
        );
    }

    #[test]
    fn test_article_by_message_id() {
        let action = classify("ARTICLE <test@example.com>");
        assert_eq!(action, CommandAction::Forward);
    }

    #[test]
    fn test_stateless_command() {
        let action = classify("LIST");
        assert_eq!(action, CommandAction::Forward);

        let action = classify("HELP");
        assert_eq!(action, CommandAction::Forward);
    }

    #[test]
    fn test_all_stateful_commands_rejected() {
        // Test various stateful commands
        let stateful_commands = vec![
            "GROUP alt.test",
            "NEXT",
            "LAST",
            "LISTGROUP alt.test",
            "ARTICLE 123",
            "HEAD 456",
            "BODY 789",
            "STAT",
            "XOVER 1-100",
        ];

        for cmd in stateful_commands {
            match classify(cmd) {
                CommandAction::Reject(msg) => {
                    assert!(msg.contains("stateless") || msg.contains("not supported"));
                }
                other => panic!("Expected Reject for '{cmd}', got {other:?}"),
            }
        }
    }

    #[test]
    fn test_all_article_by_msgid_forwarded() {
        // All message-ID based article commands should be forwarded as stateless
        let msgid_commands = vec![
            "ARTICLE <test@example.com>",
            "BODY <msg@server.org>",
            "HEAD <id@host.net>",
            "STAT <unique@domain.com>",
        ];

        for cmd in msgid_commands {
            assert_eq!(
                classify(cmd),
                CommandAction::Forward,
                "Command '{cmd}' should be forwarded as stateless"
            );
        }
    }

    #[test]
    fn test_various_stateless_commands() {
        let stateless_commands = vec![
            "HELP",
            "LIST",
            "LIST ACTIVE",
            "LIST NEWSGROUPS",
            "DATE",
            "QUIT",
        ];

        for cmd in stateless_commands {
            assert_eq!(
                classify(cmd),
                CommandAction::Forward,
                "Command '{cmd}' should be stateless"
            );
        }
    }

    #[test]
    fn test_capabilities_intercepted_not_forwarded() {
        // RFC 3977 §5.2 + RFC 4643 §3.1: CAPABILITIES must be intercepted by the proxy
        // to return an accurate capability list, not forwarded to the backend.
        assert_eq!(
            classify("CAPABILITIES"),
            CommandAction::InterceptCapabilities,
        );
        assert_eq!(
            classify("capabilities"),
            CommandAction::InterceptCapabilities,
        );
        assert_eq!(
            classify("Capabilities"),
            CommandAction::InterceptCapabilities,
        );
        assert_eq!(
            classify("CAPABILITIES VERSION"),
            CommandAction::InterceptCapabilities,
        );
        assert_eq!(
            classify("CAPABILITIES X-CUSTOM.2"),
            CommandAction::InterceptCapabilities,
        );
        for invalid in [
            "CAPABILITIES AB",
            "CAPABILITIES 2FOO",
            "CAPABILITIES FOO BAR",
            "CAPABILITIES FOO_BAR",
        ] {
            assert_eq!(
                classify(invalid),
                CommandAction::Reject(COMMAND_SYNTAX_REJECT),
                "invalid CAPABILITIES keyword must return 501 for {invalid:?}"
            );
        }
    }

    #[test]
    fn starttls_returns_502_before_auth_in_any_routing_mode() {
        let request = RequestContext::parse(b"STARTTLS\r\n").expect("valid command");
        for auth_access in [
            AuthenticationAccess::Required,
            AuthenticationAccess::Authenticated,
            AuthenticationAccess::Unrestricted,
        ] {
            for routing_mode in [
                crate::config::RoutingMode::PerCommand,
                crate::config::RoutingMode::Hybrid,
                crate::config::RoutingMode::Stateful,
            ] {
                let plan = CommandHandler::classify_request(&request, auth_access, routing_mode);
                let CommandPlan::Reject(response) = plan else {
                    panic!(
                        "STARTTLS must be rejected in {auth_access:?}/{routing_mode:?}: {plan:?}"
                    );
                };
                assert_eq!(response.status().as_u16(), codes::ACCESS_DENIED);
                assert_eq!(response.as_str(), "502 STARTTLS not supported\r\n");
            }
        }
    }

    #[test]
    fn compress_is_rejected_without_forwarding_in_any_routing_mode() {
        let request = RequestContext::parse(b"COMPRESS DEFLATE\r\n").expect("valid command");
        assert_eq!(request.kind(), RequestKind::Compress);
        assert_eq!(request.route_class(), RequestRouteClass::Reject);

        for routing_mode in [
            crate::config::RoutingMode::PerCommand,
            crate::config::RoutingMode::Hybrid,
            crate::config::RoutingMode::Stateful,
        ] {
            let plan = CommandHandler::classify_request(
                &request,
                AuthenticationAccess::Authenticated,
                routing_mode,
            );
            let CommandPlan::Reject(response) = plan else {
                panic!("COMPRESS must be rejected in {routing_mode:?}: {plan:?}");
            };
            assert_eq!(response.status().as_u16(), 500);
            assert_eq!(response.to_string(), "500 COMPRESS not supported\r\n");
        }
    }

    #[test]
    fn mode_reader_is_local_201_before_auth_and_502_after_auth() {
        let modes = [
            crate::config::RoutingMode::PerCommand,
            crate::config::RoutingMode::Hybrid,
            crate::config::RoutingMode::Stateful,
        ];
        for auth_access in [
            AuthenticationAccess::Required,
            AuthenticationAccess::Unrestricted,
        ] {
            for routing_mode in modes {
                assert_eq!(
                    classify_as("MODE READER", auth_access, routing_mode),
                    CommandAction::Reject(
                        if routing_mode == crate::config::RoutingMode::PerCommand {
                            MODE_READER_UNAVAILABLE
                        } else {
                            MODE_READER_ACCEPTED
                        }
                    )
                );
            }
        }
        for routing_mode in modes {
            assert_eq!(
                classify_as(
                    "MODE READER",
                    AuthenticationAccess::Authenticated,
                    routing_mode
                ),
                CommandAction::Reject(MODE_READER_AFTER_AUTH),
                "MODE READER after authentication must be 502 in {routing_mode:?}"
            );
        }
        assert_eq!(
            classify_as(
                "mode reader",
                AuthenticationAccess::Required,
                crate::config::RoutingMode::PerCommand
            ),
            CommandAction::Reject(MODE_READER_UNAVAILABLE),
            "MODE is case-insensitive"
        );
    }

    #[test]
    fn mode_stream_and_malformed_mode_are_local_errors() {
        for auth_access in [
            AuthenticationAccess::Required,
            AuthenticationAccess::Authenticated,
            AuthenticationAccess::Unrestricted,
        ] {
            assert_eq!(
                classify_as(
                    "MODE STREAM",
                    auth_access,
                    crate::config::RoutingMode::PerCommand
                ),
                CommandAction::Reject(MODE_STREAM_UNSUPPORTED),
                "MODE STREAM is unimplemented transit and must be 500"
            );
        }
        for command in ["MODE", "MODE COMPRESS", "MODE READER EXTRA"] {
            assert_eq!(
                classify_as(
                    command,
                    AuthenticationAccess::Required,
                    crate::config::RoutingMode::PerCommand
                ),
                CommandAction::Reject(COMMAND_SYNTAX_REJECT),
                "malformed MODE must be 501: {command:?}"
            );
        }
    }

    #[test]
    fn command_argument_validation_selects_syntax_or_support_codes() {
        assert_eq!(classify("QUIT"), CommandAction::Forward);
        assert_eq!(
            classify("QUIT extra"),
            CommandAction::Reject(COMMAND_SYNTAX_REJECT)
        );

        assert_eq!(classify("POST"), CommandAction::Reject(POST_REJECT));
        assert_eq!(
            classify("POST extra"),
            CommandAction::Reject(COMMAND_SYNTAX_REJECT)
        );

        assert_eq!(classify("STARTTLS"), CommandAction::Reject(STARTTLS_REJECT));
        assert_eq!(
            classify("STARTTLS extra"),
            CommandAction::Reject(COMMAND_SYNTAX_REJECT)
        );

        assert_eq!(
            classify("COMPRESS"),
            CommandAction::Reject(COMMAND_SYNTAX_REJECT)
        );
        assert_eq!(
            classify("COMPRESS DEFLATE"),
            CommandAction::Reject(COMPRESS_UNSUPPORTED)
        );
        assert_eq!(
            classify("COMPRESS GZIP"),
            CommandAction::Reject(COMPRESS_UNSUPPORTED)
        );
        assert_eq!(
            classify("COMPRESS DEFLATE EXTRA"),
            CommandAction::Reject(COMMAND_SYNTAX_REJECT)
        );
        assert_eq!(
            classify("XFEATURE COMPRESS GZIP"),
            CommandAction::Reject(TRANSPORT_REJECT),
            "XFEATURE COMPRESS remains a transport-changing rejection"
        );
    }

    #[test]
    fn transit_commands_are_unimplemented_not_unsupported() {
        for command in ["IHAVE <a@b>", "CHECK <a@b>"] {
            assert_eq!(
                classify(command),
                CommandAction::Reject(TRANSIT_REJECT),
                "{command} must be 500"
            );
        }
        assert_eq!(
            classify("TAKETHIS <a@b>"),
            CommandAction::Reject(TAKETHIS_REJECT)
        );
        assert_eq!(TAKETHIS_REJECT.as_str(), "500 TAKETHIS not supported\r\n");
    }

    #[test]
    fn non_utf8_auth_arguments_are_credentials_not_syntax_errors() {
        assert!(matches!(
            classify_bytes(b"AUTHINFO USER \xff\r\n"),
            CommandAction::InterceptAuth(AuthAction::RequestPasswordBytes(bytes)) if bytes == b"\xff"
        ));
        assert!(matches!(
            classify_bytes(b"AUTHINFO PASS \xff\xfe\r\n"),
            CommandAction::InterceptAuth(AuthAction::ValidateAndRespondBytes { password })
                if password == b"\xff\xfe"
        ));
    }

    #[test]
    fn authinfo_preserves_trailing_and_unicode_spaces() {
        assert!(matches!(
            classify("AUTHINFO USER alice  \r\n"),
            CommandAction::InterceptAuth(AuthAction::RequestPassword(username)) if username == "alice  "
        ));
        assert!(matches!(
            classify("AUTHINFO USER ali\u{00A0}ce\r\n"),
            CommandAction::InterceptAuth(AuthAction::RequestPassword(username)) if username == "ali\u{00A0}ce"
        ));
        assert!(matches!(
            classify("AUTHINFO PASS secret\u{00A0}\r\n"),
            CommandAction::InterceptAuth(AuthAction::ValidateAndRespond { password }) if password == "secret\u{00A0}"
        ));
    }

    /// Bug 2 regression test: RFC 4643 §2.3.1 — AUTHINFO is case-insensitive.
    ///
    /// Before fix: the username/password extractor only stripped exact "AUTHINFO USER" or
    /// "authinfo user" prefixes, so mixed-case commands (e.g. "Authinfo User foo") classified
    /// correctly but returned an empty username.
    #[test]
    fn test_mixed_case_authinfo_extraction() {
        // "Authinfo User" — Titlecase keyword, Titlecase subcommand
        let action = classify("Authinfo User testuser");
        assert!(
            matches!(
                action,
                CommandAction::InterceptAuth(AuthAction::RequestPassword(u)) if u == "testuser"
            ),
            "Expected username 'testuser', got: {action:?}"
        );

        // "AUTHINFO user" — uppercase keyword, lowercase subcommand
        let action = classify("AUTHINFO user anotheruser");
        assert!(
            matches!(
                action,
                CommandAction::InterceptAuth(AuthAction::RequestPassword(u)) if u == "anotheruser"
            ),
            "Expected username 'anotheruser', got: {action:?}"
        );

        // "aUtHiNfO pAsS" — fully mixed case
        let action = classify("aUtHiNfO pAsS mypassword");
        assert!(
            matches!(
                action,
                CommandAction::InterceptAuth(AuthAction::ValidateAndRespond { password: p }) if p == "mypassword"
            ),
            "Expected password 'mypassword', got: {action:?}"
        );

        // "Authinfo Pass" — Titlecase keyword + Titlecase subcommand
        let action = classify("Authinfo Pass s3cr3t");
        assert!(
            matches!(
                action,
                CommandAction::InterceptAuth(AuthAction::ValidateAndRespond { password: p }) if p == "s3cr3t"
            ),
            "Expected password 's3cr3t', got: {action:?}"
        );
    }

    #[test]
    fn test_case_insensitive_handling() {
        // Test that command handling is case-insensitive
        assert_eq!(classify("list"), CommandAction::Forward);
        assert_eq!(classify("LiSt"), CommandAction::Forward);
        assert_eq!(classify("QUIT"), CommandAction::Forward);
        assert_eq!(classify("quit"), CommandAction::Forward);
    }

    #[test]
    fn test_empty_command() {
        // Empty command is not a valid typed request and falls into stateful fallback.
        let action = classify("");
        assert!(matches!(action, CommandAction::Reject(_)));
    }

    #[test]
    fn test_whitespace_handling() {
        // Leading whitespace is invalid at the typed request boundary.
        let action = classify("  LIST");
        assert!(matches!(action, CommandAction::Reject(_)));

        // Command with trailing whitespace
        assert!(RequestContext::parse(b"LIST  ").is_none());

        // Auth command preserves trailing SP/TAB per RFC 4643 §3.1.
        let action = classify("AUTHINFO USER test  ");
        assert!(matches!(
            action,
            CommandAction::InterceptAuth(AuthAction::RequestPassword(username)) if username == "test  "
        ));
    }

    #[test]
    fn test_malformed_auth_commands() {
        // AUTHINFO without subcommand is intercepted as an AUTHINFO syntax error.
        let action = classify("AUTHINFO");
        assert!(matches!(
            action,
            CommandAction::InterceptAuth(AuthAction::UnknownSubcommand)
        ));

        // AUTHINFO with unknown subcommand — intercepted so auth state can be checked first.
        // Returns 501 if not authenticated, 502 if already authenticated (RFC 4643 §2.3.1/§2.2).
        let action = classify("AUTHINFO INVALID");
        assert!(
            matches!(
                action,
                CommandAction::InterceptAuth(AuthAction::UnknownSubcommand)
            ),
            "Unknown AUTHINFO subcommand must produce InterceptAuth(UnknownSubcommand), got: {action:?}"
        );
    }

    #[test]
    fn test_auth_commands_without_arguments() {
        // AUTHINFO USER without username must reject with 501 syntax error without mutating state
        let action = classify("AUTHINFO USER");
        assert!(matches!(
            action,
            CommandAction::InterceptAuth(AuthAction::UnknownSubcommand)
        ));

        // AUTHINFO PASS without password must reject with 501 syntax error without mutating state
        let action = classify("AUTHINFO PASS");
        assert!(matches!(
            action,
            CommandAction::InterceptAuth(AuthAction::UnknownSubcommand)
        ));
    }

    #[test]
    fn test_article_commands_with_newlines() {
        // Command with CRLF
        let action = classify("ARTICLE <msg@test.com>\r\n");
        assert_eq!(action, CommandAction::Forward);

        // Command with bare LF is rejected per RFC 3977 §3.1.
        let action = classify("LIST\n");
        assert!(matches!(action, CommandAction::Reject(_)));
    }

    #[test]
    fn test_very_long_commands() {
        // Oversized requests are rejected before stateless routing.
        let long_cmd = format!("LIST {}", "A".repeat(10000));
        assert!(matches!(classify(&long_cmd), CommandAction::Reject(_)));

        // Very long GROUP name (stateful)
        let long_group = format!("GROUP {}", "alt.".repeat(1000));
        match classify(&long_group) {
            CommandAction::Reject(_) => {} // Expected
            other => panic!("Expected Reject for long GROUP, got {other:?}"),
        }
    }

    #[test]
    fn test_command_action_equality() {
        // Test that CommandAction implements PartialEq correctly
        assert_eq!(CommandAction::Forward, CommandAction::Forward);
        assert_eq!(
            CommandAction::InterceptAuth(AuthAction::RequestPassword("test")),
            CommandAction::InterceptAuth(AuthAction::RequestPassword("test"))
        );

        // Test inequality
        assert_ne!(
            CommandAction::InterceptAuth(AuthAction::RequestPassword("user1")),
            CommandAction::InterceptAuth(AuthAction::ValidateAndRespond { password: "pass1" })
        );
    }

    #[test]
    fn test_reject_messages() {
        // Verify reject messages are informative
        assert!(
            matches!(
                classify("GROUP alt.test"),
                CommandAction::Reject(msg) if !msg.is_empty() && msg.len() > 10
            ),
            "Expected Reject with meaningful message"
        );
    }

    #[test]
    fn test_unknown_commands_rejected() {
        // Unknown extension commands in per-command routing cannot be multiplexed.
        let unknown_commands = ["INVALIDCOMMAND", "XYZABC", "RANDOM DATA", "12345"];

        assert!(
            unknown_commands.iter().all(|cmd| {
                matches!(classify(cmd), CommandAction::Reject(UNKNOWN_COMMAND_REJECT))
            }),
            "All unknown commands should be rejected with 500 from per-command routing"
        );
    }

    #[test]
    fn test_non_routable_commands_rejected() {
        // POST must return 440 per RFC 3977 §6.3.1 (posting not permitted)
        assert!(
            matches!(
                classify("POST"),
                CommandAction::Reject(msg) if msg.starts_with("440")
            ),
            "POST must return 440 (Posting not permitted), got: {:?}",
            classify("POST")
        );

        // Unimplemented transit commands are reported as unrecognized (500).
        assert!(
            matches!(
                classify("IHAVE <test@example.com>"),
                CommandAction::Reject(msg) if msg.status().as_u16() == 500
            ),
            "Expected 500 Reject for IHAVE"
        );

        // NEWGROUPS/NEWNEWS are stateless (RFC 3977 §7.3-7.4) — forwarded, not rejected
        assert_eq!(
            classify("NEWGROUPS 20240101 000000 GMT"),
            CommandAction::Forward,
            "NEWGROUPS should be forwarded as stateless"
        );
        assert_eq!(
            classify("NEWNEWS * 20240101 000000 GMT"),
            CommandAction::Forward,
            "NEWNEWS should be forwarded as stateless"
        );
    }

    #[test]
    fn test_reject_message_content() {
        // Verify different reject messages for different command types
        let CommandAction::Reject(stateful_reject) = classify("GROUP alt.test") else {
            panic!("Expected Reject")
        };

        let CommandAction::Reject(post_reject) = classify("POST") else {
            panic!("Expected Reject")
        };

        let CommandAction::Reject(ihave_reject) = classify("IHAVE <x@y>") else {
            panic!("Expected Reject")
        };

        // Stateful commands rejected with per-command-mode message
        assert!(stateful_reject.contains("stateless"));
        // POST rejected with RFC 3977 §6.3.1 440 response
        assert!(post_reject.starts_with("440"));
        assert!(
            post_reject.to_lowercase().contains("posting")
                || post_reject.to_lowercase().contains("permitted")
        );
        // IHAVE rejected as an unimplemented transit command
        assert!(ihave_reject.status().as_u16() == 500);
        assert!(ihave_reject.to_lowercase().contains("transit"));
        // All rejections are distinct
        assert_ne!(stateful_reject, post_reject);
        assert_ne!(stateful_reject, ihave_reject);
        assert_ne!(post_reject, ihave_reject);
    }

    #[test]
    fn test_reject_response_format() {
        // RFC 3977 Section 3.1: Response format is "xyz text\r\n"
        // https://www.rfc-editor.org/rfc/rfc3977.html#section-3.1

        let CommandAction::Reject(response) = classify("GROUP alt.test") else {
            panic!("Expected Reject")
        };

        // Must start with 3-digit status code followed by a space
        let status_prefix: String = response.chars().take(3).collect();
        assert_eq!(status_prefix.len(), 3, "Response too short");
        assert!(
            status_prefix.chars().all(|c| c.is_ascii_digit()),
            "First 3 chars must be digits, got: {status_prefix}",
        );

        // Must have space after status code
        assert_eq!(
            response.chars().nth(3),
            Some(' '),
            "Must have space after status code"
        );

        // Must end with CRLF
        assert!(response.ends_with("\r\n"), "Response must end with CRLF");

        // Status code must be 503 (Feature not supported)
        // RFC 3977 §3.2.1: 503 = "Feature not supported" is correct for commands the
        // proxy structurally cannot support (e.g. stateful commands in per-command mode)
        assert!(
            response.starts_with("503 "),
            "Expected 503 status code, got: {response}"
        );
    }

    #[test]
    fn test_all_reject_responses_are_valid_nntp() {
        // Test all commands that produce Reject responses
        let reject_commands = vec![
            "GROUP alt.test",
            "NEXT",
            "LAST",
            "POST",
            "IHAVE <test@example.com>",
        ];

        for cmd in reject_commands {
            let CommandAction::Reject(response) = classify(cmd) else {
                panic!("Expected Reject for command: {cmd}");
            };

            // All must be valid NNTP format
            assert!(
                response.len() >= 5,
                "Response too short for {cmd}: {response}"
            );
            assert!(
                response.starts_with(|c: char| c.is_ascii_digit()),
                "Must start with digit for {cmd}: {response}"
            );
            assert!(
                response.ends_with("\r\n"),
                "Must end with CRLF for {cmd}: {response}"
            );
            assert!(
                response.contains(' '),
                "Must have space separator for {cmd}: {response}"
            );
        }
    }

    #[test]
    fn test_503_status_code_usage() {
        // RFC 3977 §3.2.1: 503 is "Feature not supported"
        // Correct for commands the proxy structurally cannot support
        // (e.g. stateful GROUP in per-command mode, or transit-only IHAVE)

        // Commands that require state the per-command path does not hold use 503.
        let CommandAction::Reject(response) = classify("GROUP alt.test") else {
            panic!("Expected Reject");
        };
        assert!(
            response.starts_with("503 "),
            "Unsupported stateful commands should return 503, got: {response}"
        );

        // POST uses 440 per RFC 3977 §6.3.1 (posting not permitted)
        let CommandAction::Reject(response) = classify("POST") else {
            panic!("Expected Reject");
        };
        assert!(
            response.starts_with("440 "),
            "POST must return 440 (posting not permitted), got: {response}"
        );

        // IHAVE uses 500 (unimplemented transit command)
        let CommandAction::Reject(response) = classify("IHAVE <x@y>") else {
            panic!("Expected Reject");
        };
        assert!(
            response.status().as_u16() == 500,
            "IHAVE should return 500, got: {response}"
        );
    }

    #[test]
    fn reject_actions_expose_typed_status_codes() {
        let CommandAction::Reject(response) = classify("GROUP alt.test") else {
            panic!("Expected Reject");
        };
        assert_eq!(response.status().as_u16(), 503);

        let CommandAction::Reject(response) = classify("POST") else {
            panic!("Expected Reject");
        };
        assert_eq!(response.status().as_u16(), 440);
    }

    #[test]
    #[should_panic]
    fn reject_response_rejects_mismatched_wire_status() {
        let _ = RejectResponse::new(StatusCode::new(501), "502 Wrong status\r\n");
    }

    #[test]
    fn test_response_messages_are_descriptive() {
        // Responses should explain why the command is rejected
        let CommandAction::Reject(stateful) = classify("GROUP alt.test") else {
            panic!("Expected Reject");
        };
        assert!(
            stateful.to_lowercase().contains("stateless")
                || stateful.to_lowercase().contains("mode"),
            "Should explain per-command mode restriction: {stateful}"
        );

        let CommandAction::Reject(post) = classify("POST") else {
            panic!("Expected Reject");
        };
        assert!(
            post.to_lowercase().contains("posting") || post.to_lowercase().contains("permitted"),
            "POST rejection should mention posting or permitted: {post}"
        );
    }
}
