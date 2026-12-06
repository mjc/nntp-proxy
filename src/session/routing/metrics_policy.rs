//! Metrics recording policy
//!
//! Pure functions for determining what metrics to record for a typed request response.

use crate::protocol::{RequestContext, RequestKind, StatusCode};

/// Determine what action to take for metrics recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsAction {
    /// Record 4xx error (excluding 423, 430)
    Error4xx,
    /// Record 5xx error
    Error5xx,
    /// Record article metrics for article-like response body responses.
    Article,
    /// No special recording needed
    None,
}

/// Determine metrics recording action for a request kind and status code.
///
/// # Response Code Classification
/// - 4xx errors (excluding 423, 430) → record as errors
/// - 5xx errors → record as errors
/// - ARTICLE/HEAD/BODY success payload responses → record as articles
/// - Everything else → no special action
///
/// # Excluded Error Codes
/// - 423 (no such article number in group) - expected for article numbers
/// - 430 (no such article) - expected, handled separately
#[must_use]
pub fn determine_metrics_action_for_kind(
    kind: RequestKind,
    status_code: StatusCode,
) -> MetricsAction {
    let response_code = status_code.as_u16();

    if (400..500).contains(&response_code) && response_code != 423 && response_code != 430 {
        MetricsAction::Error4xx
    } else if response_code >= 500 {
        MetricsAction::Error5xx
    } else if crate::protocol::request_kind_has_response_body(kind, status_code) {
        match (kind, response_code) {
            (RequestKind::Article, 220) | (RequestKind::Head, 221) | (RequestKind::Body, 222) => {
                MetricsAction::Article
            }
            _ => MetricsAction::None,
        }
    } else {
        MetricsAction::None
    }
}

/// Determine metrics recording action for a typed request and status code.
pub fn determine_metrics_action_for_request(
    request: &RequestContext,
    status_code: StatusCode,
) -> MetricsAction {
    determine_metrics_action_for_kind(request.kind(), status_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn determine_metrics_action(command: &str, response_code: u16) -> MetricsAction {
        let request = RequestContext::parse(command.as_bytes()).expect("valid request line");
        determine_metrics_action_for_request(&request, StatusCode::new(response_code))
    }

    #[test]
    fn test_determine_metrics_action_4xx_errors() {
        // 4xx errors (excluding 423, 430) should record error_4xx
        assert_eq!(
            determine_metrics_action("ARTICLE <test@example.com>", 400),
            MetricsAction::Error4xx
        );
        assert_eq!(
            determine_metrics_action("ARTICLE <test@example.com>", 401),
            MetricsAction::Error4xx
        );
        assert_eq!(
            determine_metrics_action("ARTICLE <test@example.com>", 480),
            MetricsAction::Error4xx
        );
    }

    #[test]
    fn test_determine_metrics_action_4xx_exclusions() {
        // 423 (no such article number) and 430 (no such article) are not errors
        assert_eq!(
            determine_metrics_action("ARTICLE <test@example.com>", 423),
            MetricsAction::None
        );
        assert_eq!(
            determine_metrics_action("ARTICLE <test@example.com>", 430),
            MetricsAction::None
        );
    }

    #[test]
    fn test_determine_metrics_action_5xx_errors() {
        assert_eq!(
            determine_metrics_action("ARTICLE <test@example.com>", 500),
            MetricsAction::Error5xx
        );
        assert_eq!(
            determine_metrics_action("ARTICLE <test@example.com>", 502),
            MetricsAction::Error5xx
        );
        assert_eq!(
            determine_metrics_action("ARTICLE <test@example.com>", 503),
            MetricsAction::Error5xx
        );
    }

    #[test]
    fn test_determine_metrics_action_article_success() {
        // Article-like success payload responses should record article metrics.
        assert_eq!(
            determine_metrics_action("ARTICLE <test@example.com>", 220),
            MetricsAction::Article
        );
        assert_eq!(
            determine_metrics_action("HEAD <test@example.com>", 221),
            MetricsAction::Article
        );
        assert_eq!(
            determine_metrics_action("BODY <test@example.com>", 222),
            MetricsAction::Article
        );
    }

    #[test]
    fn test_determine_metrics_action_article_status_not_for_other_request() {
        // The status code alone does not decide response shape.
        assert_eq!(
            determine_metrics_action("GROUP alt.test", 220),
            MetricsAction::None
        );
        assert_eq!(
            determine_metrics_action("XHDR Subject 1-10", 221),
            MetricsAction::None
        );
    }

    #[test]
    fn test_determine_metrics_action_stat_not_article() {
        assert_eq!(
            determine_metrics_action("STAT <test@example.com>", 223),
            MetricsAction::None
        );
    }

    #[test]
    fn test_determine_metrics_action_success_codes() {
        // 2xx success codes (other than 220-222) should not record article
        assert_eq!(
            determine_metrics_action("MODE READER", 200),
            MetricsAction::None
        );
        assert_eq!(
            determine_metrics_action("GROUP alt.test", 211),
            MetricsAction::None
        );
        assert_eq!(determine_metrics_action("LIST", 215), MetricsAction::None);
        assert_eq!(
            determine_metrics_action("LISTGROUP alt.test", 211),
            MetricsAction::None
        );
    }

    #[test]
    fn test_determine_metrics_action_3xx_codes() {
        // 3xx codes should not record anything special
        assert_eq!(
            determine_metrics_action("IHAVE <test@example.com>", 335),
            MetricsAction::None
        );
        assert_eq!(
            determine_metrics_action("AUTHINFO USER user", 381),
            MetricsAction::None
        );
    }

    proptest::proptest! {
        #[test]
        fn prop_metrics_action_for_kind_partitions_all_kinds_and_status_codes(
            kind_idx in 0usize..23usize,
            code in 100u16..=599u16,
        ) {
            const ALL_KINDS: [(RequestKind, &str); 23] = [
                (RequestKind::Article, "ARTICLE <a@b>"),
                (RequestKind::Body, "BODY <a@b>"),
                (RequestKind::Head, "HEAD <a@b>"),
                (RequestKind::Stat, "STAT <a@b>"),
                (RequestKind::Group, "GROUP alt.test"),
                (RequestKind::ListGroup, "LISTGROUP alt.test"),
                (RequestKind::Last, "LAST"),
                (RequestKind::Next, "NEXT"),
                (RequestKind::Over, "OVER 1-10"),
                (RequestKind::Xover, "XOVER 1-10"),
                (RequestKind::Hdr, "HDR Subject 1-10"),
                (RequestKind::Xhdr, "XHDR Subject 1-10"),
                (RequestKind::List, "LIST"),
                (RequestKind::Date, "DATE"),
                (RequestKind::Help, "HELP"),
                (RequestKind::Mode, "MODE READER"),
                (RequestKind::Capabilities, "CAPABILITIES"),
                (RequestKind::Quit, "QUIT"),
                (RequestKind::AuthInfo, "AUTHINFO USER alice"),
                (RequestKind::NewGroups, "NEWGROUPS 260101 000000 GMT"),
                (RequestKind::NewNews, "NEWNEWS * 260101 000000 GMT"),
                (RequestKind::Post, "POST"),
                (RequestKind::Unknown, "XCUSTOM arg"),
            ];

            let (kind, sample_cmd) = ALL_KINDS[kind_idx];
            let status = StatusCode::new(code);
            let by_kind = determine_metrics_action_for_kind(kind, status);
            let req = RequestContext::parse(sample_cmd.as_bytes()).unwrap();
            let by_req = determine_metrics_action_for_request(&req, status);
            proptest::prop_assert_eq!(by_kind, by_req);

            let expected = if (400..500).contains(&code) && code != 423 && code != 430 {
                MetricsAction::Error4xx
            } else if code >= 500 {
                MetricsAction::Error5xx
            } else if matches!(
                (kind, code),
                (RequestKind::Article, 220)
                    | (RequestKind::Head, 221)
                    | (RequestKind::Body, 222)
            ) {
                MetricsAction::Article
            } else {
                MetricsAction::None
            };
            proptest::prop_assert_eq!(by_kind, expected);
        }
    }
}
