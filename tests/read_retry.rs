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
    budget_ratio, is_retryable_read, read_with_retry, ttfb_timeout, unavailable_retry_delay,
    DelayRange, Miss, ReadOutcome, Retried, RetryBudget, RetryPolicy, BUDGET_WINDOW,
    DEFAULT_BUDGET_RATIO, DEFAULT_TTFB_TIMEOUT, DEFAULT_UNAVAILABLE_DELAY,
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

/// [`run`] under `policy`, where a `503` answer counts as unavailable, with a
/// budget that always allows the retry.
fn run_with(
    policy: RetryPolicy,
    script: &[Backend],
) -> (ReadOutcome<u16, &'static str>, usize, Vec<Duration>) {
    let (outcome, calls, timers, _) = run_budgeted(policy, true, script);
    (outcome, calls, timers)
}

/// [`run_with`], with the budget answering `allow`. Also returns how many
/// times the budget was asked.
fn run_budgeted(
    policy: RetryPolicy,
    allow: bool,
    script: &[Backend],
) -> (ReadOutcome<u16, &'static str>, usize, Vec<Duration>, usize) {
    let asked = Cell::new(0);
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
        || {
            asked.set(asked.get() + 1);
            allow
        },
        policy,
    ));
    (outcome, calls.get(), timers.into_inner(), asked.get())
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
        || true,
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

// ── The retry budget ───────────────────────────────────────────────

/// Over budget, a 503 goes straight to the client: one attempt, no delay.
#[test]
fn an_exhausted_budget_relays_a_503_without_retrying() {
    let (outcome, calls, timers, asked) =
        run_budgeted(BOTH, false, &[Backend::Answers(503), Backend::Answers(200)]);
    assert_eq!(outcome.result, Ok(503));
    assert_eq!(outcome.retried_after, None);
    assert!(outcome.budget_denied);
    assert_eq!(calls, 1);
    assert_eq!(asked, 1);
    assert_eq!(timers, vec![TIMEOUT], "no retry delay");
}

/// The timeout retry spends the same budget.
#[test]
fn an_exhausted_budget_returns_a_miss_without_retrying() {
    for script in [
        [Backend::Hangs, Backend::Answers(200)],
        [Backend::Fails, Backend::Answers(200)],
    ] {
        let (outcome, calls, _, _) = run_budgeted(BOTH, false, &script);
        assert!(outcome.result.is_err());
        assert_eq!(outcome.retried_after, None);
        assert!(outcome.budget_denied);
        assert_eq!(calls, 1);
    }
}

/// The budget is only asked when a retry is due, so a prompt answer or a
/// status that is never retried spends nothing.
#[test]
fn the_budget_is_asked_only_when_a_retry_is_due() {
    for status in [200, 206, 404, 500] {
        let (outcome, _, _, asked) = run_budgeted(BOTH, false, &[Backend::Answers(status)]);
        assert_eq!(outcome.result, Ok(status));
        assert!(!outcome.budget_denied);
        assert_eq!(asked, 0, "{status}");
    }
    let (_, _, _, asked) = run_budgeted(TTFB_ONLY, false, &[Backend::Answers(503)]);
    assert_eq!(asked, 0, "the 503 retry is off");
}

const T0: f64 = 1_700_000_000_000.0;

fn budget_with_reads(reads: u32, at: f64) -> RetryBudget {
    let mut budget = RetryBudget::default();
    for _ in 0..reads {
        budget.record_read(at);
    }
    budget
}

/// With no reads to earn a share, only the floor of one retry is allowed.
#[test]
fn an_idle_budget_allows_only_the_floor() {
    let mut budget = RetryBudget::default();
    assert!(budget.try_spend(T0, DEFAULT_BUDGET_RATIO));
    assert!(!budget.try_spend(T0, DEFAULT_BUDGET_RATIO));
}

/// 100 reads at 10% earn 10 retries on top of the floor of 1, then no more.
#[test]
fn retries_stop_at_the_ratio_of_recent_reads() {
    let mut budget = budget_with_reads(100, T0);
    let allowed = (0..50)
        .filter(|_| budget.try_spend(T0 + 500.0, 0.1))
        .count();
    assert_eq!(allowed, 11);
    assert_eq!(budget.usage(T0 + 500.0), (100, 11));
}

#[test]
fn a_zero_ratio_leaves_only_the_floor() {
    let mut budget = budget_with_reads(1_000, T0);
    assert!(budget.try_spend(T0, 0.0));
    assert!(!budget.try_spend(T0, 0.0));
}

/// Reads and retries older than the window no longer count, so the budget
/// refills once a burst has passed, and old reads don't fund new retries.
#[test]
fn the_window_slides() {
    let window_ms = BUDGET_WINDOW.as_millis() as f64;
    let mut budget = budget_with_reads(100, T0);
    while budget.try_spend(T0, 0.1) {}
    assert!(!budget.try_spend(T0 + window_ms - 1_000.0, 0.1));
    // A full window later the old reads and retries are gone: only the floor.
    assert_eq!(budget.usage(T0 + window_ms), (0, 0));
    assert!(budget.try_spend(T0 + window_ms, 0.1));
    assert!(!budget.try_spend(T0 + window_ms, 0.1));
}

/// Reads spread across the window all count.
#[test]
fn reads_across_the_window_add_up() {
    let mut budget = RetryBudget::default();
    for second in 0..10 {
        for _ in 0..10 {
            budget.record_read(T0 + f64::from(second) * 1_000.0);
        }
    }
    assert_eq!(budget.usage(T0 + 9_000.0), (100, 0));
    assert_eq!(budget.usage(T0 + 10_000.0), (90, 0));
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

// ── BACKEND_RETRY_BUDGET_RATIO ─────────────────────────────────────

#[test]
fn unset_ratio_is_ten_percent() {
    assert_eq!(budget_ratio(None), (0.1, None));
    assert_eq!(DEFAULT_BUDGET_RATIO, 0.1);
}

#[test]
fn a_ratio_from_zero_to_one_parses() {
    assert_eq!(budget_ratio(Some(" 0.25 ")), (0.25, None));
    assert_eq!(budget_ratio(Some("0")), (0.0, None));
    assert_eq!(budget_ratio(Some("1")), (1.0, None));
}

#[test]
fn a_bad_ratio_falls_back_to_the_default_with_a_warning() {
    for raw in ["1.5", "-0.1", "10%", "", "NaN", "inf"] {
        let (ratio, warning) = budget_ratio(Some(raw));
        assert_eq!(ratio, DEFAULT_BUDGET_RATIO, "{raw:?}");
        assert!(
            warning.is_some_and(|w| w.contains("BACKEND_RETRY_BUDGET_RATIO")),
            "{raw:?}"
        );
    }
}
