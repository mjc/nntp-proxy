//! Backend error retry logic
//!
//! Provides a shared pattern for retrying operations that fail on first attempt.
//! Both command execution and precheck use this pattern:
//! call once → on error → log → jittered sleep → retry once → return original error if retry fails.
//!
//! The jittered delay (1–9ms) prevents thundering-herd retries when multiple
//! connections fail simultaneously (e.g. backend restart). Fail fast after
//! one retry — let the router try a different backend.
//!
//! Uses a macro rather than a generic async function because callsites capture
//! `&mut` references that cannot escape `FnMut` closure bodies.

/// Retry an async expression once on failure.
///
/// Evaluates `$expr` once. On `Err`, logs at warn level with optional context,
/// then evaluates `$expr` a second time. If the retry also fails, returns
/// the **original** error from the first attempt.
///
/// The expression is evaluated twice at most, sequentially, so mutable borrows
/// that span the `.await` work correctly — unlike an `FnMut` closure.
///
/// # Usage
///
/// This internal example is compiled and run by `tests::documented_retry_example`.
#[cfg(test)]
#[doc = "```text"]
#[doc = include_str!("retry_example.rs")]
#[doc = "```"]
macro_rules! retry_once {
    ($expr:expr $(, $key:ident = $val:expr)* $(,)?) => {{
        $crate::session::retry::retry_once_if!($expr, true $(, $key = $val)*)
    }};
}

/// Retry an async expression once on failure only when `$allow_retry` evaluates
/// to `true` for the first error (for example, when the error is retryable on
/// the same backend and enough lookup budget remains for a fresh retry).
macro_rules! retry_once_if {
    ($expr:expr, |$err:ident| $allow_retry:expr $(, $key:ident = $val:expr)* $(,)?) => {{
        match $expr {
            Ok(val) => Ok(val),
            Err(first_error) => {
                let retry_allowed = {
                    let $err = &first_error;
                    $allow_retry
                };
                if !retry_allowed {
                    tracing::debug!(
                        $($key = %$val,)*
                        error = ?first_error,
                        "Backend error; skipping same-backend retry"
                    );
                    Err(first_error)
                } else {
                    // Jittered backoff: 1–9ms prevents thundering-herd retries
                    let jitter_ms = {
                        use rand::RngExt as _;
                        let mut rng = rand::rng();
                        rng.random_range(1..10)
                    };
                    tokio::time::sleep(std::time::Duration::from_millis(jitter_ms)).await;

                    let retry_still_allowed = {
                        let $err = &first_error;
                        $allow_retry
                    };
                    if !retry_still_allowed {
                        tracing::debug!(
                            $($key = %$val,)*
                            error = ?first_error,
                            "Backend error; skipping same-backend retry after backoff"
                        );
                        Err(first_error)
                    } else {
                        tracing::warn!($($key = %$val,)* error = ?first_error, "Backend error, retrying once");
                        match $expr {
                            Ok(val) => Ok(val),
                            Err(_retry_error) => {
                                tracing::warn!($($key = %$val,)* retry_error = ?_retry_error, "Retry also failed");
                                Err(first_error)
                            }
                        }
                    }
                }
            }
        }
    }};
    ($expr:expr, $allow_retry:expr $(, $key:ident = $val:expr)* $(,)?) => {{
        $crate::session::retry::retry_once_if!($expr, |_err| $allow_retry $(, $key = $val)*)
    }};
}

#[cfg(test)]
pub(crate) use retry_once;
pub(crate) use retry_once_if;

#[cfg(test)]
#[path = "retry_example.rs"]
mod example;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test(start_paused = true)]
    async fn documented_retry_example() {
        super::example::run().await;
    }

    fn numbered_fail(c: &AtomicU32) -> Result<(), String> {
        let n = c.fetch_add(1, Ordering::SeqCst);
        Err(format!("error {n}"))
    }

    fn fallible_op(counter: &AtomicU32, fail_first_n: u32) -> Result<&'static str, &'static str> {
        let n = counter.fetch_add(1, Ordering::SeqCst);
        if n < fail_first_n {
            Err("stale")
        } else {
            Ok("success")
        }
    }

    #[tokio::test]
    async fn test_succeeds_on_first_try() {
        let counter = AtomicU32::new(0);
        let result = retry_once!(fallible_op(&counter, 0));
        assert_eq!(result, Ok("success"));
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_succeeds_on_retry() {
        let counter = AtomicU32::new(0);
        let result = retry_once!(fallible_op(&counter, 1));
        assert_eq!(result, Ok("success"));
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_returns_first_error_on_double_failure() {
        let counter = AtomicU32::new(0);
        let result = retry_once!(numbered_fail(&counter));
        assert_eq!(result, Err("error 0".to_string()));
        assert_eq!(counter.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry_once_if_skips_second_attempt_when_disallowed() {
        let counter = AtomicU32::new(0);
        let result = super::retry_once_if!(numbered_fail(&counter), false);
        assert_eq!(result, Err("error 0".to_string()));
        assert_eq!(counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry_once_if_error_predicate_skips_without_jitter_and_retries_transient() {
        let skipped_counter = AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let skipped = super::retry_once_if!(numbered_fail(&skipped_counter), |err| !err
            .contains("error 0"));
        assert_eq!(skipped, Err("error 0".to_string()));
        assert_eq!(skipped_counter.load(Ordering::SeqCst), 1);
        assert_eq!(
            started.elapsed(),
            std::time::Duration::ZERO,
            "skipped retry must not sleep for jitter"
        );

        let recover_counter = AtomicU32::new(0);
        let recovered =
            super::retry_once_if!(fallible_op(&recover_counter, 1), |err| *err == "stale");
        assert_eq!(recovered, Ok("success"));
        assert_eq!(recover_counter.load(Ordering::SeqCst), 2);

        let double_counter = AtomicU32::new(0);
        let double_err = super::retry_once_if!(numbered_fail(&double_counter), |err| {
            err.contains("error")
        });
        assert_eq!(
            double_err,
            Err("error 0".to_string()),
            "double failure must return original first error"
        );
        assert_eq!(double_counter.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn test_jitter_range() {
        // Verify jitter is in expected range (1-9ms)
        for _ in 0..100 {
            let jitter_ms = {
                use rand::RngExt as _;
                let mut rng = rand::rng();
                rng.random_range(1..10)
            };
            assert!(
                (1..10).contains(&jitter_ms),
                "Jitter {jitter_ms} out of range [1, 10)",
            );
        }
    }
}
