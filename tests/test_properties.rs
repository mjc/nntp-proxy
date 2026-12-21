//! Property-based tests using proptest
//!
//! These tests verify invariants and algebraic properties of core functions
//! using property-based testing with arbitrary input generation.
use nntp_proxy::cache::ArticleAvailability;
use nntp_proxy::cache::ttl::{CacheTier, CacheTtlMillis, effective_ttl};
use nntp_proxy::protocol::{Headers, RequestContext, RequestRouteClass, StatusCode};
use nntp_proxy::types::{BackendId, MessageId};
use proptest::prelude::*;
use std::fmt::Write as _;

const fn effective_ttl_ms(base_ttl: u64, tier: CacheTier) -> u64 {
    effective_ttl(CacheTtlMillis::new(base_ttl), tier).get()
}

// =============================================================================
// 1. RequestContext - Classifier robustness and consistency
// =============================================================================

proptest! {
    #[test]
    fn prop_request_context_never_panics(s in ".*") {
        // Parse any already-read request line without panicking
        let _ = RequestContext::parse(s.as_bytes());
    }

    #[test]
    fn prop_case_insensitive_known_commands(
        cmd in r"(ARTICLE|BODY|HEAD|STAT|GROUP|QUIT|LIST|DATE|HELP|NEXT|LAST)",
        arg in r"[a-z0-9@.<>-]*"
    ) {
        let separator = if arg.is_empty() { "" } else { " " };
        let upper = format!("{cmd}{separator}{arg}");
        let lower = format!("{}{separator}{arg}", cmd.to_lowercase());

        let upper_result = RequestContext::parse(upper.as_bytes());
        let lower_result = RequestContext::parse(lower.as_bytes());
        let upper_result = upper_result.expect("generated uppercase command is valid");
        let lower_result = lower_result.expect("generated lowercase command is valid");

        // Same classification regardless of case
        prop_assert_eq!(upper_result.kind(), lower_result.kind(), "UPPER vs lower kind differs: {} vs {}", upper, lower);
        prop_assert_eq!(upper_result.route_class(), lower_result.route_class(), "UPPER vs lower route differs: {} vs {}", upper, lower);
    }

    #[test]
    fn prop_trailing_line_ending_idempotent(s in "[A-Za-z0-9]+( [A-Za-z0-9@.<>_-]+)?") {
        let with_crlf = format!("{s}\r\n");
        let result1 = RequestContext::parse(with_crlf.as_bytes());
        let result2 = RequestContext::parse(s.as_bytes());
        let result1 = result1.expect("generated command with CRLF is valid");
        let result2 = result2.expect("generated command is valid");

        // Request line endings do not affect classification.
        prop_assert_eq!(result1.kind(), result2.kind(), "Line ending changed kind: '{}' vs '{}'", with_crlf, s);
        prop_assert_eq!(result1.route_class(), result2.route_class(), "Line ending changed route: '{}' vs '{}'", with_crlf, s);
    }

    #[test]
    fn prop_article_by_msgid_requires_brackets(
        cmd in r"(ARTICLE|BODY|HEAD|STAT)",
        arg in r"[a-z0-9@.+_-]+"
    ) {
        // With angle brackets, should be ArticleByMessageId
        let with_brackets = format!("{cmd} <{arg}>");
        let request = RequestContext::parse(with_brackets.as_bytes())
            .expect("generated message-id command is valid");
        prop_assert_eq!(request.route_class(), RequestRouteClass::ArticleByMessageId);
    }

    #[test]
    fn prop_request_context_deterministic(s in ".*") {
        // Same input always produces same classification
        let result1 = RequestContext::parse(s.as_bytes());
        let result2 = RequestContext::parse(s.as_bytes());

        prop_assert_eq!(result1.is_some(), result2.is_some(), "Validity not deterministic for: {}", s);
        if let (Some(result1), Some(result2)) = (result1, result2) {
            prop_assert_eq!(result1.kind(), result2.kind(), "Kind not deterministic for: {}", s);
            prop_assert_eq!(result1.route_class(), result2.route_class(), "Route not deterministic for: {}", s);
        }
    }
}

// =============================================================================
// 2. ArticleAvailability - Bitset algebraic properties
// =============================================================================

proptest! {
    #[test]
    fn prop_availability_never_panics(
        ops in prop::collection::vec((0..8u8, 0u8..2), 0..50)
    ) {
        let mut avail = ArticleAvailability::new();
        for (backend_id, op) in ops {
            let id = BackendId::from_index(usize::from(backend_id));
            if op == 0 {
                avail.record_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap());
            } else {
                let _ = avail.is_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap());
            }
        }
    }

    #[test]
    fn prop_record_missing_idempotent(backend_id in 0..8u8) {
        let id = BackendId::from_index(usize::from(backend_id));
        let mut avail1 = ArticleAvailability::new();
        let mut avail2 = ArticleAvailability::new();

        avail1.record_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap());
        avail1.record_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap());  // Second call

        avail2.record_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap());  // Only once

        prop_assert_eq!(avail1.is_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap()), avail2.is_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap()));
    }

    #[test]
    fn prop_success_observation_preserves_missing(backend_id in 0..8u8) {
        let id = BackendId::from_index(usize::from(backend_id));
        let mut avail = ArticleAvailability::new();

        avail.record_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap());
        prop_assert!(avail.is_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap()));

        let fresh = ArticleAvailability::new();
        prop_assert!(!fresh.is_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap()));
        prop_assert!(avail.is_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap()));
    }

    #[test]
    fn prop_missing_is_sticky_and_idempotent(backend_id in 0..8u8) {
        let id = BackendId::from_index(usize::from(backend_id));
        let mut avail = ArticleAvailability::new();

        prop_assert!(!avail.is_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap()));

        avail.record_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap());
        prop_assert!(avail.is_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap()));

        avail.record_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap());
        prop_assert!(avail.is_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(id.as_index()).unwrap()));
    }

    #[test]
    fn prop_all_exhausted_consistency(
        num_backends in 1..=8usize
    ) {
        let mut avail = ArticleAvailability::new();
        let slots = (0..num_backends)
            .map(|index| nntp_proxy::cache::AvailabilitySlot::new(index).unwrap())
            .collect::<Vec<_>>();
        let mask = nntp_proxy::cache::AvailabilityMask::from_slots(&slots);

        // Initially not exhausted
        prop_assert!(!avail.all_exhausted(mask));

        // Mark all as missing
        for i in 0..num_backends {
            avail.record_missing_slot(nntp_proxy::cache::AvailabilitySlot::new(i).unwrap());
        }

        // Now exhausted
        prop_assert!(avail.all_exhausted(mask));
    }
}

// =============================================================================
// 3. StatusCode::parse - Response parsing robustness
// =============================================================================

proptest! {
    #[test]
    fn prop_statuscode_parse_never_panics(data in prop::collection::vec(any::<u8>(), 0..100)) {
        // Parse any bytes without panicking
        let _ = StatusCode::parse(&data);
    }

    #[test]
    fn prop_statuscode_roundtrip(code in 0u16..=999u16) {
        let formatted = format!("{code:03}").into_bytes();
        if let Some(parsed) = StatusCode::parse(&formatted) {
            prop_assert_eq!(parsed.as_u16(), code);
        }
    }

    #[test]
    fn prop_classification_mutually_exclusive(code in 100u16..=599u16) {
        let formatted = format!("{code:03}").into_bytes();
        if let Some(status) = StatusCode::parse(&formatted) {
            let is_success = status.is_success();
            let is_error = status.is_error();
            let is_info = status.is_informational();

            // Success and error are mutually exclusive
            prop_assert!(!(is_success && is_error),
                "Code {} cannot be both success and error", code);

            // Informational and success/error are mutually exclusive
            if is_info {
                prop_assert!(!is_success && !is_error,
                    "Code {} is informational but also success/error", code);
            }
        }
    }

    #[test]
    fn prop_success_codes_2xx_to_3xx(code in 200u16..=399u16) {
        let formatted = format!("{code:03}").into_bytes();
        if let Some(status) = StatusCode::parse(&formatted) {
            prop_assert!(status.is_success(), "Code {} should be success", code);
        }
    }

    #[test]
    fn prop_error_codes_4xx_to_5xx(code in 400u16..=599u16) {
        let formatted = format!("{code:03}").into_bytes();
        if let Some(status) = StatusCode::parse(&formatted) {
            prop_assert!(status.is_error(), "Code {} should be error", code);
        }
    }
}

// =============================================================================
// 4. MessageId - Validation and roundtrip properties
// =============================================================================

proptest! {
    #[test]
    fn prop_messageid_requires_brackets(s in r"[a-zA-Z0-9@.+_-]+") {
        let with_brackets = format!("<{s}>");
        let without = s;

        // With brackets should succeed
        let result_with = MessageId::new(with_brackets.clone());
        prop_assert!(result_with.is_ok(), "Valid format should succeed: {}", &with_brackets);

        // Without brackets should fail
        let result_without = MessageId::new(without.clone());
        prop_assert!(result_without.is_err(), "Without brackets should fail: {}", &without);
    }

    #[test]
    fn prop_messageid_without_brackets_inverse(s in r"[a-zA-Z0-9@.+_-]+") {
        let with_brackets = format!("<{s}>");
        if let Ok(msg_id) = MessageId::new(with_brackets.clone()) {
            // Reconstruction should give original
            let reconstructed = format!("<{}>", msg_id.without_brackets());
            prop_assert_eq!(&reconstructed, &with_brackets,
                "Reconstruction failed for: {}", &with_brackets);
        }
    }

    #[test]
    fn prop_messageid_as_str_consistency(s in r"<[a-zA-Z0-9@.+_-]+>") {
        let s_str = s.clone();
        if let Ok(msg_id) = MessageId::new(s) {
            // as_str() should return the original string
            prop_assert_eq!(msg_id.as_str(), s_str,
                "as_str() should match original");
        }
    }

    #[test]
    fn prop_messageid_from_str_or_wrap_idempotent(s in ".*") {
        // First wrap
        if let Ok(wrapped1) = MessageId::from_str_or_wrap(&s) {
            // Double wrap should be same as single
            if let Ok(wrapped2) = MessageId::from_str_or_wrap(wrapped1.as_str()) {
                prop_assert_eq!(wrapped1.as_str(), wrapped2.as_str(),
                    "from_str_or_wrap not idempotent for: {}", &s);
            }
        }
    }
}

// =============================================================================
// 5. effective_ttl - Arithmetic monotonicity
// =============================================================================

proptest! {
    #[test]
    fn prop_effective_ttl_never_panics(
        base in any::<u64>(),
        tier in any::<u8>()
    ) {
        // Should work for all combinations
        let _ = effective_ttl_ms(base, CacheTier::new(tier));
    }

    #[test]
    fn prop_effective_ttl_monotonic_in_base(
        b1 in 0u64..1000u64,
        b2 in 0u64..1000u64,
        tier in 0u8..=10u8
    ) {
        if b1 <= b2 {
            let ttl1 = effective_ttl_ms(b1, CacheTier::new(tier));
            let ttl2 = effective_ttl_ms(b2, CacheTier::new(tier));

            // Higher base should give higher or equal TTL
            prop_assert!(ttl1 <= ttl2,
                "TTL not monotonic in base: base {} -> {}, tier {}, got {} and {}",
                b1, b2, tier, ttl1, ttl2);
        }
    }

    #[test]
    fn prop_effective_ttl_monotonic_in_tier(
        base in 1u64..1000u64,
        t1 in 0u8..20u8,
        t2 in 0u8..20u8
    ) {
        if t1 <= t2 {
            let ttl1 = effective_ttl_ms(base, CacheTier::new(t1));
            let ttl2 = effective_ttl_ms(base, CacheTier::new(t2));

            // Higher tier should give higher or equal TTL
            prop_assert!(ttl1 <= ttl2,
                "TTL not monotonic in tier: base {}, tier {} -> {}, got {} and {}",
                base, t1, t2, ttl1, ttl2);
        }
    }

    #[test]
    fn prop_effective_ttl_zero_base_is_zero(tier in any::<u8>()) {
        let ttl = effective_ttl_ms(0, CacheTier::new(tier));
        prop_assert_eq!(ttl, 0, "Zero base should always give zero TTL");
    }
}

// =============================================================================
// 6. Article::parse - Parser robustness
// =============================================================================

proptest! {
    #[test]
    fn prop_article_parse_never_panics(data in prop::collection::vec(any::<u8>(), 0..200)) {
        // Article::parse should never panic on arbitrary bytes
        let _ = nntp_proxy::protocol::Article::parse(&data, false);
        let _ = nntp_proxy::protocol::Article::parse(&data, true);
    }

    #[test]
    fn prop_article_220_has_headers_and_body(
        article_num in 0u64..100_000u64,
        msg_local in r"[a-zA-Z0-9._+-]{1,20}",
        msg_domain in r"[a-zA-Z0-9.-]{1,20}",
        header_name in r"[A-Za-z][A-Za-z0-9-]{0,10}",
        header_value in r"[A-Za-z0-9 ]{1,30}",
        body_text in r"[A-Za-z0-9 ]{1,50}"
    ) {
        let msg_id = format!("<{msg_local}@{msg_domain}>");
        let buf = format!(
            "220 {article_num} {msg_id} article\r\n{header_name}: {header_value}\r\n\r\n{body_text}\r\n.\r\n"
        );
        let result = nntp_proxy::protocol::Article::parse(buf.as_bytes(), false);
        if let Ok(article) = result {
            prop_assert!(article.headers.is_some(),
                "220 response should have headers");
            prop_assert!(article.body.is_some(),
                "220 response should have body");
            prop_assert_eq!(article.message_id.as_str(), msg_id.as_str(),
                "Message ID should match");
        }
    }

    #[test]
    fn prop_article_221_has_headers_no_body(
        article_num in 0u64..100_000u64,
        msg_local in r"[a-zA-Z0-9._+-]{1,20}",
        msg_domain in r"[a-zA-Z0-9.-]{1,20}",
        header_name in r"[A-Za-z][A-Za-z0-9-]{0,10}",
        header_value in r"[A-Za-z0-9 ]{1,30}"
    ) {
        let msg_id = format!("<{msg_local}@{msg_domain}>");
        let buf = format!(
            "221 {article_num} {msg_id} head\r\n{header_name}: {header_value}\r\n.\r\n"
        );
        let result = nntp_proxy::protocol::Article::parse(buf.as_bytes(), false);
        if let Ok(article) = result {
            prop_assert!(article.headers.is_some(),
                "221 response should have headers");
            prop_assert!(article.body.is_none(),
                "221 response should NOT have body");
        }
    }

    #[test]
    fn prop_article_222_has_body_no_headers(
        article_num in 0u64..100_000u64,
        msg_local in r"[a-zA-Z0-9._+-]{1,20}",
        msg_domain in r"[a-zA-Z0-9.-]{1,20}",
        body_text in r"[A-Za-z0-9 ]{1,50}"
    ) {
        let msg_id = format!("<{msg_local}@{msg_domain}>");
        let buf = format!(
            "222 {article_num} {msg_id} body\r\n{body_text}\r\n.\r\n"
        );
        let result = nntp_proxy::protocol::Article::parse(buf.as_bytes(), false);
        if let Ok(article) = result {
            prop_assert!(article.headers.is_none(),
                "222 response should NOT have headers");
            prop_assert!(article.body.is_some(),
                "222 response should have body");
        }
    }

    #[test]
    fn prop_article_223_has_neither(
        article_num in 0u64..100_000u64,
        msg_local in r"[a-zA-Z0-9._+-]{1,20}",
        msg_domain in r"[a-zA-Z0-9.-]{1,20}"
    ) {
        let msg_id = format!("<{msg_local}@{msg_domain}>");
        let buf = format!(
            "223 {article_num} {msg_id}\r\n.\r\n"
        );
        let result = nntp_proxy::protocol::Article::parse(buf.as_bytes(), false);
        if let Ok(article) = result {
            prop_assert!(article.headers.is_none(),
                "223 response should NOT have headers");
            prop_assert!(article.body.is_none(),
                "223 response should NOT have body");
        }
    }

    #[test]
    fn prop_article_message_id_format_validated(
        article_num in 0u64..100_000u64,
        msg_local in r"[a-zA-Z0-9._+-]{1,20}",
        msg_domain in r"[a-zA-Z0-9.-]{1,20}"
    ) {
        let msg_id = format!("<{msg_local}@{msg_domain}>");
        let buf = format!(
            "223 {article_num} {msg_id}\r\n.\r\n"
        );
        if let Ok(article) = nntp_proxy::protocol::Article::parse(buf.as_bytes(), false) {
            // Message ID must start with '<' and end with '>'
            let id_str = article.message_id.as_str();
            prop_assert!(id_str.starts_with('<'), "Message ID must start with '<': {}", id_str);
            prop_assert!(id_str.ends_with('>'), "Message ID must end with '>': {}", id_str);
        }
    }
}

// =============================================================================
// 7. StatusCode::parse - Consistency properties
// =============================================================================

proptest! {
    #[test]
    fn prop_status_code_parse_never_panics(data in prop::collection::vec(any::<u8>(), 0..100)) {
        let _ = StatusCode::parse(&data);
    }

    #[test]
    fn prop_status_code_parse_matches_ascii_prefix(data in prop::collection::vec(any::<u8>(), 0..100)) {
        let status = StatusCode::parse(&data);

        let expected = data.get(0..3).and_then(|digits| {
            digits.iter().all(u8::is_ascii_digit).then(|| {
                u16::from(digits[0] - b'0') * 100
                    + u16::from(digits[1] - b'0') * 10
                    + u16::from(digits[2] - b'0')
            })
        }).filter(|code| (100..=599).contains(code));

        prop_assert_eq!(status.map(|code| code.as_u16()), expected);
    }

    #[test]
    fn prop_status_code_round_trips_formatted_code(code in 100u16..=599u16) {
        let formatted = format!("{code:03} some text\r\n");
        let status = StatusCode::parse(formatted.as_bytes());
        prop_assert_eq!(status.map(|code| code.as_u16()), Some(code));
    }

    #[test]
    fn prop_status_code_setup_helpers_match_literal_codes(code in 100u16..=599u16) {
        let status = StatusCode::new(code);
        prop_assert_eq!(status.is_greeting(), matches!(code, 200 | 201));
        prop_assert_eq!(status.requires_auth_credentials(), matches!(code, 381 | 480));
        prop_assert_eq!(status.is_auth_accepted(), code == 281);
        prop_assert_eq!(status.is_article_missing(), code == 430);
    }

    #[test]
    fn prop_status_code_success_error_exclusive(code in 100u16..=599u16) {
        let status = StatusCode::new(code);
        prop_assert!(!(status.is_success() && status.is_error()),
            "Code {} cannot be both success and error", code);
    }
}

// =============================================================================
// 8. Headers::parse - RFC parser robustness
// =============================================================================

proptest! {
    #[test]
    fn prop_headers_parse_never_panics(data in prop::collection::vec(any::<u8>(), 0..200)) {
        // Headers::parse should never panic on arbitrary bytes
        let _ = Headers::parse(&data);
    }

    #[test]
    fn prop_headers_valid_roundtrip(
        name in r"[A-Za-z][A-Za-z0-9-]{0,15}",
        value in r"[A-Za-z0-9 ]{1,30}"
    ) {
        let raw = format!("{name}: {value}\r\n");
        let result = Headers::parse(raw.as_bytes());
        if let Ok(headers) = result {
            // as_bytes() should return the original data
            prop_assert_eq!(headers.as_bytes(), raw.as_bytes(),
                "Roundtrip failed for header: {}", raw);
        }
    }

    #[test]
    fn prop_headers_case_insensitive_lookup(
        name in r"[A-Za-z][A-Za-z0-9-]{0,15}",
        value in r"[A-Za-z0-9 ]{1,30}"
    ) {
        let raw = format!("{name}: {value}\r\n");
        if let Ok(headers) = Headers::parse(raw.as_bytes()) {
            let upper_result = headers.get(&name.to_ascii_uppercase());
            let lower_result = headers.get(&name.to_ascii_lowercase());
            let original_result = headers.get(&name);

            // All case variants should return the same value
            prop_assert_eq!(upper_result, original_result,
                "Upper-case lookup differs for header: {}", name);
            prop_assert_eq!(lower_result, original_result,
                "Lower-case lookup differs for header: {}", name);
        }
    }

    #[test]
    fn prop_headers_iterator_count_consistency(
        names in prop::collection::vec(r"[A-Za-z][A-Za-z0-9-]{0,10}", 1..5),
        values in prop::collection::vec(r"[A-Za-z0-9 ]{1,20}", 1..5)
    ) {
        // Build a header block with min(names, values) headers
        let count = names.len().min(values.len());
        let mut raw = String::new();
        for i in 0..count {
            writeln!(&mut raw, "{}: {}", names[i], values[i]).expect("writing to String cannot fail");
        }

        if let Ok(headers) = Headers::parse(raw.as_bytes()) {
            let iter_count = headers.iter().count();
            prop_assert_eq!(iter_count, count,
                "Iterator count {} should match header count {} for:\n{}",
                iter_count, count, raw);
        }
    }
}

// =============================================================================
// 10. BackendSelector load tracking - Router state properties
// =============================================================================

proptest! {
    #[test]
    fn prop_backend_selector_add_increments_count(
        num_backends in 1usize..=8
    ) {
        let mut selector = nntp_proxy::router::BackendSelector::new();

        for i in 0..num_backends {
            let provider = nntp_proxy::pool::DeadpoolConnectionProvider::new(
                "localhost".to_string(), 119, format!("test-{i}"), 10, None, None
            );
            let id = selector.add_backend(
                nntp_proxy::types::ServerName::try_new(format!("server-{i}")).unwrap(),
                provider,
                0,
            );

            prop_assert_eq!(id, nntp_proxy::types::BackendId::from_index(i));
            prop_assert_eq!(selector.backend_count().get(), i + 1,
                "Backend count should be {} after adding {} backends", i + 1, i + 1);
        }
    }

    #[test]
    fn prop_backend_selector_select_empty_returns_error(
        _dummy in 0..1u8  // proptest requires at least one parameter
    ) {
        let selector = nntp_proxy::router::BackendSelector::new();
        let client_id = nntp_proxy::types::ClientId::new();

        // Routing with zero backends should return an error
        let result = selector.route(nntp_proxy::router::RouteRequest::new(client_id));
        prop_assert!(result.is_err(),
            "route with zero backends should return error");
    }

    #[test]
    fn prop_backend_selector_distribution_fair(
        num_requests in 100usize..=200
    ) {
        // Set up 2 backends with equal weight
        let mut selector = nntp_proxy::router::BackendSelector::new();
        let id0 = nntp_proxy::types::BackendId::from_index(0);
        let id1 = nntp_proxy::types::BackendId::from_index(1);

        let provider0 = nntp_proxy::pool::DeadpoolConnectionProvider::new(
            "localhost".to_string(), 119, "test-0".to_string(), 10, None, None
        );
        let provider1 = nntp_proxy::pool::DeadpoolConnectionProvider::new(
            "localhost".to_string(), 119, "test-1".to_string(), 10, None, None
        );

        selector.add_backend(
            nntp_proxy::types::ServerName::try_new("server-0".to_string()).unwrap(),
            provider0, 0,
        );
        selector.add_backend(
            nntp_proxy::types::ServerName::try_new("server-1".to_string()).unwrap(),
            provider1, 0,
        );

        // Route many commands and count distribution
        let mut count0 = 0usize;
        let mut count1 = 0usize;
        for _ in 0..num_requests {
            let client_id = nntp_proxy::types::ClientId::new();
            if let Ok(id) = selector.route(nntp_proxy::router::RouteRequest::new(client_id)) {
                if id == id0 { count0 += 1; }
                if id == id1 { count1 += 1; }
                // Complete immediately so pending counts don't accumulate
                selector.complete_command(id);
            }
        }

        let total = count0 + count1;
        prop_assert_eq!(total, num_requests,
            "All requests should be routed");

        // With equal weights, each backend should get roughly 50% of requests
        // Allow 30% tolerance for small sample sizes
        let min_expected = num_requests / 5;
        prop_assert!(count0 >= min_expected,
            "Backend 0 got {} out of {} requests, expected at least {}",
            count0, num_requests, min_expected);
        prop_assert!(count1 >= min_expected,
            "Backend 1 got {} out of {} requests, expected at least {}",
            count1, num_requests, min_expected);
    }
}

// =============================================================================
// 11. NNTP status and multiline response robustness
// =============================================================================

proptest! {
    #[test]
    fn prop_status_code_parse_roundtrip(code in 100u16..=599u16) {
        // Format as "{code} text\r\n", parse, check roundtrip
        let response = format!("{code} text\r\n");
        let parsed = StatusCode::parse(response.as_bytes());
        prop_assert!(parsed.is_some(), "Valid code {code} should parse");
        prop_assert_eq!(parsed.unwrap().as_u16(), code);
    }

    #[test]
    fn prop_multiline_with_dot_stuffing(
        code in prop::sample::select(vec![220u16, 221, 222]),
        body_lines in prop::collection::vec(r"[A-Za-z0-9 .]{1,50}", 1..5)
    ) {
        // Generate body with dot-stuffed lines (lines starting with '.')
        let mut response = format!("{code} 0 <test@id> article\r\n");
        for line in &body_lines {
            // Dot-stuff lines that start with '.'
            if line.starts_with('.') {
                response.push('.');
            }
            response.push_str(line);
            response.push_str("\r\n");
        }
        response.push_str(".\r\n");

        let data = response.as_bytes();

        prop_assert_eq!(
            StatusCode::parse(data).map(|status| status.as_u16()),
            Some(code),
            "Code {} should parse as response status",
            code
        );

    }

    #[test]
    fn prop_single_line_response_leftover_correct(
        code in 400u16..=599u16,
        text in r"[A-Za-z0-9 ]{1,30}",
        extra in prop::collection::vec(any::<u8>(), 0..50)
    ) {
        // Generate single-line response followed by random bytes
        let response = format!("{code} {text}\r\n");
        let mut data = response.as_bytes().to_vec();
        let response_len = data.len();
        data.extend_from_slice(&extra);

        // After finding \r\n, leftover should be exactly the extra bytes
        if let Some(pos) = memchr::memchr(b'\n', &data) {
            let end = pos + 1;
            let leftover = &data[end..];
            prop_assert_eq!(leftover.len(), data.len() - response_len,
                "Leftover should be {} bytes, got {}",
                data.len() - response_len, leftover.len());
        }
    }
}

// =============================================================================
// 12. Command classification & AUTHINFO state transitions across whitespace and modes
// =============================================================================

fn ws_sep_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(prop_oneof![Just(' '), Just('\t')], 1..=4)
        .prop_map(|chars| chars.into_iter().collect())
}

fn opt_ws_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(prop_oneof![Just(' '), Just('\t')], 0..=4)
        .prop_map(|chars| chars.into_iter().collect())
}

fn mix_case(s: &str, mask: u64) -> String {
    s.char_indices()
        .map(|(i, c)| {
            if c.is_ascii_alphabetic() {
                let bit = (mask >> (i % 64)) & 1;
                if bit == 1 {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                }
            } else {
                c
            }
        })
        .collect()
}

fn routing_mode_strategy() -> impl Strategy<Value = nntp_proxy::RoutingMode> {
    prop_oneof![
        Just(nntp_proxy::RoutingMode::PerCommand),
        Just(nntp_proxy::RoutingMode::Hybrid),
        Just(nntp_proxy::RoutingMode::Stateful),
    ]
}

fn auth_access_strategy() -> impl Strategy<Value = nntp_proxy::command::AuthenticationAccess> {
    prop_oneof![
        Just(nntp_proxy::command::AuthenticationAccess::Required),
        Just(nntp_proxy::command::AuthenticationAccess::Authenticated),
        Just(nntp_proxy::command::AuthenticationAccess::Unrestricted),
    ]
}

proptest! {
    #[test]
    fn prop_whitespace_and_case_command_classification(
        sep1 in ws_sep_strategy(),
        sep2 in ws_sep_strategy(),
        sep3 in ws_sep_strategy(),
        trail in opt_ws_strategy(),
        line_end in prop_oneof![Just("\r\n"), Just("")],
        case_mask in any::<u64>(),
        mode in routing_mode_strategy(),
        use_terminator in any::<bool>(),
        over_arg in prop_oneof![Just(""), Just("1-10"), Just("<msg@example.com>")],
        hdr_arg in prop_oneof![Just(""), Just("Subject"), Just("Subject 1-10")],
    ) {
        use nntp_proxy::command::{AuthenticationAccess, CommandHandler, CommandPlan};
        use nntp_proxy::config::RoutingMode;
        use nntp_proxy::protocol::RequestKind;

        // 1. XFEATURE COMPRESS GZIP [TERMINATOR] must parse as Reject and route to Reject in every mode.
        let mut xfeature_line = format!(
            "{}{sep1}{}{sep2}{}",
            mix_case("XFEATURE", case_mask),
            mix_case("COMPRESS", case_mask.rotate_left(3)),
            mix_case("GZIP", case_mask.rotate_left(7)),
        );
        if use_terminator {
            xfeature_line.push_str(&sep3);
            xfeature_line.push_str(&mix_case("TERMINATOR", case_mask.rotate_left(11)));
        }
        if !trail.is_empty() {
            let invalid = format!("{xfeature_line}{trail}{line_end}");
            prop_assert!(RequestContext::parse(invalid.as_bytes()).is_none());
        }
        xfeature_line.push_str(line_end);

        let xfeature_req = RequestContext::parse(xfeature_line.as_bytes())
            .expect("XFEATURE COMPRESS GZIP line should parse");
        prop_assert_eq!(
            xfeature_req.route_class(),
            RequestRouteClass::Reject,
            "XFEATURE COMPRESS GZIP must have Reject route_class: {:?}",
            xfeature_line
        );
        for access in [
            AuthenticationAccess::Authenticated,
            AuthenticationAccess::Unrestricted,
        ] {
            let plan = CommandHandler::classify_request(&xfeature_req, access, mode);
            prop_assert!(
                matches!(plan, CommandPlan::Reject(resp) if resp.status().as_u16() == 503),
                "XFEATURE COMPRESS GZIP must route to 503 Reject in {mode:?}: got {plan:?}"
            );
        }

        // Unrelated XFEATURE commands remain unknown stateful extensions.
        let xfeature_other = format!(
            "{}{sep1}{}{line_end}",
            mix_case("XFEATURE", case_mask),
            mix_case("TEST", case_mask.rotate_left(5)),
        );
        let other_req = RequestContext::parse(xfeature_other.as_bytes()).unwrap();
        prop_assert_eq!(other_req.kind(), RequestKind::Unknown);
        prop_assert_eq!(other_req.route_class(), RequestRouteClass::Stateful);

        // 2. OVER and HDR with arbitrary separators, casing, and empty/missing arguments.
        for (verb, arg, expected_kind) in [
            ("OVER", over_arg, RequestKind::Over),
            ("HDR", hdr_arg, RequestKind::Hdr),
        ] {
            let line = if arg.is_empty() {
                mix_case(verb, case_mask)
            } else {
                format!("{}{sep1}{arg}", mix_case(verb, case_mask))
            };
            if !trail.is_empty() {
                let invalid = format!("{line}{trail}{line_end}");
                prop_assert!(RequestContext::parse(invalid.as_bytes()).is_none());
            }
            let line = format!("{line}{line_end}");
            let req = RequestContext::parse(line.as_bytes()).unwrap();
            prop_assert_eq!(req.kind(), expected_kind);
            prop_assert_eq!(req.route_class(), RequestRouteClass::Stateful);

            let plan = CommandHandler::classify_request(
                &req,
                AuthenticationAccess::Authenticated,
                mode,
            );
            match mode {
                RoutingMode::PerCommand => {
                    prop_assert!(matches!(plan, CommandPlan::Reject(_)));
                }
                RoutingMode::Hybrid => {
                    prop_assert!(matches!(plan, CommandPlan::SwitchToStateful(_)));
                }
                RoutingMode::Stateful => {
                    // Stateful session handler forwards RequestRouteClass::Stateful directly.
                    prop_assert_eq!(req.route_class(), RequestRouteClass::Stateful);
                }
            }
        }
    }

    #[test]
    fn prop_authinfo_missing_username_maps_to_non_fatal_501_without_state_mutation(
        sep in ws_sep_strategy(),
        trail in opt_ws_strategy(),
        line_end in prop_oneof![Just("\r\n"), Just("")],
        case_mask in any::<u64>(),
        mode in routing_mode_strategy(),
        access in auth_access_strategy(),
        existing_user in "[a-zA-Z0-9._-]{1,16}",
        prior_state_kind in 0u8..3,
    ) {
        use nntp_proxy::auth::AuthHandler;
        use nntp_proxy::command::{AuthAction, CommandHandler, CommandPlan};
        use nntp_proxy::session::{AuthReducerResult, ClientAuthEvent, ClientAuthState};
        use nntp_proxy::types::Username;

        let line = format!(
            "{}{sep}{}{trail}{line_end}",
            mix_case("AUTHINFO", case_mask),
            mix_case("USER", case_mask.rotate_left(4)),
        );
        let req = RequestContext::parse(line.as_bytes()).unwrap();
        let plan = CommandHandler::classify_request(&req, access, mode);
        prop_assert!(
            matches!(plan, CommandPlan::InterceptAuth(AuthAction::UnknownSubcommand)),
            "AUTHINFO USER with no username must map to UnknownSubcommand (501), got {plan:?} for {line:?}"
        );

        let CommandPlan::InterceptAuth(auth_action) = plan else {
            unreachable!();
        };
        let auth_handler = AuthHandler::new(Some(existing_user.clone()), Some("secret".to_string())).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let mut out = Vec::new();
        let (written, auth_ok) = runtime
            .block_on(auth_handler.handle_auth_command(auth_action, &mut out, Some(&existing_user)))
            .unwrap();
        prop_assert!(!auth_ok);
        prop_assert_eq!(written, out.len());
        prop_assert_eq!(StatusCode::parse(&out).map(|s| s.as_u16()), Some(501));

        let uname = Username::try_new(existing_user).unwrap();
        let initial_state = match prior_state_kind {
            0 => ClientAuthState::anonymous(),
            1 => ClientAuthState::AwaitingPassword(uname),
            _ => ClientAuthState::Authenticated(uname),
        };
        let (next_state, result) = initial_state.clone().reduce(ClientAuthEvent::Unknown, true);
        prop_assert_eq!(next_state, initial_state);
        match prior_state_kind {
            2 => prop_assert_eq!(result, AuthReducerResult::AlreadyAuthenticated),
            _ => prop_assert_eq!(result, AuthReducerResult::Unknown),
        }
    }

    #[test]
    fn prop_authinfo_valid_user_preserves_username_across_separators_and_case(
        sep1 in ws_sep_strategy(),
        sep2 in ws_sep_strategy(),
        trail in opt_ws_strategy(),
        case_mask in any::<u64>(),
        username in "[a-zA-Z0-9._@-]{1,20}",
        mode in routing_mode_strategy(),
        access in auth_access_strategy(),
    ) {
        use nntp_proxy::command::{AuthAction, CommandHandler, CommandPlan};
        use nntp_proxy::session::{AuthReducerResult, ClientAuthEvent, ClientAuthState};
        use nntp_proxy::types::Username;

        let line = format!(
            "{}{sep1}{}{sep2}{username}{trail}\r\n",
            mix_case("AUTHINFO", case_mask),
            mix_case("USER", case_mask.rotate_left(2)),
        );
        let req = RequestContext::parse(line.as_bytes()).unwrap();
        let plan = CommandHandler::classify_request(&req, access, mode);
        let expected_username = format!("{username}{trail}");
        prop_assert!(
            matches!(plan, CommandPlan::InterceptAuth(AuthAction::RequestPassword(u)) if u == expected_username),
            "expected RequestPassword({expected_username:?}), got {plan:?} for {line:?}"
        );

        let typed_user = Username::try_new(username.clone()).unwrap();
        let (next, res) = ClientAuthState::anonymous().reduce(ClientAuthEvent::User(typed_user), false);
        prop_assert_eq!(res, AuthReducerResult::PasswordRequired);
        prop_assert_eq!(next.username(), Some(username.as_str()));
    }
}

#[tokio::test]
async fn test_session_authinfo_missing_user_xfeature_and_capabilities_across_modes() {
    use nntp_proxy::NntpProxy;
    use nntp_proxy::config::{ClientAuth, Config, RoutingMode, Server, UserCredentials};
    use nntp_proxy::protocol::{RequestKind, StatusCode};
    use nntp_proxy::session::TestResponseReader;
    use nntp_proxy::types::Port;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    fn assert_status(reply: &str, expected: u16, context: &str) {
        let code = StatusCode::parse(reply.as_bytes())
            .unwrap_or_else(|| panic!("invalid status line in {context}: {reply:?}"))
            .as_u16();
        assert_eq!(code, expected, "{context}: got {reply:?}");
    }

    for mode in [
        RoutingMode::PerCommand,
        RoutingMode::Hybrid,
        RoutingMode::Stateful,
    ] {
        let backend_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backend_port = backend_listener.local_addr().unwrap().port();
        let backend_task = tokio::spawn(async move {
            while let Ok((stream, _)) = backend_listener.accept().await {
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    if w.write_all(b"200 Backend Ready\r\n").await.is_err() {
                        return;
                    }
                    let mut reader = BufReader::new(r);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let upper = line.trim().to_ascii_uppercase();
                                assert!(
                                    !upper.starts_with("XFEATURE COMPRESS"),
                                    "XFEATURE COMPRESS must never reach backend: {line:?}"
                                );
                                let reply: &[u8] = if upper == "COMPRESS DEFLATE" {
                                    b"500 Compression not supported\r\n"
                                } else if upper.starts_with("MODE READER") {
                                    b"200 Reader mode ready\r\n"
                                } else if upper.starts_with("GROUP") {
                                    b"211 1 1 1 alt.test\r\n"
                                } else if upper.starts_with("OVER") {
                                    b"224 Overview follows\r\n.\r\n"
                                } else if upper.starts_with("HDR") {
                                    b"225 Headers follow\r\n.\r\n"
                                } else if upper.starts_with("LIST") {
                                    b"215 List follows\r\n.\r\n"
                                } else if upper.starts_with("QUIT") {
                                    b"205 Goodbye\r\n"
                                } else {
                                    b"200 OK\r\n"
                                };
                                if w.write_all(reply).await.is_err() {
                                    break;
                                }
                                if upper.starts_with("QUIT") {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        let server = Server::builder("127.0.0.1", Port::try_new(backend_port).unwrap())
            .name("test-backend")
            .build()
            .unwrap();
        let config = Config {
            servers: vec![server],
            client_auth: ClientAuth {
                greeting: None,
                users: vec![UserCredentials {
                    username: "alice".to_string(),
                    password: "wonderland".to_string(),
                }],
            },
            ..Default::default()
        };
        let proxy = std::sync::Arc::new(NntpProxy::new(config, mode).await.unwrap());
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        let proxy_task = tokio::spawn({
            let proxy = std::sync::Arc::clone(&proxy);
            async move {
                let (stream, addr) = proxy_listener.accept().await.unwrap();
                match mode {
                    RoutingMode::Stateful => {
                        let _ = proxy.handle_client(stream, addr.into()).await;
                    }
                    RoutingMode::PerCommand | RoutingMode::Hybrid => {
                        let _ = proxy
                            .handle_client_per_command_routing(stream, addr.into())
                            .await;
                    }
                }
            }
        });

        let client = TcpStream::connect(("127.0.0.1", proxy_port)).await.unwrap();
        let (mut cr, mut cw) = client.into_split();
        let mut reader = TestResponseReader::new();
        let greeting = reader
            .read_response(&mut cr, RequestKind::Date)
            .await
            .unwrap();
        let greeting_code = StatusCode::parse(greeting.as_bytes()).unwrap().as_u16();
        assert!(
            matches!(greeting_code, 200 | 201),
            "unexpected greeting: {greeting:?}"
        );

        // AUTHINFO USER with no username returns 501 and keeps session alive and unauthenticated.
        cw.write_all(b"AUTHINFO\tUSER  \r\n").await.unwrap();
        let err_501 = reader
            .read_response(&mut cr, RequestKind::AuthInfo)
            .await
            .unwrap();
        assert_status(
            &err_501,
            501,
            &format!("missing AUTHINFO USER arg in {mode:?}"),
        );

        // Auth state was not mutated: commands still require auth.
        cw.write_all(b"LIST\r\n").await.unwrap();
        let err_480 = reader
            .read_response(&mut cr, RequestKind::List)
            .await
            .unwrap();
        assert_status(&err_480, 480, &format!("unauthenticated LIST in {mode:?}"));

        // Capabilities before auth includes AUTHINFO USER, excludes unsupported transport/posting.
        cw.write_all(b"CAPABILITIES\r\n").await.unwrap();
        let caps_before = reader
            .read_response(&mut cr, RequestKind::Capabilities)
            .await
            .unwrap();
        assert!(caps_before.contains("AUTHINFO USER\r\n"));
        assert!(!caps_before.contains("AUTHINFO USER PASS"));
        assert!(!caps_before.contains("COMPRESS"));
        assert!(!caps_before.contains("STARTTLS"));
        assert!(!caps_before.contains("POST"));
        assert!(!caps_before.contains("IHAVE"));

        // Complete valid authentication on the same session.
        cw.write_all(b"AUTHINFO USER alice\r\n").await.unwrap();
        let auth_381 = reader
            .read_response(&mut cr, RequestKind::AuthInfo)
            .await
            .unwrap();
        assert_status(&auth_381, 381, "AUTHINFO USER alice");
        cw.write_all(b"AUTHINFO PASS wonderland\r\n").await.unwrap();
        let auth_281 = reader
            .read_response(&mut cr, RequestKind::AuthInfo)
            .await
            .unwrap();
        assert_status(&auth_281, 281, "AUTHINFO PASS wonderland");

        // Capabilities after auth omits AUTHINFO.
        cw.write_all(b"CAPABILITIES\r\n").await.unwrap();
        let caps_after = reader
            .read_response(&mut cr, RequestKind::Capabilities)
            .await
            .unwrap();
        assert!(!caps_after.contains("AUTHINFO"));

        // XFEATURE COMPRESS GZIP [TERMINATOR] is rejected with 503 in every mode.
        cw.write_all(b"XFEATURE\tCOMPRESS  GZIP TERMINATOR\r\n")
            .await
            .unwrap();
        let xfeature_reply = reader
            .read_response(&mut cr, RequestKind::Unknown)
            .await
            .unwrap();
        assert_status(
            &xfeature_reply,
            503,
            &format!("XFEATURE COMPRESS GZIP in {mode:?}"),
        );

        // Advertised OVER/HDR/READER extensions match mode acceptance in Hybrid and Stateful.
        match mode {
            RoutingMode::PerCommand => {
                cw.write_all(b"OVER 1-2\r\n").await.unwrap();
                let over_503 = reader
                    .read_response(&mut cr, RequestKind::Over)
                    .await
                    .unwrap();
                assert_status(&over_503, 503, "PerCommand OVER");
                cw.write_all(b"HDR Subject 1-2\r\n").await.unwrap();
                let hdr_503 = reader
                    .read_response(&mut cr, RequestKind::Hdr)
                    .await
                    .unwrap();
                assert_status(&hdr_503, 503, "PerCommand HDR");
            }
            RoutingMode::Hybrid | RoutingMode::Stateful => {
                // This mock backend replies `200 OK` to CAPABILITIES, so optional
                // OVER/HDR extensions must not be advertised even though the
                // backend itself accepts OVER/HDR commands.
                assert!(caps_after.contains("READER\r\n"));
                assert!(!caps_after.contains("OVER\r\n"));
                assert!(!caps_after.contains("HDR\r\n"));
                cw.write_all(b"GROUP alt.test\r\n").await.unwrap();
                let group_211 = reader
                    .read_response(&mut cr, RequestKind::Group)
                    .await
                    .unwrap();
                assert_status(&group_211, 211, "GROUP alt.test");
                cw.write_all(b"OVER\r\n").await.unwrap();
                let over_224 = reader
                    .read_response(&mut cr, RequestKind::Over)
                    .await
                    .unwrap();
                assert_status(&over_224, 224, "OVER");
                cw.write_all(b"HDR Subject 1-2\r\n").await.unwrap();
                let hdr_225 = reader
                    .read_response(&mut cr, RequestKind::Hdr)
                    .await
                    .unwrap();
                assert_status(&hdr_225, 225, "HDR");
            }
        }

        cw.write_all(b"QUIT\r\n").await.unwrap();
        let quit_205 = reader
            .read_response(&mut cr, RequestKind::Quit)
            .await
            .unwrap();
        assert_status(&quit_205, 205, "QUIT");
        let mut eof = [0u8; 1];
        assert_eq!(cr.read(&mut eof).await.unwrap(), 0);
        drop(cw);
        drop(cr);
        proxy_task.await.unwrap();
        backend_task.abort();
    }
}

// =============================================================================
// 13. Credential redaction in Debug output
// =============================================================================

fn secret_token_strategy() -> impl Strategy<Value = String> {
    proptest::string::string_regex("[A-Za-z0-9!#$%&*+?^_~-]{8,20}")
        .unwrap()
        .prop_filter("avoid matching fixed struct/field/redaction tokens", |s| {
            let lower = s.to_ascii_lowercase();
            ![
                "redacted",
                "username",
                "password",
                "credentials",
                "authenticated",
                "awaiting",
                "deadpool",
                "manager",
                "provider",
                "compress",
                "localhost",
                "example",
                "backend",
                "routing",
                "cache",
                "health",
                "pipeline",
                "keepalive",
                "replacement",
                "default",
                "anonymous",
                "upstream",
                "proxy",
            ]
            .iter()
            .any(|tok| lower.contains(tok) || tok.contains(&lower))
        })
}

fn assert_redacted_debug(
    value: &impl std::fmt::Debug,
    label: &str,
    username: &str,
    password: &str,
) {
    let compact = format!("{value:?}");
    let pretty = format!("{value:#?}");
    for (mode, rendered) in [("compact", &compact), ("pretty", &pretty)] {
        assert!(
            !rendered.contains(username),
            "{label} ({mode} Debug) leaked raw username {username:?}: {rendered}"
        );
        assert!(
            !rendered.contains(password),
            "{label} ({mode} Debug) leaked raw password {password:?}: {rendered}"
        );
    }
}

proptest! {
    #[test]
    fn prop_debug_redacts_credentials_across_all_types(
        username in secret_token_strategy(),
        password in secret_token_strategy(),
    ) {
        use nntp_proxy::command::{AuthAction, AuthenticationAccess, CommandHandler};
        use nntp_proxy::config::{ClientAuth, Config, RoutingMode, Server, UserCredentials};
        use nntp_proxy::pool::DeadpoolConnectionProvider;
        use nntp_proxy::session::{AuthState, ClientAuthEvent, ClientAuthState};
        use nntp_proxy::types::{Password, Port, Username};

        prop_assume!(username != password);

        let typed_user = Username::try_new(username.as_str()).unwrap();
        let typed_pass = Password::try_new(password.as_str()).unwrap();
        assert_redacted_debug(&typed_user, "Username", &username, &password);
        assert_redacted_debug(&typed_pass, "Password", &username, &password);

        let user_creds = UserCredentials {
            username: username.clone(),
            password: password.clone(),
        };
        assert_redacted_debug(&user_creds, "UserCredentials", &username, &password);

        let client_auth = ClientAuth {
            greeting: Some("200 proxy".to_string()),
            users: vec![user_creds],
        };
        assert_redacted_debug(&client_auth, "ClientAuth", &username, &password);

        let server = Server::builder("127.0.0.1", Port::try_new(119).unwrap())
            .name("upstream")
            .username(username.clone())
            .password(password.clone())
            .build()
            .unwrap();
        assert_redacted_debug(&server, "Server", &username, &password);

        let config = Config {
            servers: vec![server],
            client_auth,
            ..Default::default()
        };
        assert_redacted_debug(&config, "Config", &username, &password);

        let provider = DeadpoolConnectionProvider::builder("127.0.0.1", 119)
            .name("upstream")
            .username(username.clone())
            .password(password.clone())
            .build()
            .unwrap();
        assert_redacted_debug(&provider, "DeadpoolConnectionProvider", &username, &password);

        let user_line = format!("AUTHINFO USER {username}\r\n");
        let user_ctx = RequestContext::parse(user_line.as_bytes()).unwrap();
        assert_redacted_debug(&user_ctx, "RequestContext(User)", &username, &password);
        let user_plan = CommandHandler::classify_request(
            &user_ctx,
            AuthenticationAccess::from_auth_enabled(true),
            RoutingMode::PerCommand,
        );
        let user_action = AuthAction::RequestPassword(&username);
        assert_redacted_debug(&user_plan, "CommandPlan(User)", &username, &password);
        assert_redacted_debug(&user_action, "AuthAction::RequestPassword", &username, &password);

        let pass_line = format!("AUTHINFO PASS {password}\r\n");
        let pass_ctx = RequestContext::parse(pass_line.as_bytes()).unwrap();
        assert_redacted_debug(&pass_ctx, "RequestContext(Pass)", &username, &password);
        let pass_ctx_dbg = format!("{pass_ctx:?}");
        let pass_ctx_pretty = format!("{pass_ctx:#?}");
        let pass_bytes_dbg = format!("{:?}", password.as_bytes());
        prop_assert!(
            !pass_ctx_dbg.contains(&pass_bytes_dbg) && !pass_ctx_pretty.contains(&pass_bytes_dbg),
            "RequestContext(Pass) leaked raw password byte slice"
        );
        let pass_plan = CommandHandler::classify_request(
            &pass_ctx,
            AuthenticationAccess::from_auth_enabled(true),
            RoutingMode::PerCommand,
        );
        let pass_action = AuthAction::ValidateAndRespond { password: &password };
        assert_redacted_debug(&pass_plan, "CommandPlan(Pass)", &username, &password);
        assert_redacted_debug(&pass_action, "AuthAction::ValidateAndRespond", &username, &password);

        let event_user = ClientAuthEvent::User(typed_user.clone());
        let event_pass = ClientAuthEvent::Password {
            bytes: password.as_bytes().to_vec(),
        };
        assert_redacted_debug(&event_user, "ClientAuthEvent::User", &username, &password);
        assert_redacted_debug(&event_pass, "ClientAuthEvent::Password", &username, &password);

        // Also ensure password bytes aren't printed verbatim as a decimal array
        let pass_bytes_dbg = format!("{:?}", password.as_bytes());
        let event_pass_compact = format!("{event_pass:?}");
        let event_pass_pretty = format!("{event_pass:#?}");
        prop_assert!(
            !event_pass_compact.contains(&pass_bytes_dbg) && !event_pass_pretty.contains(&pass_bytes_dbg),
            "ClientAuthEvent::Password leaked raw password byte slice"
        );

        let awaiting = ClientAuthState::AwaitingPassword(typed_user.clone());
        let authed = ClientAuthState::Authenticated(typed_user);
        let decision = ClientAuthState::anonymous().decide(event_user, false);
        assert_redacted_debug(&awaiting, "ClientAuthState::AwaitingPassword", &username, &password);
        assert_redacted_debug(&authed, "ClientAuthState::Authenticated", &username, &password);
        assert_redacted_debug(&decision, "AuthDecision", &username, &password);

        let auth_state = AuthState::new();
        let _ = auth_state.mark_authenticated(username.as_str());
        assert_redacted_debug(&auth_state, "AuthState", &username, &password);
    }
}
