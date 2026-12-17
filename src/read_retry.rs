//! Bounded, retried backend reads (#294, #311).
//!
//! [`ReadRetryBackend`] wraps the multistore backend and gives a `GET` or
//! `HEAD` with no body a second backend attempt in two cases:
//!
//! - **A hang or a failed fetch (#294).** A Worker subrequest to S3 can hang
//!   for 20–90 s before Cloudflare answers it with a minted `520`/`522`/`525`.
//!   A read whose response headers don't arrive within
//!   `BACKEND_TTFB_TIMEOUT_MS` (10 s by default), or whose fetch fails
//!   outright, is sent once more. A second miss answers `503`
//!   `ServiceUnavailable`, which S3 SDKs retry.
//! - **A backend `503` (#311).** S3 answers `503 SlowDown` while a prefix's
//!   partitions scale, in bursts at only a few hundred requests a second, and
//!   comes back in ~25 ms. AWS's guidance is to retry after a short random
//!   delay, so the read is sent once more after a delay drawn from
//!   `BACKEND_503_RETRY_DELAY_MS` (50–250 ms by default). If that retry
//!   misses, the original `503` is relayed.
//!
//! Either way a request makes at most two backend attempts: a read retried
//! after a hang is not retried again on a `503`, and the other way round.
//!
//! **Retries are budgeted.** Retrying into a throttled backend adds load to it
//! at the moment it asked for less, and S3 SDKs already retry on their side.
//! So a retry of either kind is only sent while the isolate's retries in the
//! last [`BUDGET_WINDOW`] stay under `BACKEND_RETRY_BUDGET_RATIO` (10% by
//! default) of its backend reads in that window, plus a floor of
//! [`BUDGET_FLOOR`] so a quiet isolate can still retry the odd hang. Over
//! budget, the `503` (or the miss) goes straight to the client. See
//! [`RetryBudget`]. The budget is per isolate, so across the fleet it is
//! approximate: each isolate bounds its own amplification, and the sum is
//! bounded the same way.
//!
//! The bound covers the fetch up to its response headers only. Once they
//! arrive, the body streams to the client unbounded, so a long range read or a
//! large object is never cut short. Writes, listings and any request with a
//! body are forwarded untouched: a streamed body can't be replayed and a write
//! isn't idempotent.
//!
//! The retry is a new subrequest. A hung one is abandoned rather than aborted,
//! since multistore's `WorkerBackend` gives no handle on its fetch; it still
//! holds its connection, so the retry can't reuse it, and the runtime cancels
//! it when the invocation ends. The timers are the runtime's own `setTimeout`
//! (`worker::Delay`): tokio timers panic on wasm.

use std::future::Future;
use std::time::Duration;

use futures_util::future::{select, Either};

/// Time to first byte allowed when `BACKEND_TTFB_TIMEOUT_MS` is unset. Reads
/// answer in under a second at p99 (~0.9 s), so this only trips on a hang.
pub const DEFAULT_TTFB_TIMEOUT: Duration = Duration::from_secs(10);

/// The time-to-first-byte bound from `BACKEND_TTFB_TIMEOUT_MS`. Unset means
/// [`DEFAULT_TTFB_TIMEOUT`]; `0` turns the bound and the retry off (`None`).
/// A value that isn't a whole number of milliseconds falls back to the default
/// and returns a warning to log.
pub fn ttfb_timeout(var: Option<&str>) -> (Option<Duration>, Option<String>) {
    let Some(raw) = var.map(str::trim) else {
        return (Some(DEFAULT_TTFB_TIMEOUT), None);
    };
    match raw.parse::<u64>() {
        Ok(0) => (None, None),
        Ok(ms) => (Some(Duration::from_millis(ms)), None),
        Err(_) => (
            Some(DEFAULT_TTFB_TIMEOUT),
            Some(format!(
                "BACKEND_TTFB_TIMEOUT_MS={raw:?} is not a whole number of milliseconds; using {} ms",
                DEFAULT_TTFB_TIMEOUT.as_millis()
            )),
        ),
    }
}

/// The range a delay before retrying a backend `503` is drawn from, uniformly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DelayRange {
    pub min: Duration,
    pub max: Duration,
}

impl DelayRange {
    /// The delay `unit` of the way from `min` to `max`, for `unit` in `[0, 1)`
    /// (such as `Math.random()`). Out-of-range values are clamped.
    pub fn at(&self, unit: f64) -> Duration {
        let unit = if unit.is_nan() {
            0.0
        } else {
            unit.clamp(0.0, 1.0)
        };
        self.min + (self.max - self.min).mul_f64(unit)
    }
}

/// The delay range used when `BACKEND_503_RETRY_DELAY_MS` is unset.
pub const DEFAULT_UNAVAILABLE_DELAY: DelayRange = DelayRange {
    min: Duration::from_millis(50),
    max: Duration::from_millis(250),
};

/// The delay before retrying a backend `503`, from `BACKEND_503_RETRY_DELAY_MS`:
/// `MIN-MAX` or a single `MS`, in whole milliseconds. Unset means
/// [`DEFAULT_UNAVAILABLE_DELAY`]; `off` turns the `503` retry off (`None`).
/// Anything else falls back to the default and returns a warning to log.
pub fn unavailable_retry_delay(var: Option<&str>) -> (Option<DelayRange>, Option<String>) {
    let Some(raw) = var.map(str::trim) else {
        return (Some(DEFAULT_UNAVAILABLE_DELAY), None);
    };
    if raw.eq_ignore_ascii_case("off") {
        return (None, None);
    }
    let ms = |s: &str| s.trim().parse::<u64>().ok().map(Duration::from_millis);
    let range = match raw.split_once('-') {
        Some((min, max)) => ms(min).zip(ms(max)),
        None => ms(raw).map(|d| (d, d)),
    };
    match range {
        Some((min, max)) if min <= max => (Some(DelayRange { min, max }), None),
        _ => (
            Some(DEFAULT_UNAVAILABLE_DELAY),
            Some(format!(
                "BACKEND_503_RETRY_DELAY_MS={raw:?} is not MIN-MAX, MS or off; using {}-{} ms",
                DEFAULT_UNAVAILABLE_DELAY.min.as_millis(),
                DEFAULT_UNAVAILABLE_DELAY.max.as_millis()
            )),
        ),
    }
}

/// The ratio used when `BACKEND_RETRY_BUDGET_RATIO` is unset: retries may be at
/// most 10% of recent backend reads.
pub const DEFAULT_BUDGET_RATIO: f64 = 0.1;

/// The retry budget ratio from `BACKEND_RETRY_BUDGET_RATIO`, a number from `0`
/// to `1`. Unset means [`DEFAULT_BUDGET_RATIO`]; anything else falls back to
/// it and returns a warning to log. `0` leaves only [`BUDGET_FLOOR`].
pub fn budget_ratio(var: Option<&str>) -> (f64, Option<String>) {
    let Some(raw) = var.map(str::trim) else {
        return (DEFAULT_BUDGET_RATIO, None);
    };
    match raw.parse::<f64>() {
        Ok(ratio) if (0.0..=1.0).contains(&ratio) => (ratio, None),
        _ => (
            DEFAULT_BUDGET_RATIO,
            Some(format!(
                "BACKEND_RETRY_BUDGET_RATIO={raw:?} is not a number from 0 to 1; using {DEFAULT_BUDGET_RATIO}"
            )),
        ),
    }
}

/// How far back [`RetryBudget`] counts reads and retries.
pub const BUDGET_WINDOW: Duration = Duration::from_secs(10);

/// Retries a [`RetryBudget`] allows in any window on top of its ratio, so an
/// isolate with too little traffic to earn one can still retry a rare hang.
/// One per 10 s per isolate is negligible load on any backend.
pub const BUDGET_FLOOR: f64 = 1.0;

const BUDGET_SLOTS: usize = BUDGET_WINDOW.as_secs() as usize;

/// A sliding-window retry budget (Google SRE's per-client retry budget, or
/// Finagle's `RetryBudget`): a retry is allowed while the retries in the last
/// [`BUDGET_WINDOW`] stay under `ratio` of the reads in it, plus
/// [`BUDGET_FLOOR`].
///
/// Counts are kept in one-second slots, so the window slides a second at a
/// time. Time is passed in as epoch milliseconds, so the budget runs without a
/// clock of its own. One budget lives in each isolate; nothing is shared
/// between isolates.
#[derive(Debug, Default)]
pub struct RetryBudget {
    slots: [Slot; BUDGET_SLOTS],
}

#[derive(Debug, Default, Clone, Copy)]
struct Slot {
    second: u64,
    reads: u32,
    retries: u32,
}

impl RetryBudget {
    /// Count a backend read: each retryable request counts once, however many
    /// attempts it makes.
    pub fn record_read(&mut self, now_ms: f64) {
        self.slot(now_ms).reads += 1;
    }

    /// Spend a retry if the budget allows one at `ratio`, and say whether it
    /// did.
    pub fn try_spend(&mut self, now_ms: f64, ratio: f64) -> bool {
        let (reads, retries) = self.usage(now_ms);
        if f64::from(retries) < BUDGET_FLOOR + ratio * f64::from(reads) {
            self.slot(now_ms).retries += 1;
            true
        } else {
            false
        }
    }

    /// The reads and retries counted in the window ending at `now_ms`.
    pub fn usage(&self, now_ms: f64) -> (u32, u32) {
        let now = second(now_ms);
        self.slots
            .iter()
            .filter(|s| s.second <= now && now - s.second < BUDGET_SLOTS as u64)
            .fold((0, 0), |(reads, retries), s| {
                (reads + s.reads, retries + s.retries)
            })
    }

    fn slot(&mut self, now_ms: f64) -> &mut Slot {
        let now = second(now_ms);
        let slot = &mut self.slots[(now % BUDGET_SLOTS as u64) as usize];
        if slot.second != now {
            *slot = Slot {
                second: now,
                ..Slot::default()
            };
        }
        slot
    }
}

fn second(now_ms: f64) -> u64 {
    (now_ms.max(0.0) / 1000.0) as u64
}

/// Whether a forwarded request may be bounded and sent twice: a `GET` or
/// `HEAD` that carries no body.
pub fn is_retryable_read(method: &http::Method, has_body: bool) -> bool {
    matches!(*method, http::Method::GET | http::Method::HEAD) && !has_body
}

/// Why an attempt produced no response.
#[derive(Debug, PartialEq)]
pub enum Miss<E> {
    /// No response headers within the bound.
    TimedOut,
    /// The fetch itself failed.
    Failed(E),
}

impl<E> Miss<E> {
    /// The label logged for this miss.
    pub fn label(&self) -> &'static str {
        match self {
            Miss::TimedOut => "timeout",
            Miss::Failed(_) => "fetch_error",
        }
    }
}

/// Why a read was sent a second time.
#[derive(Debug, PartialEq)]
pub enum Retried<E> {
    /// The first attempt produced no response.
    Missed(Miss<E>),
    /// The first attempt answered `503`; the retry waited `delay` first.
    Unavailable { delay: Duration },
}

impl<E> Retried<E> {
    /// The label logged for the first attempt.
    pub fn label(&self) -> &'static str {
        match self {
            Retried::Missed(miss) => miss.label(),
            Retried::Unavailable { .. } => "unavailable",
        }
    }
}

/// When and how a read is retried.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetryPolicy {
    /// Time to first byte allowed each attempt before it counts as a miss.
    /// `None` waits as long as the backend takes and never retries a hang.
    pub ttfb_timeout: Option<Duration>,
    /// Delay before retrying a `503` answer. `None` relays a `503` as it is.
    pub unavailable_delay: Option<Duration>,
}

/// What a read came to.
#[derive(Debug)]
pub struct ReadOutcome<T, E> {
    /// The answer to relay. After a `503` whose retry missed or was denied,
    /// this is the first `503`.
    pub result: Result<T, Miss<E>>,
    /// Why the read was retried, if it was.
    pub retried_after: Option<Retried<E>>,
    /// The retry's miss, when the first `503` was relayed in its place.
    pub retry_missed: Option<Miss<E>>,
    /// A retry was due but the budget denied it, so `result` is the first
    /// attempt's.
    pub budget_denied: bool,
}

impl<T, E> ReadOutcome<T, E> {
    fn first(result: Result<T, Miss<E>>, budget_denied: bool) -> Self {
        ReadOutcome {
            result,
            retried_after: None,
            retry_missed: None,
            budget_denied,
        }
    }
}

/// Run `attempt` under `policy`, with at most two attempts in all. A second
/// attempt follows a first that misses the time-to-first-byte bound or
/// fails, or one whose response `is_unavailable` says is a `503`, and only if
/// `may_retry` (the retry budget) allows it. `sleep` is the runtime's timer,
/// passed in so the policy runs under any executor.
pub async fn read_with_retry<T, E, A, AF, S, SF, U, B>(
    mut attempt: A,
    sleep: S,
    is_unavailable: U,
    may_retry: B,
    policy: RetryPolicy,
) -> ReadOutcome<T, E>
where
    A: FnMut() -> AF,
    AF: Future<Output = Result<T, E>>,
    S: Fn(Duration) -> SF,
    SF: Future<Output = ()>,
    U: FnOnce(&T) -> bool,
    B: FnOnce() -> bool,
{
    let first = bounded(attempt(), &sleep, policy.ttfb_timeout).await;
    let due = match (&first, policy.unavailable_delay) {
        (Ok(response), Some(_)) => is_unavailable(response),
        (Ok(_), None) => false,
        (Err(_), _) => policy.ttfb_timeout.is_some(),
    };
    if !due {
        return ReadOutcome::first(first, false);
    }
    if !may_retry() {
        return ReadOutcome::first(first, true);
    }
    match first {
        Ok(response) => {
            let delay = policy.unavailable_delay.unwrap_or_default();
            sleep(delay).await;
            let retried_after = Some(Retried::Unavailable { delay });
            match bounded(attempt(), &sleep, policy.ttfb_timeout).await {
                Ok(retry) => ReadOutcome {
                    result: Ok(retry),
                    retried_after,
                    retry_missed: None,
                    budget_denied: false,
                },
                Err(miss) => ReadOutcome {
                    result: Ok(response),
                    retried_after,
                    retry_missed: Some(miss),
                    budget_denied: false,
                },
            }
        }
        Err(miss) => ReadOutcome {
            result: bounded(attempt(), &sleep, policy.ttfb_timeout).await,
            retried_after: Some(Retried::Missed(miss)),
            retry_missed: None,
            budget_denied: false,
        },
    }
}

async fn bounded<T, E, S, SF>(
    attempt: impl Future<Output = Result<T, E>>,
    sleep: &S,
    timeout: Option<Duration>,
) -> Result<T, Miss<E>>
where
    S: Fn(Duration) -> SF,
    SF: Future<Output = ()>,
{
    let Some(timeout) = timeout else {
        return attempt.await.map_err(Miss::Failed);
    };
    let attempt = std::pin::pin!(attempt);
    let timer = std::pin::pin!(sleep(timeout));
    match select(attempt, timer).await {
        Either::Left((result, _)) => result.map_err(Miss::Failed),
        Either::Right(_) => Err(Miss::TimedOut),
    }
}

#[cfg(target_arch = "wasm32")]
pub use worker_backend::ReadRetryBackend;

#[cfg(target_arch = "wasm32")]
mod worker_backend {
    use super::{is_retryable_read, read_with_retry, DelayRange, Miss, RetryBudget, RetryPolicy};
    use bytes::Bytes;
    use http::HeaderMap;
    use multistore::backend::{ForwardResponse, ProxyBackend, RawResponse};
    use multistore::error::ProxyError;
    use multistore::route_handler::ForwardRequest;
    use multistore::types::BucketConfig;
    use multistore_cf_workers::{JsBody, WorkerBackend};
    use object_store::list::PaginatedListStore;
    use object_store::signer::Signer;
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::time::Duration;

    thread_local! {
        /// This isolate's retry budget. A Worker isolate runs one thread, so
        /// every request it serves shares it.
        static BUDGET: RefCell<RetryBudget> = RefCell::new(RetryBudget::default());
    }

    /// [`WorkerBackend`] with backend reads bounded and retried once. See the
    /// module docs. With both knobs `None` it forwards everything untouched.
    #[derive(Clone)]
    pub struct ReadRetryBackend {
        pub inner: WorkerBackend,
        /// Time to first byte allowed each read; `None` never retries a hang.
        pub ttfb_timeout: Option<Duration>,
        /// Delay range before retrying a backend `503`; `None` relays it.
        pub unavailable_delay: Option<DelayRange>,
        /// Retries allowed as a share of the isolate's recent backend reads.
        pub budget_ratio: f64,
    }

    impl ProxyBackend for ReadRetryBackend {
        type ResponseBody = web_sys::Response;
        type Body = JsBody;

        async fn forward(
            &self,
            request: ForwardRequest,
            body: JsBody,
        ) -> Result<ForwardResponse<web_sys::Response>, ProxyError> {
            let policy = RetryPolicy {
                ttfb_timeout: self.ttfb_timeout,
                unavailable_delay: self
                    .unavailable_delay
                    .map(|range| range.at(js_sys::Math::random())),
            };
            let retryable = is_retryable_read(&request.method, body.stream().is_some());
            if !retryable || (policy.ttfb_timeout.is_none() && policy.unavailable_delay.is_none()) {
                return self.inner.forward(request, body).await;
            }
            let start = js_sys::Date::now();
            BUDGET.with(|b| b.borrow_mut().record_read(start));
            // The first 503's S3 request id, logged with the retry.
            let first_amz_request_id = RefCell::new(String::new());
            let outcome = read_with_retry(
                || {
                    let request = ForwardRequest {
                        method: request.method.clone(),
                        url: request.url.clone(),
                        headers: request.headers.clone(),
                        request_id: request.request_id.clone(),
                    };
                    self.inner.forward(request, JsBody::new(None))
                },
                worker::Delay::from,
                |response: &ForwardResponse<web_sys::Response>| {
                    if response.status != 503 {
                        return false;
                    }
                    if let Some(id) = response
                        .headers
                        .get("x-amz-request-id")
                        .and_then(|v| v.to_str().ok())
                    {
                        *first_amz_request_id.borrow_mut() = id.to_string();
                    }
                    true
                },
                || {
                    BUDGET.with(|b| {
                        b.borrow_mut()
                            .try_spend(js_sys::Date::now(), self.budget_ratio)
                    })
                },
                policy,
            )
            .await;
            if outcome.budget_denied {
                let (first, status) = match &outcome.result {
                    Ok(response) => ("unavailable", response.status),
                    Err(miss) => (miss.label(), 0),
                };
                let (window_reads, window_retries) =
                    BUDGET.with(|b| b.borrow().usage(js_sys::Date::now()));
                tracing::warn!(
                    request_id = %request.request_id,
                    method = %request.method,
                    backend_host = request.url.host_str().unwrap_or_default(),
                    backend_path = request.url.path(),
                    first,
                    first_amz_request_id = %first_amz_request_id.borrow(),
                    status,
                    window_reads,
                    window_retries,
                    budget_ratio = self.budget_ratio,
                    "backend read retry skipped: budget exhausted"
                );
            }
            if let Some(first) = &outcome.retried_after {
                let (retry, status) = match (&outcome.retry_missed, &outcome.result) {
                    (Some(miss), Ok(response)) => (miss.label(), response.status),
                    (_, Ok(response)) => ("ok", response.status),
                    (_, Err(miss)) => (miss.label(), 0),
                };
                let first_error = match first {
                    super::Retried::Missed(Miss::Failed(e)) => e.to_string(),
                    _ => String::new(),
                };
                let delay_ms = match first {
                    super::Retried::Unavailable { delay } => delay.as_millis() as u64,
                    super::Retried::Missed(_) => 0,
                };
                // Host and path only: the query string carries the presigned
                // signature.
                tracing::warn!(
                    request_id = %request.request_id,
                    method = %request.method,
                    backend_host = request.url.host_str().unwrap_or_default(),
                    backend_path = request.url.path(),
                    first = first.label(),
                    first_error,
                    first_amz_request_id = %first_amz_request_id.borrow(),
                    delay_ms,
                    retry,
                    status,
                    ttfb_timeout_ms = policy.ttfb_timeout.map_or(0, |t| t.as_millis() as u64),
                    duration_ms = js_sys::Date::now() - start,
                    "backend read retried"
                );
            }
            let budget_denied = outcome.budget_denied;
            outcome.result.map_err(|miss| match miss {
                Miss::Failed(e) => e,
                Miss::TimedOut => ProxyError::BackendError(format!(
                    "backend sent no response within {} ms, {}",
                    policy.ttfb_timeout.unwrap_or_default().as_millis(),
                    if budget_denied {
                        "and the retry budget is exhausted"
                    } else {
                        "twice"
                    }
                )),
            })
        }

        fn create_paginated_store(
            &self,
            config: &BucketConfig,
        ) -> Result<Box<dyn PaginatedListStore>, ProxyError> {
            self.inner.create_paginated_store(config)
        }

        fn create_signer(&self, config: &BucketConfig) -> Result<Arc<dyn Signer>, ProxyError> {
            self.inner.create_signer(config)
        }

        async fn send_raw(
            &self,
            method: http::Method,
            url: String,
            headers: HeaderMap,
            body: Bytes,
        ) -> Result<RawResponse, ProxyError> {
            self.inner.send_raw(method, url, headers, body).await
        }
    }
}
