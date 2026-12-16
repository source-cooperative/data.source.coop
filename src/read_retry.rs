//! Bounded time to first byte for backend reads, with one retry (#294).
//!
//! A Worker subrequest to S3 can hang for 20–90 s before Cloudflare answers it
//! with a minted `520`/`522`/`525` (#294, #206). Nothing on our side bounded
//! that wait, so the reader stalled for the whole time. [`ReadRetryBackend`]
//! wraps the multistore backend: a `GET` or `HEAD` whose response headers
//! don't arrive within `BACKEND_TTFB_TIMEOUT_MS` (10 s by default), or whose
//! fetch fails outright, is sent once more. A second miss answers `503`
//! `ServiceUnavailable`, which S3 SDKs retry.
//!
//! The bound covers the fetch up to its response headers only. Once they
//! arrive, the body streams to the client unbounded, so a long range read or a
//! large object is never cut short. Writes and any request with a body are
//! forwarded untouched: a streamed body can't be replayed and a write isn't
//! idempotent.
//!
//! The retry is a new subrequest. The hung one is abandoned rather than
//! aborted, since multistore's `WorkerBackend` gives no handle on its fetch; it
//! still holds its connection, so the retry can't reuse it, and the runtime
//! cancels it when the invocation ends. The timer is the runtime's own
//! `setTimeout` (`worker::Delay`): tokio timers panic on wasm.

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

/// What a bounded read came to: its result and, when it was retried, why the
/// first attempt missed.
#[derive(Debug)]
pub struct ReadOutcome<T, E> {
    pub result: Result<T, Miss<E>>,
    pub retried_after: Option<Miss<E>>,
}

/// Run `attempt` with each try bounded by `sleep(timeout)`, retrying once if
/// the first misses. `sleep` is the runtime's timer, passed in so the policy
/// runs under any executor.
pub async fn read_with_retry<T, E, A, AF, S, SF>(
    mut attempt: A,
    sleep: S,
    timeout: Duration,
) -> ReadOutcome<T, E>
where
    A: FnMut() -> AF,
    AF: Future<Output = Result<T, E>>,
    S: Fn(Duration) -> SF,
    SF: Future<Output = ()>,
{
    let first = bounded(attempt(), sleep(timeout)).await;
    let miss = match first {
        Ok(response) => {
            return ReadOutcome {
                result: Ok(response),
                retried_after: None,
            }
        }
        Err(miss) => miss,
    };
    ReadOutcome {
        result: bounded(attempt(), sleep(timeout)).await,
        retried_after: Some(miss),
    }
}

async fn bounded<T, E>(
    attempt: impl Future<Output = Result<T, E>>,
    timer: impl Future<Output = ()>,
) -> Result<T, Miss<E>> {
    let attempt = std::pin::pin!(attempt);
    let timer = std::pin::pin!(timer);
    match select(attempt, timer).await {
        Either::Left((result, _)) => result.map_err(Miss::Failed),
        Either::Right(_) => Err(Miss::TimedOut),
    }
}

#[cfg(target_arch = "wasm32")]
pub use worker_backend::ReadRetryBackend;

#[cfg(target_arch = "wasm32")]
mod worker_backend {
    use super::{is_retryable_read, read_with_retry, Miss};
    use bytes::Bytes;
    use http::HeaderMap;
    use multistore::backend::{ForwardResponse, ProxyBackend, RawResponse};
    use multistore::error::ProxyError;
    use multistore::route_handler::ForwardRequest;
    use multistore::types::BucketConfig;
    use multistore_cf_workers::{JsBody, WorkerBackend};
    use object_store::list::PaginatedListStore;
    use object_store::signer::Signer;
    use std::sync::Arc;
    use std::time::Duration;

    /// [`WorkerBackend`] with backend reads bounded and retried once. See the
    /// module docs. `ttfb_timeout: None` forwards everything untouched.
    #[derive(Clone)]
    pub struct ReadRetryBackend {
        pub inner: WorkerBackend,
        pub ttfb_timeout: Option<Duration>,
    }

    impl ProxyBackend for ReadRetryBackend {
        type ResponseBody = web_sys::Response;
        type Body = JsBody;

        async fn forward(
            &self,
            request: ForwardRequest,
            body: JsBody,
        ) -> Result<ForwardResponse<web_sys::Response>, ProxyError> {
            let timeout = match self.ttfb_timeout {
                Some(t) if is_retryable_read(&request.method, body.stream().is_some()) => t,
                _ => return self.inner.forward(request, body).await,
            };
            let start = js_sys::Date::now();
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
                timeout,
            )
            .await;
            if let Some(first) = &outcome.retried_after {
                let (retry, status) = match &outcome.result {
                    Ok(response) => ("ok", response.status),
                    Err(miss) => (miss.label(), 0),
                };
                let first_error = match first {
                    Miss::Failed(e) => e.to_string(),
                    Miss::TimedOut => String::new(),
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
                    retry,
                    status,
                    ttfb_timeout_ms = timeout.as_millis() as u64,
                    duration_ms = js_sys::Date::now() - start,
                    "backend read retried"
                );
            }
            outcome.result.map_err(|miss| match miss {
                Miss::Failed(e) => e,
                Miss::TimedOut => ProxyError::BackendError(format!(
                    "backend sent no response within {} ms, twice",
                    timeout.as_millis()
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
