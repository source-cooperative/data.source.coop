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
    is_retryable_read, read_with_retry, ttfb_timeout, Miss, ReadOutcome, DEFAULT_TTFB_TIMEOUT,
};
use std::cell::{Cell, RefCell};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_millis(250);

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
/// timer that fires at once. Returns the outcome, the number of attempts made
/// and the bound each timer was started with.
fn run(script: &[Backend]) -> (ReadOutcome<u16, &'static str>, usize, Vec<Duration>) {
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
        TIMEOUT,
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
    assert_eq!(outcome.retried_after, Some(Miss::TimedOut));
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
        Some(Miss::Failed("connection reset"))
    );
    assert_eq!(calls, 2);
}

#[test]
fn two_hangs_give_up_after_the_second() {
    let (outcome, calls, _) = run(&[Backend::Hangs, Backend::Hangs, Backend::Answers(200)]);
    assert_eq!(outcome.result, Err(Miss::TimedOut));
    assert_eq!(outcome.retried_after, Some(Miss::TimedOut));
    assert_eq!(calls, 2, "never a third attempt");
}

#[test]
fn a_failed_retry_returns_its_error() {
    let (outcome, _, _) = run(&[Backend::Hangs, Backend::Fails]);
    assert_eq!(outcome.result, Err(Miss::Failed("connection reset")));
}

/// A backend error status is an answer, relayed as it is: S3's own 503
/// `SlowDown` or a 404 is not retried here.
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
        TIMEOUT,
    ));
    assert_eq!(outcome.result, Ok(200));
    assert_eq!(outcome.retried_after, None);
}

#[test]
fn miss_labels_name_the_cause() {
    assert_eq!(Miss::<()>::TimedOut.label(), "timeout");
    assert_eq!(Miss::Failed(()).label(), "fetch_error");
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
