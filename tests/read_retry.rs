//! Native unit tests for the wasm-free part of `read_retry`, included via
//! `#[path]` (the lib itself is `cdylib` with `test = false`). A hung backend is
//! a future that never resolves, and a timer that fires is one that is already
//! ready, so the policy runs without real time.

#[path = "../src/read_retry.rs"]
mod read_retry;

use futures_executor::block_on;
use futures_util::future::{self, BoxFuture, FutureExt};
use http::Method;
use read_retry::{
    is_retryable_read, read_with_retry, ttfb_timeout, unavailable_retry_delay, DelayRange, Miss,
    ReadOutcome, Retried, RetryPolicy, DEFAULT_TTFB_TIMEOUT, DEFAULT_UNAVAILABLE_DELAY,
};
use std::cell::{Cell, RefCell};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_millis(250);
const DELAY: Duration = Duration::from_millis(120);

/// The timeout retry alone, as in #294.
const TTFB_ONLY: RetryPolicy = RetryPolicy {
    ttfb_timeout: Some(TIMEOUT),
    unavailable_delay: None,
};

/// Both retries, as deployed.
const BOTH: RetryPolicy = RetryPolicy {
    ttfb_timeout: Some(TIMEOUT),
    unavailable_delay: Some(DELAY),
};

/// How one attempt goes.
#[derive(Clone, Copy)]
enum Backend {
    /// Answers with this status.
    Answers(u16),
    /// Never answers.
    Hangs,
    /// The fetch fails.
    Fails,
}

/// Run the policy against attempts that go as `script` says, in order, with a
/// timer that fires at once, under the timeout retry alone. Returns the
/// outcome, the number of attempts made and the duration each timer was
/// started with.
fn run(script: &[Backend]) -> (ReadOutcome<u16, &'static str>, usize, Vec<Duration>) {
    run_with(TTFB_ONLY, script)
}

/// [`run`] under `policy`, where a `503` answer counts as unavailable.
fn run_with(
    policy: RetryPolicy,
    script: &[Backend],
) -> (ReadOutcome<u16, &'static str>, usize, Vec<Duration>) {
    let calls = Cell::new(0);
    let timers = RefCell::new(Vec::new());
    let outcome = block_on(read_with_retry(
        || -> BoxFuture<'static, Result<u16, &'static str>> {
            let n = calls.get();
            calls.set(n + 1);
            match script[n] {
                Backend::Answers(status) => future::ready(Ok(status)).boxed(),
                Backend::Hangs => future::pending().boxed(),
                Backend::Fails => future::ready(Err("connection reset")).boxed(),
            }
        },
        |d| {
            timers.borrow_mut().push(d);
            future::ready(())
        },
        |status| *status == 503,
        policy,
    ));
    (outcome, calls.get(), timers.into_inner())
}

// ── The retry policy ───────────────────────────────────────────────

/// The timer here is ready from the start, so this also pins that headers
/// already in hand win the race: the bound never cuts off a started response.
#[test]
fn a_prompt_answer_is_sent_once() {
    let (outcome, calls, _) = run(&[Backend::Answers(206)]);
    assert_eq!(outcome.result, Ok(206));
    assert_eq!(outcome.retried_after, None);
    assert_eq!(calls, 1);
}

/// The incident in #294: the first subrequest hangs, a fresh one answers.
#[test]
fn a_hang_is_retried_once_and_the_retry_answers() {
    let (outcome, calls, timers) = run(&[Backend::Hangs, Backend::Answers(200)]);
    assert_eq!(outcome.result, Ok(200));
    assert_eq!(outcome.retried_after, Some(Retried::Missed(Miss::TimedOut)));
    assert_eq!(calls, 2);
    assert_eq!(
        timers,
        vec![TIMEOUT, TIMEOUT],
        "each attempt gets the full bound"
    );
}

#[test]
fn a_failed_fetch_is_retried_once() {
    let (outcome, calls, _) = run(&[Backend::Fails, Backend::Answers(200)]);
    assert_eq!(outcome.result, Ok(200));
    assert_eq!(
        outcome.retried_after,
        Some(Retried::Missed(Miss::Failed("connection reset")))
    );
    assert_eq!(calls, 2);
}

#[test]
fn two_hangs_give_up_after_the_second() {
    let (outcome, calls, _) = run(&[Backend::Hangs, Backend::Hangs, Backend::Answers(200)]);
    assert_eq!(outcome.result, Err(Miss::TimedOut));
    assert_eq!(outcome.retried_after, Some(Retried::Missed(Miss::TimedOut)));
    assert_eq!(calls, 2, "never a third attempt");
}

#[test]
fn a_failed_retry_returns_its_error() {
    let (outcome, _, _) = run(&[Backend::Hangs, Backend::Fails]);
    assert_eq!(outcome.result, Err(Miss::Failed("connection reset")));
}

/// A backend error status is an answer, relayed as it is when the `503` retry
/// is off: S3's own 503 `SlowDown` or a 404 is not retried by the timeout.
#[test]
fn an_error_status_is_an_answer_not_a_miss() {
    let (outcome, calls, _) = run(&[Backend::Answers(503), Backend::Answers(200)]);
    assert_eq!(outcome.result, Ok(503));
    assert_eq!(calls, 1);
}

#[test]
fn a_timer_that_never_fires_never_retries() {
    let outcome: ReadOutcome<u16, ()> = block_on(read_with_retry(
        || future::ready(Ok(200)),
        |_| future::pending(),
        |_| false,
        TTFB_ONLY,
    ));
    assert_eq!(outcome.result, Ok(200));
    assert_eq!(outcome.retried_after, None);
}

#[test]
fn miss_labels_name_the_cause() {
    assert_eq!(Miss::<()>::TimedOut.label(), "timeout");
    assert_eq!(Miss::Failed(()).label(), "fetch_error");
}

// ── A backend 503 (#311) ───────────────────────────────────────────

/// S3 `SlowDown`: the first read answers 503, a fresh one after the delay
/// answers.
#[test]
fn a_503_is_retried_once_after_the_delay() {
    let (outcome, calls, timers) = run_with(BOTH, &[Backend::Answers(503), Backend::Answers(206)]);
    assert_eq!(outcome.result, Ok(206));
    assert_eq!(
        outcome.retried_after,
        Some(Retried::Unavailable { delay: DELAY })
    );
    assert_eq!(outcome.retry_missed, None);
    assert_eq!(calls, 2);
    assert_eq!(
        timers,
        vec![TIMEOUT, DELAY, TIMEOUT],
        "the delay comes between the attempts, and the retry is still bounded"
    );
}

#[test]
fn two_503s_give_up_after_the_second() {
    let (outcome, calls, _) = run_with(
        BOTH,
        &[
            Backend::Answers(503),
            Backend::Answers(503),
            Backend::Answers(200),
        ],
    );
    assert_eq!(outcome.result, Ok(503));
    assert_eq!(calls, 2, "never a third attempt");
}

/// The budget is shared: a read already retried after a hang is not retried
/// again when the retry answers 503.
#[test]
fn a_hang_then_a_503_is_not_retried_again() {
    let (outcome, calls, _) = run_with(
        BOTH,
        &[Backend::Hangs, Backend::Answers(503), Backend::Answers(200)],
    );
    assert_eq!(outcome.result, Ok(503));
    assert_eq!(outcome.retried_after, Some(Retried::Missed(Miss::TimedOut)));
    assert_eq!(calls, 2);
}

/// And the other way round: a 503's retry that hangs is not retried again.
/// The first 503 is relayed rather than an error of our own.
#[test]
fn a_503_whose_retry_hangs_relays_the_first_503() {
    let (outcome, calls, _) = run_with(
        BOTH,
        &[Backend::Answers(503), Backend::Hangs, Backend::Answers(200)],
    );
    assert_eq!(outcome.result, Ok(503));
    assert_eq!(
        outcome.retried_after,
        Some(Retried::Unavailable { delay: DELAY })
    );
    assert_eq!(outcome.retry_missed, Some(Miss::TimedOut));
    assert_eq!(calls, 2);
}

#[test]
fn a_503_whose_retry_fails_relays_the_first_503() {
    let (outcome, _, _) = run_with(BOTH, &[Backend::Answers(503), Backend::Fails]);
    assert_eq!(outcome.result, Ok(503));
    assert_eq!(outcome.retry_missed, Some(Miss::Failed("connection reset")));
}

#[test]
fn other_error_statuses_are_not_retried() {
    for status in [500, 502, 404, 403] {
        let (outcome, calls, _) =
            run_with(BOTH, &[Backend::Answers(status), Backend::Answers(200)]);
        assert_eq!(outcome.result, Ok(status));
        assert_eq!(outcome.retried_after, None);
        assert_eq!(calls, 1, "{status}");
    }
}

/// With the bound off (`BACKEND_TTFB_TIMEOUT_MS=0`) the 503 retry still runs,
/// its attempts unbounded, and a failed fetch is not retried.
#[test]
fn the_503_retry_works_without_the_bound() {
    let policy = RetryPolicy {
        ttfb_timeout: None,
        unavailable_delay: Some(DELAY),
    };
    let (outcome, calls, timers) =
        run_with(policy, &[Backend::Answers(503), Backend::Answers(200)]);
    assert_eq!(outcome.result, Ok(200));
    assert_eq!(calls, 2);
    assert_eq!(timers, vec![DELAY], "no bound, only the delay");

    let (outcome, calls, _) = run_with(policy, &[Backend::Fails, Backend::Answers(200)]);
    assert_eq!(outcome.result, Err(Miss::Failed("connection reset")));
    assert_eq!(calls, 1);
}

#[test]
fn retried_labels_name_the_cause() {
    assert_eq!(Retried::<()>::Missed(Miss::TimedOut).label(), "timeout");
    assert_eq!(
        Retried::<()>::Unavailable { delay: DELAY }.label(),
        "unavailable"
    );
}

// ── Which requests qualify ─────────────────────────────────────────

#[test]
fn bodiless_reads_are_retryable() {
    assert!(is_retryable_read(&Method::GET, false));
    assert!(is_retryable_read(&Method::HEAD, false));
}

#[test]
fn writes_and_bodies_are_never_retried() {
    for method in [Method::PUT, Method::POST, Method::DELETE, Method::PATCH] {
        assert!(!is_retryable_read(&method, false), "{method}");
        assert!(!is_retryable_read(&method, true), "{method}");
    }
    // A streamed body can't be replayed, whatever the method.
    assert!(!is_retryable_read(&Method::GET, true));
}

// ── BACKEND_TTFB_TIMEOUT_MS ────────────────────────────────────────

#[test]
fn unset_uses_the_default() {
    assert_eq!(ttfb_timeout(None), (Some(DEFAULT_TTFB_TIMEOUT), None));
    assert_eq!(DEFAULT_TTFB_TIMEOUT, Duration::from_secs(10));
}

#[test]
fn milliseconds_set_the_bound() {
    assert_eq!(
        ttfb_timeout(Some(" 2500 ")),
        (Some(Duration::from_millis(2500)), None)
    );
}

#[test]
fn zero_turns_it_off() {
    assert_eq!(ttfb_timeout(Some("0")), (None, None));
}

#[test]
fn garbage_falls_back_to_the_default_with_a_warning() {
    for raw in ["10s", "-1", "", "1.5"] {
        let (timeout, warning) = ttfb_timeout(Some(raw));
        assert_eq!(timeout, Some(DEFAULT_TTFB_TIMEOUT), "{raw:?}");
        assert!(
            warning.is_some_and(|w| w.contains("BACKEND_TTFB_TIMEOUT_MS")),
            "{raw:?}"
        );
    }
}

// ── BACKEND_503_RETRY_DELAY_MS ─────────────────────────────────────

#[test]
fn unset_delay_uses_50_to_250_ms() {
    assert_eq!(
        unavailable_retry_delay(None),
        (Some(DEFAULT_UNAVAILABLE_DELAY), None)
    );
    assert_eq!(DEFAULT_UNAVAILABLE_DELAY.min, Duration::from_millis(50));
    assert_eq!(DEFAULT_UNAVAILABLE_DELAY.max, Duration::from_millis(250));
}

#[test]
fn a_delay_range_or_a_single_value_parses() {
    assert_eq!(
        unavailable_retry_delay(Some(" 100 - 300 ")),
        (
            Some(DelayRange {
                min: Duration::from_millis(100),
                max: Duration::from_millis(300)
            }),
            None
        )
    );
    assert_eq!(
        unavailable_retry_delay(Some("0")),
        (
            Some(DelayRange {
                min: Duration::ZERO,
                max: Duration::ZERO
            }),
            None
        )
    );
}

#[test]
fn off_turns_the_503_retry_off() {
    assert_eq!(unavailable_retry_delay(Some("off")), (None, None));
    assert_eq!(unavailable_retry_delay(Some("OFF")), (None, None));
}

#[test]
fn a_bad_delay_falls_back_to_the_default_with_a_warning() {
    for raw in ["300-100", "50ms-250ms", "-1", "", "fast", "1-2-3"] {
        let (delay, warning) = unavailable_retry_delay(Some(raw));
        assert_eq!(delay, Some(DEFAULT_UNAVAILABLE_DELAY), "{raw:?}");
        assert!(
            warning.is_some_and(|w| w.contains("BACKEND_503_RETRY_DELAY_MS")),
            "{raw:?}"
        );
    }
}

#[test]
fn the_delay_is_drawn_from_the_range() {
    let range = DEFAULT_UNAVAILABLE_DELAY;
    assert_eq!(range.at(0.0), Duration::from_millis(50));
    assert_eq!(range.at(0.5), Duration::from_millis(150));
    assert!(range.at(0.999_999) <= Duration::from_millis(250));
    assert_eq!(range.at(-1.0), range.min);
    assert_eq!(range.at(2.0), range.max);
    assert_eq!(range.at(f64::NAN), range.min);
}
