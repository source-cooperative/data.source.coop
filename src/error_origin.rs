//! Where a 5xx came from: the upstream store, this proxy, or Cloudflare.
//!
//! A 5xx reaches a reader from one of three places, and each needs a different
//! fix. S3 or Azure can throttle or fail (`Origin::Upstream`). The proxy can fail
//! on its own, for example when the Source API is down (`Origin::Proxy`). Or
//! Cloudflare can mint a status such as `520` on the subrequest's egress leg
//! (`Origin::Cloudflare`). [`classify`] names the origin and a short class
//! (`s3_slowdown`, `sts_timeout`, ...) for each 5xx.
//!
//! Two inputs feed it:
//!
//! - [`Signals`]: what the response itself shows. A relayed response keeps the
//!   upstream's `x-amz-request-id`, `x-ms-request-id` or GCS's
//!   `x-guploader-uploadid`, and its body carries
//!   the store's error `Code`. The `server` header is no help: it reads
//!   `cloudflare` even when S3 answered.
//! - [`Cause`]: the `ProxyError` the gateway turned into its own error
//!   response, and the stage that raised it. The gateway logs that error and
//!   then keeps only a generic message, so [`CauseRecorder`] catches it on the
//!   way out: [`StageRecorder`] middleware around the backend-auth middleware
//!   and around dispatch, and the registry for Source API lookups.
//!
//! The origin and class go into the `server error response` log line, the
//! Analytics Engine row, and the response's `x-source-error-origin` /
//! `x-source-error-class` headers. For a transient upstream failure,
//! [`user_message`] also gives the reader a clearer S3 `<Message>`; the
//! status and S3 `<Code>` stay as the store sent them, so SDK retry logic is
//! unchanged.

use std::sync::{Arc, OnceLock};

use multistore::error::ProxyError;
use multistore::middleware::{DispatchContext, Middleware, Next};
use multistore::route_handler::HandlerAction;

/// The backend credential exchange (`AssumeRoleWithWebIdentity`) timeout, in
/// milliseconds. `lib.rs` bounds the exchange with it, and [`classify`] reads
/// a credential failure that took this long as `sts_timeout`.
pub const STS_TIMEOUT_MS: u64 = 10_000;

/// Response header naming the [`Origin`] of a 5xx.
pub const ORIGIN_HEADER: &str = "x-source-error-origin";
/// Response header naming the class of a 5xx (see [`ErrorOrigin::class`]).
pub const CLASS_HEADER: &str = "x-source-error-class";
/// `Retry-After` seconds sent with an upstream `503`.
pub const RETRY_AFTER_SECS: &str = "1";

/// Which component produced a 5xx.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The upstream store (S3, Azure, R2) or its credential broker (AWS STS)
    /// failed or throttled.
    Upstream,
    /// The proxy failed on its own: a bug, a bad configuration, or the
    /// Source API it resolves products against.
    Proxy,
    /// Cloudflare minted the status on the subrequest, with no upstream
    /// answer (for example `520` or `522`).
    Cloudflare,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Upstream => "upstream",
            Origin::Proxy => "proxy",
            Origin::Cloudflare => "cloudflare",
        }
    }
}

/// The origin and class of one 5xx.
///
/// `class` is a short, fixed snake_case name, safe to show a reader: it never
/// carries a bucket, key, credential or URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErrorOrigin {
    pub origin: Origin,
    pub class: &'static str,
}

impl ErrorOrigin {
    pub const fn new(origin: Origin, class: &'static str) -> Self {
        Self { origin, class }
    }

    /// Whether to send `Retry-After` with a response of `status`.
    pub fn retry_after(&self, status: u16) -> bool {
        self.origin == Origin::Upstream && status == 503
    }
}

/// Where in the request a recorded [`Cause`] was raised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Resolving the product against the Source API.
    Registry,
    /// The backend credential exchange (AWS STS) in the backend-auth middleware.
    BackendAuth,
    /// Dispatching the operation to the backend, for example a listing.
    Dispatch,
}

/// A `ProxyError` the gateway answered with its own error response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cause {
    pub stage: Stage,
    /// The error's S3 code, e.g. `ServiceUnavailable`.
    pub code: &'static str,
    /// The error's full text. Logged and classified, never sent to the reader.
    pub detail: String,
}

/// Holds the first 5xx [`Cause`] of one request. Clones share it.
///
/// The innermost stage records first, so an error that passes through several
/// recorders keeps the stage that raised it.
#[derive(Clone, Default)]
pub struct CauseRecorder(Arc<OnceLock<Cause>>);

impl CauseRecorder {
    /// Record `err` as raised at `stage`, unless it is not a 5xx or a cause is
    /// already recorded.
    pub fn record(&self, stage: Stage, err: &ProxyError) {
        if err.status_code() >= 500 {
            let _ = self.0.set(Cause {
                stage,
                code: err.s3_error_code(),
                detail: err.to_string(),
            });
        }
    }

    pub fn get(&self) -> Option<&Cause> {
        self.0.get()
    }
}

/// Middleware that records an error returned by the rest of the chain as
/// raised at `stage`. Register one before the backend-auth middleware
/// (`Stage::BackendAuth`) and one after it (`Stage::Dispatch`).
pub struct StageRecorder {
    pub stage: Stage,
    pub causes: CauseRecorder,
}

impl Middleware for StageRecorder {
    async fn handle<'a>(
        &'a self,
        ctx: DispatchContext<'a>,
        next: Next<'a>,
    ) -> Result<HandlerAction, ProxyError> {
        let result = next.run(ctx).await;
        if let Err(e) = &result {
            self.causes.record(self.stage, e);
        }
        result
    }
}

/// What a 5xx response shows about where it came from.
#[derive(Clone, Debug, Default)]
pub struct Signals<'a> {
    pub status: u16,
    /// The gateway relayed the backend's response, rather than building its
    /// own error response.
    pub relayed: bool,
    pub amz_request_id: &'a str,
    pub ms_request_id: &'a str,
    /// GCS's `x-guploader-uploadid`, on every response the store sends.
    pub gcs_upload_id: &'a str,
    pub content_type: &'a str,
    /// The `<Code>` of an XML error body, if there is one.
    pub code: Option<&'a str>,
    pub duration_ms: f64,
}

/// Name the origin and class of a 5xx. See the module docs.
pub fn classify(s: &Signals, cause: Option<&Cause>) -> ErrorOrigin {
    use Origin::*;
    if let Some(cause) = cause {
        return classify_cause(cause, s.duration_ms);
    }
    if !s.amz_request_id.is_empty() {
        return match (s.code, s.status) {
            (Some("SlowDown"), _) => ErrorOrigin::new(Upstream, "s3_slowdown"),
            // A HEAD has no body, so S3 says nothing about why.
            (None, 503) => ErrorOrigin::new(Upstream, "s3_503_unknown"),
            (_, 503) => ErrorOrigin::new(Upstream, "s3_unavailable"),
            _ => ErrorOrigin::new(Upstream, "s3_error"),
        };
    }
    if !s.ms_request_id.is_empty() || s.code == Some("ServerBusy") {
        return match s.code {
            Some("ServerBusy") => ErrorOrigin::new(Upstream, "azure_throttled"),
            _ => ErrorOrigin::new(Upstream, "azure_error"),
        };
    }
    if s.relayed {
        if s.gcs_upload_id.is_empty() {
            if let Some(class) = cloudflare_class(s.status) {
                return ErrorOrigin::new(Cloudflare, class);
            }
            // Cloudflare's own error pages are plain text or HTML; a store's
            // are XML, or have no body (a HEAD) and so no content type.
            if !s.content_type.is_empty() && !s.content_type.contains("xml") {
                return ErrorOrigin::new(Cloudflare, "cf_other");
            }
        }
        return match s.status {
            503 => ErrorOrigin::new(Upstream, "upstream_unavailable"),
            _ => ErrorOrigin::new(Upstream, "upstream_error"),
        };
    }
    // The gateway's own error, with no cause recorded on the way: the only
    // `503` left is a backend read that failed before any response (a dropped
    // connection, or no first byte in time).
    match s.status {
        503 => ErrorOrigin::new(Upstream, "upstream_no_response"),
        501 => ErrorOrigin::new(Proxy, "not_implemented"),
        _ => ErrorOrigin::new(Proxy, "internal"),
    }
}

fn classify_cause(cause: &Cause, duration_ms: f64) -> ErrorOrigin {
    use Origin::*;
    let has = |s: &str| cause.detail.contains(s);
    match (cause.stage, cause.code) {
        (Stage::Registry, _) => ErrorOrigin::new(Proxy, "source_api_error"),
        (_, "BackendAuthenticationFailed") if has("ProviderKeyError") || has("SigningError") => {
            ErrorOrigin::new(Proxy, "oidc_signing")
        }
        (_, "BackendAuthenticationFailed") => ErrorOrigin::new(Upstream, "sts_refused"),
        (Stage::BackendAuth, "ServiceUnavailable") => {
            if has("timed out") || has("timeout") || duration_ms >= STS_TIMEOUT_MS as f64 {
                ErrorOrigin::new(Upstream, "sts_timeout")
            } else {
                ErrorOrigin::new(Upstream, "sts_unreachable")
            }
        }
        (Stage::Dispatch, "ServiceUnavailable") => classify_backend_error(&cause.detail),
        _ => ErrorOrigin::new(Proxy, "internal"),
    }
}

/// A backend error raised while dispatching, read from `object_store`'s error
/// text (`Generic S3 error: ...`, `Generic MicrosoftAzure error: ...`).
fn classify_backend_error(detail: &str) -> ErrorOrigin {
    use Origin::*;
    let has = |s: &str| detail.contains(s);
    if has("empty path segment") || has("invalid path") {
        // A key `object_store` cannot represent: the proxy's limit, not the
        // store's.
        return ErrorOrigin::new(Proxy, "invalid_key_path");
    }
    if has("InvalidArgument") && has("Authorization") {
        return ErrorOrigin::new(Upstream, "r2_auth");
    }
    if has("MicrosoftAzure") {
        return if has("Network connection lost") {
            ErrorOrigin::new(Upstream, "azure_list_cutoff")
        } else if has("ServerBusy") || has("503") {
            ErrorOrigin::new(Upstream, "azure_throttled")
        } else {
            ErrorOrigin::new(Upstream, "azure_error")
        };
    }
    if has("SlowDown") {
        return ErrorOrigin::new(Upstream, "s3_slowdown");
    }
    if has("503") {
        return ErrorOrigin::new(Upstream, "s3_unavailable");
    }
    ErrorOrigin::new(Upstream, "backend_error")
}

/// Cloudflare's own `52x` statuses, which no store sends.
fn cloudflare_class(status: u16) -> Option<&'static str> {
    Some(match status {
        520 => "cf_520",
        521 => "cf_521",
        522 => "cf_522",
        523 => "cf_523",
        524 => "cf_524",
        525 => "cf_525",
        526 => "cf_526",
        527 => "cf_527",
        _ => return None,
    })
}

/// The S3 `<Message>` to send for a 5xx of `class`, or `None` to keep the
/// one the response has. Only transient upstream failures get one: each says
/// the store, not the proxy, failed, and whether retrying helps. Any other
/// upstream 5xx (`s3_error`, such as S3's `501 NotImplemented`) keeps the
/// store's message, which says why and that retrying won't help.
pub fn user_message(class: &str) -> Option<&'static str> {
    Some(match class {
        "s3_slowdown" | "azure_throttled" => {
            "Upstream storage is throttling requests for this dataset; retry with backoff."
        }
        "s3_unavailable" | "s3_503_unknown" | "upstream_unavailable" => {
            "Upstream storage is temporarily unavailable for this dataset; retry with backoff."
        }
        "upstream_no_response" => {
            "Upstream storage did not respond in time for this request; retry with backoff."
        }
        "azure_list_cutoff" => {
            "Upstream storage closed the connection while listing this dataset; retry, or list a narrower prefix."
        }
        "sts_timeout" | "sts_unreachable" => {
            "Timed out getting credentials for this dataset's upstream storage; retry with backoff."
        }
        _ => return None,
    })
}

/// The text of the first `<tag>` element in an XML error body.
pub fn xml_tag<'a>(body: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let start = body.find(&open)? + open.len();
    let len = body[start..].find(&format!("</{tag}>"))?;
    Some(body[start..start + len].trim())
}

#[cfg(target_arch = "wasm32")]
pub(crate) use wasm::{annotate, mark, read_error_body};

#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;
    use multistore::api::response::ErrorResponse;

    /// An upstream error body larger than this is relayed unread.
    const MAX_ERROR_BODY: u64 = 64 * 1024;

    /// The text of `response`'s error body, read only when it is small XML.
    /// Reading consumes the body, so [`annotate`] rebuilds the response from
    /// this text: once the read has started, a failed read (the upstream
    /// dropped mid-body) gives an empty text rather than `None`, so the used
    /// body is never relayed.
    // ponytail: a body with no `content-length` (chunked, as S3 often sends
    // errors) is read unbounded; refusing it would lose the `<Code>`. Stream
    // with a byte cap if a store ever sends a large chunked 5xx.
    pub(crate) async fn read_error_body(response: &web_sys::Response) -> Option<String> {
        let h = response.headers();
        let content_type = h.get("content-type").ok().flatten().unwrap_or_default();
        let length = h.get("content-length").ok().flatten();
        if !content_type.contains("xml")
            || length
                .as_deref()
                .and_then(|l| l.parse::<u64>().ok())
                .unwrap_or(0)
                > MAX_ERROR_BODY
            || response.body().is_none()
        {
            return None;
        }
        let text = worker::wasm_bindgen_futures::JsFuture::from(response.text().ok()?).await;
        Some(text.ok().and_then(|t| t.as_string()).unwrap_or_default())
    }

    /// Mark a 5xx `response` with its origin and class, and for an upstream
    /// failure with `Retry-After` and a clearer `<Message>`.
    ///
    /// `body` is the text [`read_error_body`] read, if any. A rebuilt body keeps
    /// the status, the `<Code>` and the `<RequestId>`, and drops every other
    /// field the store sent (such as `<BucketName>` or `<HostId>`), so it
    /// cannot name a backing bucket. `resource` is the path the reader asked
    /// for. Upstream headers such as `x-amz-request-id` are kept.
    pub(crate) fn annotate(
        response: web_sys::Response,
        body: Option<&str>,
        origin: &ErrorOrigin,
        resource: &str,
        request_id: &str,
    ) -> web_sys::Response {
        let message = body.and(user_message(origin.class));
        let response = match (body, message) {
            (Some(body), Some(message)) => {
                let xml = ErrorResponse {
                    code: xml_tag(body, "Code")
                        .filter(|c| !c.is_empty())
                        .unwrap_or("ServiceUnavailable")
                        .to_string(),
                    message: message.to_string(),
                    resource: resource.to_string(),
                    request_id: xml_tag(body, "RequestId")
                        .filter(|id| !id.is_empty())
                        .unwrap_or(request_id)
                        .to_string(),
                }
                .to_xml();
                rebuild(&response, Some(&xml))
            }
            (Some(body), None) => rebuild(&response, Some(body)),
            (None, _) => response,
        };
        mark(&response, origin);
        response
    }

    /// Set the origin and class headers on a 5xx `response`, and
    /// `Retry-After` on an upstream `503`.
    pub(crate) fn mark(response: &web_sys::Response, origin: &ErrorOrigin) {
        let h = response.headers();
        let _ = h.set(ORIGIN_HEADER, origin.origin.as_str());
        let _ = h.set(CLASS_HEADER, origin.class);
        if origin.retry_after(response.status()) {
            let _ = h.set("retry-after", RETRY_AFTER_SECS);
        }
    }

    /// `response` with a new body and the same status and headers, less the
    /// old `content-length`.
    fn rebuild(response: &web_sys::Response, body: Option<&str>) -> web_sys::Response {
        let headers = web_sys::Headers::new_with_headers(&response.headers())
            .unwrap_or_else(|_| web_sys::Headers::new().expect("empty Headers"));
        let _ = headers.delete("content-length");
        let init = web_sys::ResponseInit::new();
        init.set_status(response.status());
        init.set_headers(&headers);
        web_sys::Response::new_with_opt_str_and_init(body, &init).unwrap_or_else(|_| {
            web_sys::Response::new_with_opt_str_and_init(None, &init).expect("empty Response")
        })
    }
}
