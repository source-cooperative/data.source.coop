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
//! - The `ProxyError` the gateway turned into its own error response, which
//!   multistore keeps on the `ProxyResult` (`error`) while the body carries
//!   only a generic message. A Source API failure is an `Internal` like any
//!   proxy bug, so the registry flags it in [`Signals::source_api_failed`].
//!
//! The origin and class go into the `server error response` log line, the
//! Analytics Engine row, and the response's `x-source-error-origin` /
//! `x-source-error-class` headers. For a transient upstream failure,
//! [`user_message`] also gives the reader a clearer S3 `<Message>`; the
//! status and S3 `<Code>` stay as the store sent them, so SDK retry logic is
//! unchanged.

use multistore::error::ProxyError;

/// The backend credential exchange (`AssumeRoleWithWebIdentity`) timeout, in
/// milliseconds. `lib.rs` bounds the exchange with it, and [`classify`] reads
/// a credential failure that took this long as `sts_timeout`.
pub const STS_TIMEOUT_MS: u64 = 10_000;

/// Response header naming the [`Origin`] of a 5xx.
pub const ORIGIN_HEADER: &str = "x-source-error-origin";
/// Response header naming the class of a 5xx (see [`ErrorOrigin::class`]).
pub const CLASS_HEADER: &str = "x-source-error-class";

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
    /// Only a transient upstream failure gets it: multistore answers `503`
    /// for permanent ones too, such as a listing the store refused.
    pub fn retry_after(&self, status: u16) -> bool {
        self.origin == Origin::Upstream && status == 503 && user_message(self.class).is_some()
    }
}

/// What a 5xx response shows about where it came from.
#[derive(Clone, Debug, Default)]
pub struct Signals<'a> {
    pub status: u16,
    /// The status and body are the backend's reply, rather than an error
    /// response the gateway or a route handler built.
    pub relayed: bool,
    /// The request is a PUT, whose body streams to the backend.
    pub upload: bool,
    pub amz_request_id: &'a str,
    pub ms_request_id: &'a str,
    /// GCS's `x-guploader-uploadid`, on every response the store sends.
    pub gcs_upload_id: &'a str,
    /// The body is one of Cloudflare's error pages ([`is_cloudflare_page`]).
    pub cloudflare_page: bool,
    /// The `<Code>` of an XML error body, if there is one.
    pub code: Option<&'a str>,
    /// The registry's Source API lookup for the product failed with a 5xx.
    pub source_api_failed: bool,
    pub duration_ms: f64,
}

/// Name the origin and class of a 5xx. See the module docs.
///
/// `error` is the `ProxyError` behind a gateway-built response (multistore's
/// `ProxyResult::error`), `None` for a relayed one.
pub fn classify(s: &Signals, error: Option<&ProxyError>) -> ErrorOrigin {
    use Origin::*;
    if s.source_api_failed {
        return ErrorOrigin::new(Proxy, "source_api_error");
    }
    if let Some(error) = error {
        return classify_error(error, s);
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
        return match (s.code, s.status) {
            // Azure's 503 is `ServerBusy`, though a HEAD has no body to say so.
            (Some("ServerBusy"), _) | (_, 503) => ErrorOrigin::new(Upstream, "azure_throttled"),
            _ => ErrorOrigin::new(Upstream, "azure_error"),
        };
    }
    if s.relayed {
        if s.gcs_upload_id.is_empty() {
            // Cloudflare's own `52x` statuses, which no store sends. The status
            // itself is in the log line and the analytics row.
            if is_52x(s.status) {
                return ErrorOrigin::new(Cloudflare, "cf_52x");
            }
            // An HTML or plain text page is not enough: a store's own load
            // balancer sends those too. Only Cloudflare sends a `530`.
            if s.cloudflare_page || s.status == 530 {
                return ErrorOrigin::new(Cloudflare, "cf_other");
            }
        }
        return match s.status {
            503 => ErrorOrigin::new(Upstream, "upstream_unavailable"),
            _ => ErrorOrigin::new(Upstream, "upstream_error"),
        };
    }
    // A gateway-built 5xx with no error attached, which multistore's own
    // error responses always carry: read the status alone.
    match s.status {
        503 => ErrorOrigin::new(Upstream, "upstream_no_response"),
        501 => ErrorOrigin::new(Proxy, "not_implemented"),
        _ => ErrorOrigin::new(Proxy, "internal"),
    }
}

/// Cloudflare's own statuses for an origin it could not get an answer from.
fn is_52x(status: u16) -> bool {
    (520..=527).contains(&status)
}

/// Whether an error body is one of Cloudflare's own pages: `error code: NNNN`
/// in plain text, or its HTML error page.
pub fn is_cloudflare_page(body: &str) -> bool {
    body.trim_start().starts_with("error code: ")
        || body.contains("cf-error-details")
        || body.contains("Cloudflare Ray ID")
}

fn classify_error(error: &ProxyError, s: &Signals) -> ErrorOrigin {
    use Origin::*;
    match error {
        ProxyError::BackendAuthError(code) => match code.as_str() {
            "ProviderKeyError" | "SigningError" => ErrorOrigin::new(Proxy, "oidc_signing"),
            // `backend_auth::apply_backend_auth`'s codes, raised before any
            // exchange.
            "UnsupportedAuthType" | "ProviderMismatch" => {
                ErrorOrigin::new(Proxy, "connection_config")
            }
            "Throttling" | "ThrottlingException" => ErrorOrigin::new(Upstream, "sts_throttled"),
            "ServiceUnavailable" | "InternalFailure" | "IDPCommunicationError" => {
                ErrorOrigin::new(Upstream, "sts_unavailable")
            }
            _ => ErrorOrigin::new(Upstream, "sts_refused"),
        },
        ProxyError::CredentialBrokerUnavailable(detail) => {
            let has = |text: &str| detail.contains(text);
            if has("timed out") || has("timeout") || s.duration_ms >= STS_TIMEOUT_MS as f64 {
                ErrorOrigin::new(Upstream, "sts_timeout")
            } else {
                ErrorOrigin::new(Upstream, "sts_unreachable")
            }
        }
        ProxyError::BackendError(detail) => classify_backend_error(detail, s.upload),
        ProxyError::NotImplemented(_) => ErrorOrigin::new(Proxy, "not_implemented"),
        _ => ErrorOrigin::new(Proxy, "internal"),
    }
}

/// The status of the backend's reply in a backend error's text: from
/// `object_store` for a listing, from multistore for a batch delete. The text
/// also holds the request URL, with the caller's prefix, and the elapsed time,
/// so a bare search for `503` would find those.
fn reply_status(detail: &str) -> Option<u16> {
    ["non-2xx status code: ", "batch delete with status "]
        .iter()
        .find_map(|marker| detail.split_once(marker)?.1.get(..3)?.parse().ok())
}

/// A backend error raised while dispatching, read from `object_store`'s error
/// text (`Generic S3 error: ...`, `Generic MicrosoftAzure error: ...`) or
/// multistore's own.
fn classify_backend_error(detail: &str, upload: bool) -> ErrorOrigin {
    use Origin::*;
    let has = |s: &str| detail.contains(s);
    if has("Cannot perform I/O on behalf of a different request") {
        // The Workers runtime refused the call: nothing reached the store.
        return ErrorOrigin::new(Proxy, "internal");
    }
    if detail.starts_with("fetch failed") {
        // multistore-cf-workers' text for a request whose fetch failed before
        // any response: a dropped connection, or no first byte in time. An
        // upload's fetch fails the same way when the reader's body breaks off.
        return ErrorOrigin::new(
            Upstream,
            if upload {
                "upload_interrupted"
            } else {
                "upstream_no_response"
            },
        );
    }
    if has("empty path segment") || has("invalid path") {
        // A key `object_store` cannot represent: the proxy's limit, not the
        // store's.
        return ErrorOrigin::new(Proxy, "invalid_key_path");
    }
    let status = reply_status(detail);
    let code = xml_tag(detail, "Code");
    if status.is_some_and(is_52x) {
        return ErrorOrigin::new(Cloudflare, "cf_52x");
    }
    if code == Some("InvalidArgument") && has("Authorization") {
        return ErrorOrigin::new(Upstream, "r2_auth");
    }
    if detail.starts_with("Generic MicrosoftAzure error") {
        return if has("Network connection lost") {
            ErrorOrigin::new(Upstream, "azure_list_cutoff")
        } else if code == Some("ServerBusy") || status == Some(503) {
            ErrorOrigin::new(Upstream, "azure_throttled")
        } else {
            ErrorOrigin::new(Upstream, "azure_error")
        };
    }
    if detail.starts_with("Generic GCS error") {
        return match status {
            Some(503) => ErrorOrigin::new(Upstream, "upstream_unavailable"),
            _ => ErrorOrigin::new(Upstream, "upstream_error"),
        };
    }
    if code == Some("SlowDown") {
        return ErrorOrigin::new(Upstream, "s3_slowdown");
    }
    if status == Some(503) {
        return ErrorOrigin::new(Upstream, "s3_unavailable");
    }
    ErrorOrigin::new(Upstream, "backend_error")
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
        "sts_throttled" | "sts_unavailable" => {
            "The credential service for this dataset's upstream storage is busy or unavailable; retry with backoff."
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
    use futures_util::future::{select, Either};
    use multistore::api::response::ErrorResponse;
    use std::time::Duration;

    /// An upstream error body larger than this is relayed unread.
    const MAX_ERROR_BODY: u64 = 64 * 1024;

    /// How long to wait for an error body. A store that stalls partway through
    /// one must not hold up the response or its log line.
    const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(2);

    fn is_xml(response: &web_sys::Response) -> bool {
        content_type(response).contains("xml")
    }

    fn content_type(response: &web_sys::Response) -> String {
        let h = response.headers();
        h.get("content-type").ok().flatten().unwrap_or_default()
    }

    /// The text of `response`'s error body, read only when it is small XML, or
    /// the plain text or HTML of an error page. Reading consumes the body, so
    /// [`annotate`] rebuilds the response from this text: once the read has
    /// started, one that fails or stalls (the upstream dropped mid-body) gives
    /// an empty text rather than `None`, so the used body is never relayed.
    // ponytail: a body with no `content-length` (chunked, as S3 often sends
    // errors) is bounded by time alone; refusing it would lose the `<Code>`.
    // Stream with a byte cap if a store ever sends a large chunked 5xx.
    pub(crate) async fn read_error_body(response: &web_sys::Response) -> Option<String> {
        let length = response.headers().get("content-length").ok().flatten();
        if !(is_xml(response) || content_type(response).starts_with("text/"))
            || length
                .as_deref()
                .and_then(|l| l.parse::<u64>().ok())
                .unwrap_or(0)
                > MAX_ERROR_BODY
            || response.body().is_none()
        {
            return None;
        }
        let read = worker::wasm_bindgen_futures::JsFuture::from(response.text().ok()?);
        let timeout = std::pin::pin!(worker::Delay::from(ERROR_BODY_TIMEOUT));
        let text = match select(read, timeout).await {
            Either::Left((text, _)) => text.ok().and_then(|t| t.as_string()),
            Either::Right(_) => None,
        };
        Some(text.unwrap_or_default())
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
        // Only an XML body has a `<Message>` to replace.
        let message = user_message(origin.class).filter(|_| is_xml(&response));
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
    /// `Retry-After` on a transient upstream `503` that lacks one: a store's own
    /// back-off time stands.
    pub(crate) fn mark(response: &web_sys::Response, origin: &ErrorOrigin) {
        let h = response.headers();
        let _ = h.set(ORIGIN_HEADER, origin.origin.as_str());
        let _ = h.set(CLASS_HEADER, origin.class);
        if origin.retry_after(response.status()) && !h.has("retry-after").unwrap_or(false) {
            let _ = h.set("retry-after", "1");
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
