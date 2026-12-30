//! Route handlers for Source Coop-specific endpoints.
//!
//! These handlers are registered with the gateway's Router so that
//! custom endpoints are checked before the S3 proxy pipeline runs.

use multistore::api::list::parse_list_query_params;
use multistore::api::response::{ErrorResponse, ListBucketResult, ListCommonPrefix};
use multistore::error::ProxyError;
use multistore::route_handler::{
    ProxyResponseBody, ProxyResult, RequestInfo, RouteHandler, RouteHandlerFuture,
};

use crate::pagination::paginate_prefixes;
use crate::source_api::SourceCoopRegistry;

const VERSION: &str = env!("CARGO_PKG_VERSION");

// ── IndexHandler ────────────────────────────────────────────────────

/// Returns a version string for `GET /`, and the same headers with no body
/// for `HEAD /`. Uptime monitors probe the root with `HEAD`; left to the
/// gateway it is an unsupported S3 operation, a 400 and a WARN line each time.
pub struct IndexHandler;

impl RouteHandler for IndexHandler {
    fn handle<'a>(&'a self, req: &'a RequestInfo<'a>) -> RouteHandlerFuture<'a> {
        Box::pin(async move {
            if req.method != http::Method::GET && req.method != http::Method::HEAD {
                return None;
            }
            let mut result =
                ProxyResult::json(200, format!("Source Cooperative Data Proxy v{}", VERSION));
            if req.method == http::Method::HEAD {
                result.body = ProxyResponseBody::Empty;
            }
            Some(result)
        })
    }
}

// ── AccountListHandler ──────────────────────────────────────────────

/// Lists products for an account at `GET /{bucket}?list-type=2`.
///
/// Falls through to the gateway when the bucket param contains the
/// separator (meaning it's already a rewritten `account:product` path),
/// or when the request isn't a list operation.
pub struct AccountListHandler {
    registry: SourceCoopRegistry,
}

impl AccountListHandler {
    pub fn new(registry: SourceCoopRegistry) -> Self {
        Self { registry }
    }
}

impl RouteHandler for AccountListHandler {
    fn handle<'a>(&'a self, req: &'a RequestInfo<'a>) -> RouteHandlerFuture<'a> {
        Box::pin(async move {
            let bucket = match req.params.get("bucket") {
                Some(b) => b,
                None => return None,
            };

            // Already rewritten (e.g. "cholmes:admin-boundaries") → fall through
            if bucket.contains(crate::BUCKET_SEPARATOR) {
                return None;
            }

            // Only handle list requests (must have list-type= query param)
            let query_str = req.query.unwrap_or("");
            if !query_str.split('&').any(|p| p.starts_with("list-type=")) {
                return None;
            }

            // List products for this account
            let account = bucket;
            match self.registry.list_products(account).await {
                Ok(products) => {
                    let params = parse_list_query_params(req.query);
                    let all_prefixes: Vec<String> =
                        products.into_iter().map(|p| format!("{p}/")).collect();
                    let paginated = paginate_prefixes(all_prefixes, &params);

                    let common_prefixes: Vec<ListCommonPrefix> = paginated
                        .prefixes
                        .into_iter()
                        .map(|prefix| ListCommonPrefix { prefix })
                        .collect();

                    let result = ListBucketResult {
                        xmlns: "http://s3.amazonaws.com/doc/2006-03-01/",
                        name: account.to_string(),
                        prefix: String::new(),
                        delimiter: "/".to_string(),
                        encoding_type: params.encoding_type,
                        max_keys: params.max_keys,
                        is_truncated: paginated.is_truncated,
                        key_count: common_prefixes.len(),
                        start_after: params.start_after,
                        continuation_token: params.continuation_token,
                        next_continuation_token: paginated.next_continuation_token,
                        contents: vec![],
                        common_prefixes,
                    };

                    Some(ProxyResult::xml(200, result.to_xml()))
                }
                Err(e) => {
                    // An unknown account is the answer, not a fault: logging it
                    // at ERROR made every mistyped account name its own Workers
                    // Issue. Anything else, including the API refusing the
                    // proxy (403), is ours to look at.
                    if matches!(e, ProxyError::BucketNotFound(_)) {
                        tracing::debug!(account, "account listing: no such account");
                    } else {
                        tracing::error!(account, error = ?e, "account listing failed");
                    }
                    // Let the ProxyError variant drive the S3 error code and
                    // HTTP status (e.g. AccessDenied → 403, Internal → 500).
                    let body =
                        ErrorResponse::from_proxy_error(&e, "", &self.registry.request_id, false);
                    Some(ProxyResult {
                        error: Some(e.clone()),
                        ..ProxyResult::xml(e.status_code(), body.to_xml())
                    })
                }
            }
        })
    }
}
