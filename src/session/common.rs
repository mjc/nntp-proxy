//! Common utilities shared across handler modules

use crate::auth::AuthHandler;
use crate::command::{AuthAction, AuthenticationAccess, CommandHandler, CommandPlan};
use crate::protocol::{RequestContext, RequestKind, RequestResponseMetadata, StatusCode, codes};
use crate::session::{AuthReducerResult, ClientAuthEvent, ClientAuthState};
use crate::types::BackendToClientBytes;

use anyhow::Result;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

/// Result of handling an auth command
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthResult {
    /// Authentication succeeded
    Authenticated {
        bytes: BackendToClientBytes,
        response: RequestResponseMetadata,
    },
    /// Authentication failed or not required yet
    NotAuthenticated {
        bytes: BackendToClientBytes,
        response: RequestResponseMetadata,
    },
}

impl AuthResult {
    #[must_use]
    pub const fn bytes_written(self) -> BackendToClientBytes {
        match self {
            Self::Authenticated { bytes, .. } | Self::NotAuthenticated { bytes, .. } => bytes,
        }
    }

    #[must_use]
    pub(crate) const fn response_metadata(self) -> RequestResponseMetadata {
        match self {
            Self::Authenticated { response, .. } | Self::NotAuthenticated { response, .. } => {
                response
            }
        }
    }
}

/// Result of checking for QUIT command
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuitStatus {
    /// QUIT command was detected and response sent (contains bytes written)
    Quit(BackendToClientBytes),
    /// Not a QUIT command
    Continue,
}

/// Pure local decision for an `AUTHINFO` command before client I/O occurs.
pub(crate) struct LocalAuthDecision {
    pub(crate) response: &'static [u8],
    pub(crate) response_metadata: RequestResponseMetadata,
    pub(crate) next_state: Option<ClientAuthState>,
    pub(crate) authenticated: bool,
}

/// Response returned for `AUTHINFO` when client authentication is disabled (RFC 4643 §2.2).
const AUTH_NOT_SUPPORTED: &[u8] = b"502 Authentication not supported\r\n";

/// Evaluate one `AUTHINFO` command against the session's auth state without performing I/O.
pub(crate) fn decide_auth_command(
    auth_handler: &AuthHandler,
    auth_action: AuthAction<'_>,
    auth_username: &ClientAuthState,
    auth_state: &crate::session::AuthState,
) -> Result<LocalAuthDecision> {
    decide_auth_command_with_status(
        auth_handler,
        auth_action,
        auth_username,
        auth_state.is_authenticated(),
    )
}

/// Evaluate one `AUTHINFO` command given an already-resolved authentication flag.
pub(crate) fn decide_auth_command_with_status(
    auth_handler: &AuthHandler,
    auth_action: AuthAction<'_>,
    auth_username: &ClientAuthState,
    is_authenticated: bool,
) -> Result<LocalAuthDecision> {
    // RFC 4643 §2.2: When authentication is unavailable (disabled), reject AUTHINFO with 502.
    if !auth_handler.is_enabled() {
        return Ok(LocalAuthDecision {
            response: AUTH_NOT_SUPPORTED,
            response_metadata: local_response_metadata(codes::ACCESS_DENIED, AUTH_NOT_SUPPORTED),
            next_state: None,
            authenticated: false,
        });
    }

    // RFC 4643 §2.2: Once a client has successfully authenticated, any subsequent
    // AUTHINFO command must be rejected with 502.
    if is_authenticated {
        use crate::protocol::AUTH_ALREADY_AUTHENTICATED;
        return Ok(LocalAuthDecision {
            response: AUTH_ALREADY_AUTHENTICATED,
            response_metadata: local_response_metadata(
                codes::ACCESS_DENIED,
                AUTH_ALREADY_AUTHENTICATED,
            ),
            next_state: None,
            authenticated: false,
        });
    }

    let reducer_event = match auth_action {
        AuthAction::RequestPassword(username) => {
            ClientAuthEvent::User(crate::types::Username::try_new(username.to_owned())?)
        }
        // A non-UTF-8 username can never match a configured UTF-8 account.
        AuthAction::RequestPasswordBytes(_) => {
            let result = if auth_username.is_none() {
                AuthReducerResult::Rejected
            } else {
                AuthReducerResult::OutOfSequence
            };
            let (response, response_metadata) = auth_response(result);
            return Ok(LocalAuthDecision {
                response,
                response_metadata,
                next_state: None,
                authenticated: false,
            });
        }
        AuthAction::ValidateAndRespond { password } => ClientAuthEvent::Password {
            bytes: password.as_bytes().to_vec(),
        },
        AuthAction::ValidateAndRespondBytes { password } => ClientAuthEvent::Password {
            bytes: password.to_vec(),
        },
        AuthAction::UnknownSubcommand => ClientAuthEvent::Unknown,
    };

    let credentials_valid = match &reducer_event {
        ClientAuthEvent::Password { bytes } => auth_username
            .username()
            .is_some_and(|username| auth_handler.validate_credentials_bytes(username, bytes)),
        ClientAuthEvent::User(_) | ClientAuthEvent::Unknown => false,
    };
    let decision = auth_username
        .clone()
        .decide(reducer_event, credentials_valid);
    let reducer_result = decision.result();
    let (response, response_metadata) = auth_response(reducer_result);
    let (next_state, _) = decision.into_parts();
    let authenticated = match reducer_result {
        AuthReducerResult::Accepted => true,
        AuthReducerResult::PasswordRequired
        | AuthReducerResult::Rejected
        | AuthReducerResult::OutOfSequence
        | AuthReducerResult::AlreadyAuthenticated
        | AuthReducerResult::Unknown => false,
    };

    Ok(LocalAuthDecision {
        response,
        response_metadata,
        next_state: Some(next_state),
        authenticated,
    })
}

/// Handle AUTHINFO command and update auth state
pub async fn handle_auth_command<W>(
    auth_handler: &Arc<AuthHandler>,
    auth_action: AuthAction<'_>,
    client_write: &mut W,
    auth_username: &mut ClientAuthState,
    auth_state: &crate::session::AuthState,
) -> Result<AuthResult>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let decision = decide_auth_command(auth_handler, auth_action, auth_username, auth_state)?;

    // Commit the reducer state only after the wire response is accepted by the
    // client writer, so a failed write cannot publish an auth transition.
    client_write.write_all(decision.response).await?;
    if let Some(next_state) = decision.next_state {
        *auth_username = next_state;
    }

    let bytes = BackendToClientBytes::new(decision.response.len() as u64);

    Ok(if decision.authenticated {
        AuthResult::Authenticated {
            bytes,
            response: decision.response_metadata,
        }
    } else {
        AuthResult::NotAuthenticated {
            bytes,
            response: decision.response_metadata,
        }
    })
}

fn local_response_metadata(status: u16, response: &[u8]) -> RequestResponseMetadata {
    RequestResponseMetadata::new(StatusCode::new(status), response.len().into())
}

fn auth_response(result: AuthReducerResult) -> (&'static [u8], RequestResponseMetadata) {
    let (status, response) = match result {
        AuthReducerResult::PasswordRequired => {
            (codes::PASSWORD_REQUIRED, crate::protocol::AUTH_REQUIRED)
        }
        AuthReducerResult::Accepted => (codes::AUTH_ACCEPTED, crate::protocol::AUTH_ACCEPTED),
        AuthReducerResult::Rejected => (codes::AUTH_REJECTED, crate::protocol::AUTH_FAILED),
        AuthReducerResult::OutOfSequence => (
            codes::AUTH_OUT_OF_SEQUENCE,
            crate::protocol::AUTH_OUT_OF_SEQUENCE,
        ),
        AuthReducerResult::AlreadyAuthenticated => (
            codes::ACCESS_DENIED,
            crate::protocol::AUTH_ALREADY_AUTHENTICATED,
        ),
        AuthReducerResult::Unknown => (
            codes::COMMAND_SYNTAX_ERROR,
            crate::protocol::AUTH_UNKNOWN_SUBCOMMAND,
        ),
    };
    (response, local_response_metadata(status, response))
}

/// Check if command is QUIT and send closing response
pub async fn handle_quit_command<W>(
    request: &RequestContext,
    client_write: &mut W,
) -> Result<QuitStatus>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    if request.kind() == RequestKind::Quit && request.args().is_empty() {
        use crate::protocol::CONNECTION_CLOSING;

        client_write
            .write_all(CONNECTION_CLOSING)
            .await
            .inspect_err(|e| {
                tracing::debug!("Failed to write CONNECTION_CLOSING: {}", e);
            })?;

        let bytes = BackendToClientBytes::new(CONNECTION_CLOSING.len() as u64);
        Ok(QuitStatus::Quit(bytes))
    } else {
        Ok(QuitStatus::Continue)
    }
}

/// Handle successful authentication with all side effects
///
/// Moves the session's live user gauge from anonymous to the authenticated
/// user, then records connection stats for aggregation.
#[allow(clippy::needless_pass_by_value)] // The owned username is consumed as part of session state updates.
pub fn on_authentication_success(
    client_id: crate::types::ClientId,
    client_addr: impl std::fmt::Display,
    username: Option<String>,
    routing_mode: crate::config::RoutingMode,
    connection_stats: Option<&crate::metrics::ConnectionStatsAggregator>,
    set_username_fn: impl FnOnce(String) -> crate::session::AuthenticationTransition,
) {
    use tracing::debug;

    debug!(
        client_id = %client_id,
        authenticated = username.is_some(),
        "Client {} authentication succeeded",
        client_addr
    );

    let Some(username) = username else {
        if let Some(stats) = connection_stats {
            stats.record_session_connection(client_id, None, routing_mode.short_name());
        }
        debug!(
            client_id = %client_id,
            "Client {} authenticated without a username; keeping anonymous user gauge",
            client_addr
        );
        return;
    };

    let transition = set_username_fn(username.clone());

    // Record connection for aggregation (after auth so we have username)
    if let Some(stats) = connection_stats {
        stats.record_session_connection(
            client_id,
            Some(username.as_str()),
            routing_mode.short_name(),
        );
    }

    if transition.is_new() {
        debug!(
            client_id = %client_id,
            "Client {} moved connection to authenticated user gauge",
            client_addr
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_auth_command_rejects_authinfo_when_disabled() {
        let handler = AuthHandler::new(None, None).unwrap();
        let auth_state = crate::session::AuthState::new();
        let current = ClientAuthState::anonymous();

        for action in [
            AuthAction::RequestPassword("alice"),
            AuthAction::ValidateAndRespond { password: "secret" },
            AuthAction::UnknownSubcommand,
        ] {
            let decision = decide_auth_command(&handler, action, &current, &auth_state).unwrap();
            assert_eq!(decision.response, AUTH_NOT_SUPPORTED);
            assert_eq!(
                decision.response_metadata.status(),
                StatusCode::new(codes::ACCESS_DENIED)
            );
            assert_eq!(decision.next_state, None);
            assert!(!decision.authenticated);
        }
    }

    #[test]
    fn decide_auth_command_enforces_sequence_and_clears_username_on_reject() {
        let handler =
            AuthHandler::new(Some("alice".to_string()), Some("secret".to_string())).unwrap();
        let auth_state = crate::session::AuthState::new();
        let anon = ClientAuthState::anonymous();

        let user_decision = decide_auth_command(
            &handler,
            AuthAction::RequestPassword("alice"),
            &anon,
            &auth_state,
        )
        .unwrap();
        assert_eq!(user_decision.response, crate::protocol::AUTH_REQUIRED);
        assert!(!user_decision.authenticated);
        let awaiting = user_decision.next_state.unwrap();

        let dup_user = decide_auth_command(
            &handler,
            AuthAction::RequestPassword("bob"),
            &awaiting,
            &auth_state,
        )
        .unwrap();
        assert_eq!(dup_user.response, crate::protocol::AUTH_OUT_OF_SEQUENCE);
        assert_eq!(dup_user.next_state, Some(awaiting.clone()));
        assert!(!dup_user.authenticated);

        let bad_pass = decide_auth_command(
            &handler,
            AuthAction::ValidateAndRespond { password: "wrong" },
            &awaiting,
            &auth_state,
        )
        .unwrap();
        assert_eq!(bad_pass.response, crate::protocol::AUTH_FAILED);
        assert_eq!(bad_pass.next_state, Some(ClientAuthState::Anonymous));
        assert!(!bad_pass.authenticated);

        let retry_pass = decide_auth_command(
            &handler,
            AuthAction::ValidateAndRespond { password: "secret" },
            bad_pass.next_state.as_ref().unwrap(),
            &auth_state,
        )
        .unwrap();
        assert_eq!(retry_pass.response, crate::protocol::AUTH_OUT_OF_SEQUENCE);
        assert!(!retry_pass.authenticated);
    }

    #[test]
    fn test_auth_result_equality() {
        let response = crate::protocol::RequestResponseMetadata::new(
            crate::protocol::StatusCode::new(281),
            27_usize.into(),
        );
        let auth1 = AuthResult::Authenticated {
            bytes: BackendToClientBytes::new(100),
            response,
        };
        let auth2 = AuthResult::Authenticated {
            bytes: BackendToClientBytes::new(100),
            response,
        };
        let not_auth = AuthResult::NotAuthenticated {
            bytes: BackendToClientBytes::new(100),
            response,
        };

        assert_eq!(auth1, auth2);
        assert_ne!(auth1, not_auth);
        assert_eq!(auth1.bytes_written(), BackendToClientBytes::new(100));
        assert_eq!(auth1.response_metadata(), response);
    }

    #[test]
    fn test_quit_status_equality() {
        let quit1 = QuitStatus::Quit(BackendToClientBytes::new(50));
        let quit2 = QuitStatus::Quit(BackendToClientBytes::new(50));
        let cont = QuitStatus::Continue;

        assert_eq!(quit1, quit2);
        assert_ne!(quit1, cont);
    }

    #[tokio::test]
    async fn handle_quit_command_uses_typed_request_kind() {
        let request = RequestContext::parse(b"quit\r\n").expect("valid request line");
        let mut written = Vec::new();

        let status = handle_quit_command(&request, &mut written).await.unwrap();

        assert_eq!(
            status,
            QuitStatus::Quit(BackendToClientBytes::new(
                crate::protocol::CONNECTION_CLOSING.len() as u64
            ))
        );
        assert_eq!(written, crate::protocol::CONNECTION_CLOSING);
    }

    #[tokio::test]
    async fn handle_quit_command_ignores_non_quit_request_contexts() {
        let request = RequestContext::parse(b"HELP\r\n").expect("valid request line");
        let mut written = Vec::new();

        let status = handle_quit_command(&request, &mut written).await.unwrap();

        assert_eq!(status, QuitStatus::Continue);
        assert!(written.is_empty());
    }

    #[tokio::test]
    async fn handle_quit_command_requires_empty_arguments() {
        let request = RequestContext::parse(b"QUIT extra\r\n").expect("valid request line");
        let mut written = Vec::new();

        let status = handle_quit_command(&request, &mut written).await.unwrap();

        assert_eq!(status, QuitStatus::Continue);
        assert!(written.is_empty());
    }

    #[tokio::test]
    async fn handle_stateful_auth_check_delivers_mode_reader_before_auth() {
        let auth_handler = std::sync::Arc::new(AuthHandler::new(None, None).unwrap());
        let auth_state = crate::session::AuthState::new();
        let routing_mode = crate::config::RoutingMode::Stateful;
        let ctx = AuthCheckContext {
            client_id: crate::types::ClientId::new(),
            auth_handler: &auth_handler,
            auth_state: &auth_state,
            routing_mode: &routing_mode,
            connection_stats: None,
        };
        let request = RequestContext::parse(b"MODE READER\r\n").expect("valid request line");
        let mut state = ClientAuthState::anonymous();
        let mut written = Vec::new();

        let result = handle_stateful_auth_check(
            &request,
            &mut written,
            &mut state,
            &ctx,
            "127.0.0.1:119",
            |_| crate::session::AuthenticationTransition::AlreadyAuthenticated,
        )
        .await
        .unwrap();

        assert_eq!(written.as_slice(), b"201 Posting prohibited\r\n");
        assert!(matches!(result, AuthHandlerResult::Rejected { .. }));
        assert_eq!(state, ClientAuthState::Anonymous);
    }

    // =========================================================================
    // AuthHandlerResult tests
    // =========================================================================

    #[test]
    fn test_auth_handler_result_bytes_written() {
        let auth = AuthHandlerResult::Authenticated { bytes_written: 100 };
        assert_eq!(auth.bytes_written(), 100);

        let not_auth = AuthHandlerResult::NotAuthenticated { bytes_written: 50 };
        assert_eq!(not_auth.bytes_written(), 50);

        let rejected = AuthHandlerResult::Rejected { bytes_written: 25 };
        assert_eq!(rejected.bytes_written(), 25);
    }

    #[test]
    fn test_auth_handler_result_should_skip_further_checks() {
        let skip = AuthHandlerResult::Authenticated { bytes_written: 100 };
        assert!(skip.should_skip_further_checks());

        let not_auth = AuthHandlerResult::NotAuthenticated { bytes_written: 50 };
        assert!(!not_auth.should_skip_further_checks());

        let rejected = AuthHandlerResult::Rejected { bytes_written: 25 };
        assert!(!rejected.should_skip_further_checks());
    }

    #[derive(Clone)]
    struct TestLogBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    struct TestLogWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for TestLogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TestLogBuffer {
        type Writer = TestLogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            TestLogWriter(std::sync::Arc::clone(&self.0))
        }
    }

    #[test]
    fn on_authentication_success_redacts_username_in_standard_and_compact_logs() {
        let hostile_user = "hostile-client-user-token-9f2c1a";
        let client_id = crate::types::ClientId::new();
        let client_addr = "192.0.2.42:54321";

        for compact in [false, true] {
            let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured_user = std::sync::Arc::new(std::sync::Mutex::new(None));
            let captured_user_clone = std::sync::Arc::clone(&captured_user);
            let run = || {
                on_authentication_success(
                    client_id,
                    client_addr,
                    Some(hostile_user.to_string()),
                    crate::config::RoutingMode::PerCommand,
                    None,
                    move |u| {
                        *captured_user_clone
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(u);
                        crate::session::AuthenticationTransition::NewlyAuthenticated
                    },
                );
                on_authentication_success(
                    client_id,
                    client_addr,
                    None,
                    crate::config::RoutingMode::Stateful,
                    None,
                    |_| crate::session::AuthenticationTransition::AlreadyAuthenticated,
                );
            };

            if compact {
                let subscriber = tracing_subscriber::fmt()
                    .compact()
                    .with_ansi(false)
                    .with_max_level(tracing::Level::TRACE)
                    .with_writer(TestLogBuffer(std::sync::Arc::clone(&logs)))
                    .finish();
                tracing::subscriber::with_default(subscriber, run);
            } else {
                let subscriber = tracing_subscriber::fmt()
                    .with_ansi(false)
                    .with_max_level(tracing::Level::TRACE)
                    .with_writer(TestLogBuffer(std::sync::Arc::clone(&logs)))
                    .finish();
                tracing::subscriber::with_default(subscriber, run);
            }

            assert_eq!(
                captured_user
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_deref(),
                Some(hostile_user)
            );
            let output = String::from_utf8(
                logs.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            )
            .expect("captured tracing output should be valid UTF-8");
            assert!(
                !output.contains(hostile_user),
                "auth success log leaked username: {output}"
            );
            assert!(output.contains(client_addr), "{output}");
            assert!(output.contains("authenticated=true"), "{output}");
            assert!(output.contains("authenticated=false"), "{output}");
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]

        #[test]
        fn prop_on_authentication_success_redacts_arbitrary_usernames_in_logs(
            username in "clientuser-[a-zA-Z0-9_@.-]{6,24}",
            mode_idx in 0u8..3u8,
            compact in proptest::prelude::any::<bool>(),
        ) {
            let mode = match mode_idx {
                0 => crate::config::RoutingMode::PerCommand,
                1 => crate::config::RoutingMode::Stateful,
                _ => crate::config::RoutingMode::Hybrid,
            };
            let client_id = crate::types::ClientId::new();
            let client_addr = "192.0.2.99:41000";
            let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured_user = std::sync::Arc::new(std::sync::Mutex::new(None));
            let captured_clone = std::sync::Arc::clone(&captured_user);
            let username_for_call = username.clone();

            let run = move || {
                on_authentication_success(
                    client_id,
                    client_addr,
                    Some(username_for_call),
                    mode,
                    None,
                    move |u| {
                        *captured_clone
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(u);
                        crate::session::AuthenticationTransition::NewlyAuthenticated
                    },
                );
            };

            if compact {
                let subscriber = tracing_subscriber::fmt()
                    .compact()
                    .with_ansi(false)
                    .with_max_level(tracing::Level::TRACE)
                    .with_writer(TestLogBuffer(std::sync::Arc::clone(&logs)))
                    .finish();
                tracing::subscriber::with_default(subscriber, run);
            } else {
                let subscriber = tracing_subscriber::fmt()
                    .with_ansi(false)
                    .with_max_level(tracing::Level::TRACE)
                    .with_writer(TestLogBuffer(std::sync::Arc::clone(&logs)))
                    .finish();
                tracing::subscriber::with_default(subscriber, run);
            }

            let recorded = captured_user
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            proptest::prop_assert_eq!(recorded.as_deref(), Some(username.as_str()));
            let output = String::from_utf8(
                logs.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone(),
            )
            .expect("valid UTF-8 logs");
            proptest::prop_assert!(!output.contains(&username));
            proptest::prop_assert!(output.contains("authenticated=true"));
        }

        // Guards RFC 4643 state-machine & raw B-CHAR bugs:
        // - NBSP-only usernames used to be trimmed to empty and drop TCP with 0 bytes
        // - trailing spaces were trimmed so "alice  " aliased "alice"
        // - non-UTF-8 USER/PASS failed with 501 or disconnected instead of 481/482
        // - failed PASS left pending username set instead of resetting to Anonymous
        #[test]
        fn prop_decide_auth_command_matches_rfc4643_model(
            auth_enabled in proptest::prelude::any::<bool>(),
            configured_trailing in proptest::prelude::any::<bool>(),
            ops in proptest::collection::vec(0u8..8, 1..20),
        ) {
            let (cfg_user, cfg_pass) = if configured_trailing {
                ("alice ", "secret ")
            } else {
                ("alice", "secret")
            };
            let handler = if auth_enabled {
                AuthHandler::new(Some(cfg_user.to_string()), Some(cfg_pass.to_string())).unwrap()
            } else {
                AuthHandler::new(None, None).unwrap()
            };
            let mut state = ClientAuthState::anonymous();
            let mut model_user: Option<&str> = None;
            let mut model_authed = false;

            for op in ops {
                let action = match op {
                    0 => AuthAction::RequestPassword(cfg_user),
                    1 => AuthAction::RequestPassword("alice  "),
                    2 => AuthAction::RequestPassword("\u{00A0}"),
                    3 => AuthAction::RequestPasswordBytes(b"\xff"),
                    4 => AuthAction::ValidateAndRespond { password: cfg_pass },
                    5 => AuthAction::ValidateAndRespond { password: "wrong" },
                    6 => AuthAction::ValidateAndRespondBytes { password: b"\xff" },
                    _ => AuthAction::UnknownSubcommand,
                };
                let decision =
                    decide_auth_command_with_status(&handler, action, &state, model_authed)
                        .expect("AUTHINFO decision must never disconnect on valid wire bytes");

                let (exp_status, exp_auth) = if !auth_enabled || model_authed {
                    (codes::ACCESS_DENIED, false)
                } else {
                    match action {
                        AuthAction::RequestPassword(u) => {
                            if model_user.is_some() {
                                (codes::AUTH_OUT_OF_SEQUENCE, false)
                            } else {
                                model_user = Some(u);
                                (codes::PASSWORD_REQUIRED, false)
                            }
                        }
                        AuthAction::RequestPasswordBytes(_) => {
                            if model_user.is_some() {
                                (codes::AUTH_OUT_OF_SEQUENCE, false)
                            } else {
                                (codes::AUTH_REJECTED, false)
                            }
                        }
                        AuthAction::ValidateAndRespond { password } => match model_user {
                            None => (codes::AUTH_OUT_OF_SEQUENCE, false),
                            Some(u) if u == cfg_user && password == cfg_pass => {
                                model_authed = true;
                                (codes::AUTH_ACCEPTED, true)
                            }
                            Some(_) => {
                                model_user = None;
                                (codes::AUTH_REJECTED, false)
                            }
                        },
                        AuthAction::ValidateAndRespondBytes { .. } => match model_user {
                            None => (codes::AUTH_OUT_OF_SEQUENCE, false),
                            Some(_) => {
                                model_user = None;
                                (codes::AUTH_REJECTED, false)
                            }
                        },
                        AuthAction::UnknownSubcommand => (codes::COMMAND_SYNTAX_ERROR, false),
                    }
                };

                proptest::prop_assert_eq!(decision.response_metadata.status().as_u16(), exp_status);
                proptest::prop_assert_eq!(decision.authenticated, exp_auth);
                if let Some(next_state) = decision.next_state {
                    state = next_state;
                }
            }
        }
    }
}

// ============================================================================
// Session Loop Helpers
// ============================================================================

/// Result of handling an authentication command in a session loop
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthHandlerResult {
    /// Authentication succeeded, session can continue
    Authenticated { bytes_written: u64 },
    /// Authentication required but not yet complete
    NotAuthenticated { bytes_written: u64 },
    /// Command rejected
    Rejected { bytes_written: u64 },
}

impl AuthHandlerResult {
    /// Get the number of bytes written regardless of result type
    #[inline]
    pub const fn bytes_written(&self) -> u64 {
        match self {
            Self::Authenticated { bytes_written, .. }
            | Self::NotAuthenticated { bytes_written }
            | Self::Rejected { bytes_written } => *bytes_written,
        }
    }

    /// Check if should skip further auth checks
    #[inline]
    pub const fn should_skip_further_checks(&self) -> bool {
        matches!(self, Self::Authenticated { .. })
    }
}

/// Context for stateful authentication checks
///
/// Groups the session-level references needed by [`handle_stateful_auth_check`]
/// to keep its parameter list concise.
pub struct AuthCheckContext<'a> {
    pub client_id: crate::types::ClientId,
    pub auth_handler: &'a std::sync::Arc<crate::auth::AuthHandler>,
    pub auth_state: &'a crate::session::AuthState,
    pub routing_mode: &'a crate::config::RoutingMode,
    pub connection_stats: Option<&'a crate::metrics::ConnectionStatsAggregator>,
}

/// Handle authentication logic for a command in a stateful session
///
/// This encapsulates the common pattern of:
/// 1. Checking if authenticated
/// 2. Handling auth commands
/// 3. Rejecting non-auth commands when not authenticated
pub async fn handle_stateful_auth_check<W>(
    request: &crate::protocol::RequestContext,
    client_write: &mut W,
    auth_username: &mut ClientAuthState,
    ctx: &AuthCheckContext<'_>,
    client_addr: impl std::fmt::Display + Clone,
    set_username_fn: impl FnOnce(String) -> crate::session::AuthenticationTransition,
) -> anyhow::Result<AuthHandlerResult>
where
    W: AsyncWriteExt + Unpin,
{
    let plan = CommandHandler::classify_request(
        request,
        AuthenticationAccess::Required,
        *ctx.routing_mode,
    );
    match plan {
        CommandPlan::Reject(rejection) => {
            let wire = rejection.as_bytes();
            client_write.write_all(wire).await?;
            Ok(AuthHandlerResult::Rejected {
                bytes_written: wire.len() as u64,
            })
        }
        CommandPlan::Forward | CommandPlan::RequireAuth | CommandPlan::SwitchToStateful(_) => {
            // Reject all non-auth commands before authentication
            use crate::protocol::AUTH_REQUIRED_FOR_COMMAND;
            client_write.write_all(AUTH_REQUIRED_FOR_COMMAND).await?;
            Ok(AuthHandlerResult::Rejected {
                bytes_written: AUTH_REQUIRED_FOR_COMMAND.len() as u64,
            })
        }
        CommandPlan::InterceptCapabilities => {
            // RFC 4643 §3.1: CAPABILITIES must be accessible before authentication.
            // Auth is enabled and client is not yet authenticated → include AUTHINFO.
            let capabilities =
                crate::session::backend::capabilities_response(*ctx.routing_mode, true);
            client_write.write_all(capabilities).await?;
            Ok(AuthHandlerResult::Rejected {
                bytes_written: capabilities.len() as u64,
            })
        }
        CommandPlan::InterceptAuth(auth_action) => {
            let result = handle_auth_command(
                ctx.auth_handler,
                auth_action,
                client_write,
                auth_username,
                ctx.auth_state,
            )
            .await?;

            match result {
                AuthResult::Authenticated { bytes, .. } => {
                    on_authentication_success(
                        ctx.client_id,
                        client_addr,
                        auth_username.username().map(str::to_owned),
                        *ctx.routing_mode,
                        ctx.connection_stats,
                        set_username_fn,
                    );

                    Ok(AuthHandlerResult::Authenticated {
                        bytes_written: bytes.as_u64(),
                    })
                }
                AuthResult::NotAuthenticated { bytes, .. } => {
                    Ok(AuthHandlerResult::NotAuthenticated {
                        bytes_written: bytes.as_u64(),
                    })
                }
            }
        }
    }
}
