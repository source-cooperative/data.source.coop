//! Cloudflare Cache API wrapper for Source Cooperative API responses.
//!
//! Each public function caches one API call type with its own TTL.
//! Adjust the `*_CACHE_SECS` constants to tune per-datatype expiry.

use super::auth::ApiCaller;
use super::types::{DataConnection, SourceProduct, SourceProductList};
use crate::freshness::{is_fresh, leased_cached_at, LEASE_SECS};
use crate::keys::KeyStanding;
use multistore::error::ProxyError;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

/// Percent-encode set for a single URL path segment: everything except the
/// RFC 3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`). Ordinary
/// account/product slugs pass through byte-identical, while a decoded `?`,
/// `#`, `&`, `/`, or space — which the request path is decoded into before
/// segmentation — is encoded so it cannot inject into the upstream API URL or
/// forge a colliding cache key.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

// ── Per-datatype TTLs ──────────────────────────────────────────────
// Tune these to control how long each API response is cached at the edge.

/// Product metadata (`/api/v1/products/{account}/{product}`).
const PRODUCT_CACHE_SECS: u32 = 300; // 5 minutes

/// A single data connection (`/api/v1/data-connections/{id}`). Matches product
/// metadata: a per-id response is subject-authorized, so the TTL is an
/// authorization-revocation lag, not just a freshness knob.
///
/// Longer than `PERMISSIONS_CACHE_SECS` on purpose, even though `read_only`
/// gates writes from here. This is fetched on *every* request (read and write),
/// so a short TTL taxes the read path; flipping a connection read-only freezes
/// *all* writers and is a deliberate admin act where ~5 min lag is acceptable.
/// Revoking a single (e.g. compromised) account's write grant is the urgent
/// case, and that rides the 60s permission TTL, not this one.
const DATA_CONNECTION_CACHE_SECS: u32 = 300; // 5 minutes

/// Product list for an account (`/api/v1/products/{account}`).
const PRODUCT_LIST_CACHE_SECS: u32 = 60; // 1 minute

/// Caller's permissions on a product (`.../permissions`). Short: it gates writes,
/// so a revoked grant should stop taking effect quickly.
const PERMISSIONS_CACHE_SECS: u32 = 60; // 1 minute

/// A presented API key's standing (`/service-account-keys/exchanges`). The
/// permissions TTL, for the same reason: it gates access, so a revoked key
/// should stop being exchangeable quickly (ADR-013). Inactive answers are
/// cached too — an unknown key costs one lookup a minute, not one a request.
const KEY_STANDING_CACHE_SECS: u32 = 60; // 1 minute

/// Whether an account trusts a platform token's issuer and subject
/// (`/accounts/{id}/trusts/exchanges`). The permissions TTL, for the same
/// reason: a trust that is removed should stop minting quickly (ADR-014).
const TRUST_CACHE_SECS: u32 = 60; // 1 minute

/// A refusal from the trusts route: long enough that replaying one token its
/// account does not trust costs about one lookup per 10 seconds per data
/// center, and short enough that a trust just added works within seconds.
const REFUSED_TRUST_CACHE_SECS: u32 = 10;

// ── Public cache functions ─────────────────────────────────────────

/// Fetch a single product's metadata, cached for `PRODUCT_CACHE_SECS`.
pub async fn get_or_fetch_product(
    api_base_url: &str,
    account: &str,
    product: &str,
    api_auth: &crate::ApiAuth,
    request_id: &str,
    subject: Option<&str>,
) -> Result<SourceProduct, ProxyError> {
    let api_url = format!(
        "{}/api/v1/products/{}/{}",
        api_base_url,
        utf8_percent_encode(account, PATH_SEGMENT),
        utf8_percent_encode(product, PATH_SEGMENT),
    );
    let cache_key = cache_key_with_subject(&api_url, subject);
    cached_fetch(
        &cache_key,
        &api_url,
        "GET",
        None,
        PRODUCT_CACHE_SECS,
        api_auth,
        request_id,
        subject.into(),
    )
    .await
}

/// Fetch the authenticated caller's permissions on a product, cached for
/// `PERMISSIONS_CACHE_SECS`. Returns the permission strings the API grants for
/// the caller (e.g. `["read", "write"]`); writes are gated on `"write"`.
pub async fn get_or_fetch_permissions(
    api_base_url: &str,
    account: &str,
    product: &str,
    api_auth: &crate::ApiAuth,
    request_id: &str,
    subject: &str,
) -> Result<Vec<String>, ProxyError> {
    let api_url = format!(
        "{}/api/v1/products/{}/{}/permissions",
        api_base_url,
        utf8_percent_encode(account, PATH_SEGMENT),
        utf8_percent_encode(product, PATH_SEGMENT),
    );
    let cache_key = cache_key_with_subject(&api_url, Some(subject));
    cached_fetch(
        &cache_key,
        &api_url,
        "GET",
        None,
        PERMISSIONS_CACHE_SECS,
        api_auth,
        request_id,
        ApiCaller::Account(subject),
    )
    .await
}

/// Fetch a single data connection by id, cached for `DATA_CONNECTION_CACHE_SECS`.
///
/// Resolving by id (rather than scanning a cached full list) lets the
/// subject-scoped Source API authorize this exact connection: a caller not
/// entitled to it gets 404/403, surfaced as `BucketNotFound` / `AccessDenied`.
/// A just-created connection resolves on first reference — there is no stale
/// list to fall behind, so no force-refresh dance is needed.
pub async fn get_or_fetch_data_connection(
    api_base_url: &str,
    connection_id: &str,
    api_auth: &crate::ApiAuth,
    request_id: &str,
    subject: Option<&str>,
) -> Result<DataConnection, ProxyError> {
    let api_url = format!(
        "{}/api/v1/data-connections/{}",
        api_base_url,
        utf8_percent_encode(connection_id, PATH_SEGMENT),
    );
    let cache_key = cache_key_with_subject(&api_url, subject);
    cached_fetch(
        &cache_key,
        &api_url,
        "GET",
        None,
        DATA_CONNECTION_CACHE_SECS,
        api_auth,
        request_id,
        subject.into(),
    )
    .await
}

/// Fetch one page of an account's product list, cached for
/// `PRODUCT_LIST_CACHE_SECS`: the first page, or the one `cursor` names.
pub async fn get_or_fetch_product_list(
    api_base_url: &str,
    account: &str,
    api_auth: &crate::ApiAuth,
    request_id: &str,
    subject: Option<&str>,
    cursor: Option<&str>,
) -> Result<SourceProductList, ProxyError> {
    let mut api_url = format!(
        "{}/api/v1/products/{}?limit=100",
        api_base_url,
        utf8_percent_encode(account, PATH_SEGMENT),
    );
    if let Some(cursor) = cursor {
        api_url.push_str("&cursor=");
        api_url.extend(utf8_percent_encode(cursor, NON_ALPHANUMERIC));
    }
    let cache_key = cache_key_with_subject(&api_url, subject);
    cached_fetch(
        &cache_key,
        &api_url,
        "GET",
        None,
        PRODUCT_LIST_CACHE_SECS,
        api_auth,
        request_id,
        subject.into(),
    )
    .await
}

/// A presented API key's standing, cached for `KEY_STANDING_CACHE_SECS`,
/// looked up by the key's hash — the key itself never leaves the proxy.
/// Asked as the proxy itself: nothing names an account before the answer.
/// A POST, because the API records the use as it answers; the route answers
/// 200 for any well-formed hash, inactive ones included, so the cache holds
/// every answer alike.
pub async fn get_or_fetch_key_standing(
    api_base_url: &str,
    key_hash: &str,
    api_auth: &crate::ApiAuth,
    request_id: &str,
) -> Result<KeyStanding, ProxyError> {
    let api_url = format!("{}/api/v1/service-account-keys/exchanges", api_base_url);
    // The Cache API keys on URLs; the base URL scopes the entry to this
    // environment's API, and the hash is the only thing that varies.
    let cache_key = format!("{api_url}?key_hash={key_hash}");
    let body = serde_json::json!({ "key_hash": key_hash }).to_string();
    cached_fetch(
        &cache_key,
        &api_url,
        "POST",
        Some(&body),
        KEY_STANDING_CACHE_SECS,
        api_auth,
        request_id,
        ApiCaller::Proxy,
    )
    .await
}

/// Whether `account` trusts `issuer`'s `subject` to act as it: `Ok` if so,
/// `AccessDenied` if not, the way a role's own trust policy decides an
/// assume-role call. Asked as the account itself. The route says yes with a
/// 200, cached for `TRUST_CACHE_SECS` like every 200, and no with a 403 (a 401
/// for an account it cannot resolve), which `cached_fetch` leaves uncached and
/// this caches as `{"trusted":false}` for `REFUSED_TRUST_CACHE_SECS`.
pub async fn get_or_fetch_trust(
    api_base_url: &str,
    account: &str,
    issuer: &str,
    subject: &str,
    api_auth: &crate::ApiAuth,
    request_id: &str,
) -> Result<(), ProxyError> {
    let (api_url, cache_key) = trust_urls(api_base_url, account, issuer, subject);
    let body = serde_json::json!({ "issuer": issuer, "subject": subject }).to_string();
    let answer = cached_fetch::<TrustAnswer>(
        &cache_key,
        &api_url,
        "POST",
        Some(&body),
        TRUST_CACHE_SECS,
        api_auth,
        request_id,
        ApiCaller::Account(account),
    )
    .await;
    let trusted = match answer {
        Ok(answer) => answer.trusted,
        Err(ProxyError::AccessDenied) => {
            let refused = r#"{"trusted":false}"#;
            cache_put(
                &worker::Cache::default(),
                &cache_key,
                refused,
                REFUSED_TRUST_CACHE_SECS,
                None,
            )
            .await;
            false
        }
        Err(e) => return Err(e),
    };
    // ponytail: a 200 saying no (which the route never sends) is held for
    // TRUST_CACHE_SECS like any 200; still refused, only slower to flip to yes.
    trusted.then_some(()).ok_or(ProxyError::AccessDenied)
}

/// The answer `get_or_fetch_trust` has cached, if any, without asking the
/// Source API: so a caller can spend its rate limit only on a real lookup.
pub async fn cached_trust(
    api_base_url: &str,
    account: &str,
    issuer: &str,
    subject: &str,
) -> Option<Result<(), ProxyError>> {
    let (_, cache_key) = trust_urls(api_base_url, account, issuer, subject);
    let mut cached = worker::Cache::default()
        .get(&cache_key, false)
        .await
        .ok()??;
    // Past its TTL there is no answer to give: the lookup that follows takes
    // the lease and refreshes it.
    if !is_fresh(cached_at(&cached), now_secs(), TRUST_CACHE_SECS.into()) {
        return None;
    }
    let answer: TrustAnswer = serde_json::from_str(&cached.text().await.ok()?).ok()?;
    Some(answer.trusted.then_some(()).ok_or(ProxyError::AccessDenied))
}

/// The trusts route for `account`, and the cache key for its answer about
/// `issuer`'s `subject`. The Cache API keys on URLs: the account is in the
/// path, and the issuer and subject vary with it.
fn trust_urls(api_base_url: &str, account: &str, issuer: &str, subject: &str) -> (String, String) {
    let api_url = format!(
        "{}/api/v1/accounts/{}/trusts/exchanges",
        api_base_url,
        utf8_percent_encode(account, PATH_SEGMENT),
    );
    let cache_key = format!(
        "{api_url}?issuer={}&subject={}",
        utf8_percent_encode(issuer, PATH_SEGMENT),
        utf8_percent_encode(subject, PATH_SEGMENT),
    );
    (api_url, cache_key)
}

/// The trusts route's answer. Its status already says yes (200) or no (403,
/// an RFC 9457 `forbidden` problem that also says `trusted: false`); the
/// body of a 200 is read too, so that a 200 saying no still mints nothing.
#[derive(serde::Deserialize)]
struct TrustAnswer {
    trusted: bool,
}

// ── Internal helpers ──────────────────────────────────────────────

/// Build a cache key that includes the caller's identity so that
/// responses for different users (or anonymous vs authenticated) are
/// cached separately.
fn cache_key_with_subject(api_url: &str, subject: Option<&str>) -> String {
    match subject {
        // Percent-encode the subject so the cache key is always a well-formed
        // URL. Principal names can contain spaces, `&`, `#`, or non-ASCII, any
        // of which would otherwise corrupt the key or collide distinct subjects.
        // Percent-encoding is injective and URL-safe, so each subject maps to a
        // unique key.
        Some(subj) => {
            let encoded = utf8_percent_encode(subj, PATH_SEGMENT);
            // Callers always pass query-free URLs (path segments are
            // percent-encoded above), so `?` is the separator.
            format!("{api_url}?subject={encoded}")
        }
        None => api_url.to_string(),
    }
}

/// Generic cache-or-fetch: check the Cache API, return cached JSON on hit,
/// otherwise fetch from `api_url` with `method` (and a JSON `body`, if any),
/// store in cache with the given TTL, and return the deserialized result.
///
/// The first request to find an entry past its TTL takes a lease (see
/// `crate::freshness`): it stores the entry again as fresh for `LEASE_SECS`,
/// then refreshes it. Without the lease, every request that arrives while that
/// refresh is in flight misses too, and a busy product sends the API hundreds
/// of calls at each expiry.
#[allow(clippy::too_many_arguments)]
async fn cached_fetch<T: serde::de::DeserializeOwned>(
    cache_key: &str,
    api_url: &str,
    method: &str,
    body: Option<&str>,
    ttl_secs: u32,
    api_auth: &crate::ApiAuth,
    request_id: &str,
    caller: ApiCaller<'_>,
) -> Result<T, ProxyError> {
    let span = tracing::info_span!(
        "cached_fetch",
        cache_key = %cache_key,
        cache_hit = tracing::field::Empty,
        api_status = tracing::field::Empty,
    );
    let _guard = span.enter();

    let cache = worker::Cache::default();
    let mut leased = false;

    // ── Cache hit ──────────────────────────────────────────────
    if let Some(mut cached_resp) = cache
        .get(cache_key, false)
        .await
        .map_err(|e| ProxyError::Internal(format!("cache get failed: {}", e)))?
    {
        let cached_at = cached_at(&cached_resp);
        let text = cached_resp
            .text()
            .await
            .map_err(|e| ProxyError::Internal(format!("cache body read failed: {}", e)))?;
        let now = now_secs();
        if is_fresh(cached_at, now, ttl_secs.into()) {
            span.record("cache_hit", true);
            return serde_json::from_str(&text)
                .map_err(|e| ProxyError::Internal(format!("cache JSON parse failed: {}", e)));
        }
        // Past its TTL: hold the other requests off while this one refreshes.
        cache_put(
            &cache,
            cache_key,
            &text,
            LEASE_SECS as u32,
            Some(leased_cached_at(now, ttl_secs.into())),
        )
        .await;
        leased = true;
    }

    // ── Cache miss — fetch from API ────────────────────────────
    span.record("cache_hit", false);
    let init = web_sys::RequestInit::new();
    init.set_method(method);
    let req_headers = web_sys::Headers::new()
        .map_err(|e| ProxyError::Internal(format!("headers build failed: {:?}", e)))?;
    // Only authenticate to the API when we have an identified caller.
    // Anonymous proxy requests hit the API without credentials.
    if let Some(auth_value) = api_auth.authorization_header_for(caller) {
        req_headers
            .set("Authorization", &auth_value)
            .map_err(|e| ProxyError::Internal(format!("header set failed: {:?}", e)))?;
    }
    if let Some(body) = body {
        req_headers
            .set("content-type", "application/json")
            .map_err(|e| ProxyError::Internal(format!("header set failed: {:?}", e)))?;
        init.set_body(&wasm_bindgen::JsValue::from_str(body));
    }
    if !request_id.is_empty() {
        let _ = req_headers.set("x-request-id", request_id);
    }
    let _ = req_headers.set("traceparent", &api_auth.traceparent());
    init.set_headers(&req_headers);
    let req = web_sys::Request::new_with_str_and_init(api_url, &init)
        .map_err(|e| ProxyError::Internal(format!("request build failed: {:?}", e)))?;
    let worker_req: worker::Request = req.into();
    let mut resp = worker::Fetch::Request(worker_req)
        .send()
        .await
        .map_err(|e| ProxyError::Internal(format!("api fetch failed: {}", e)))?;

    let status = resp.status_code();
    span.record("api_status", status);
    // The API now refuses what the lease is holding, so the others must stop
    // using it.
    if leased && matches!(status, 401 | 403 | 404) {
        let _ = cache.delete(cache_key, false).await;
    }
    match status {
        200 => {}
        404 => return Err(ProxyError::BucketNotFound("not found".into())),
        // Upstream rejected our credentials (or the resource requires auth we
        // don't have). Surface this as an S3 permissions error rather than a
        // server fault.
        401 | 403 => return Err(ProxyError::AccessDenied),
        _ => {
            return Err(ProxyError::Internal(format!(
                "API returned {} for {}",
                status, api_url
            )))
        }
    }

    let text = resp
        .text()
        .await
        .map_err(|e| ProxyError::Internal(format!("body read failed: {}", e)))?;

    // ── Deserialize first, then cache only on success ──────────
    let result: T = serde_json::from_str(&text)
        .map_err(|e| ProxyError::Internal(format!("JSON parse failed: {} for {}", e, api_url)))?;

    // Kept `LEASE_SECS` past its TTL, so a request that finds it expired can
    // take the lease instead of finding nothing.
    cache_put(
        &cache,
        cache_key,
        &text,
        ttl_secs + LEASE_SECS as u32,
        Some(now_secs()),
    )
    .await;
    Ok(result)
}

/// The header that holds the time an entry was fetched, in Unix seconds.
const CACHED_AT_HEADER: &str = "x-cached-at";

fn now_secs() -> u64 {
    (js_sys::Date::now() / 1000.0) as u64
}

/// When `cached` was fetched, or `None` for an entry with no stamp.
fn cached_at(cached: &worker::Response) -> Option<u64> {
    cached
        .headers()
        .get(CACHED_AT_HEADER)
        .ok()
        .flatten()
        .and_then(|v| v.parse().ok())
}

/// Store `text` under `cache_key` for `max_age_secs`, stamped with `cached_at`
/// when `cached_fetch` will judge its freshness. A failed put costs only a
/// later lookup, so it is logged rather than returned.
async fn cache_put(
    cache: &worker::Cache,
    cache_key: &str,
    text: &str,
    max_age_secs: u32,
    cached_at: Option<u64>,
) {
    let headers = worker::Headers::new();
    let _ = headers.set("content-type", "application/json");
    let _ = headers.set("cache-control", &format!("max-age={}", max_age_secs));
    if let Some(at) = cached_at {
        let _ = headers.set(CACHED_AT_HEADER, &at.to_string());
    }
    if let Ok(cache_resp) = worker::Response::ok(text) {
        let cache_resp = cache_resp.with_headers(headers);
        if let Err(e) = cache.put(cache_key, cache_resp).await {
            tracing::warn!("cache put failed: {}", e);
        }
    }
}
