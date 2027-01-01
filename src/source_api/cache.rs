//! Cloudflare Cache API wrapper for Source Cooperative API responses, with the
//! two lookups every read makes (product and data connection) also held in the
//! isolate's memory ([`crate::lookup_memory`]).
//!
//! Each public function caches one API call type with its own TTL.
//! Adjust the `*_CACHE_SECS` constants to tune per-datatype expiry.

use super::auth::ApiCaller;
use super::types::{DataConnection, SourceProduct, SourceProductList};
use crate::keys::KeyStanding;
use crate::lookup_memory::{is_refresh_due, LookupMemory};
use multistore::error::ProxyError;
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use std::cell::RefCell;
use std::rc::Rc;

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
    remembered_fetch(
        &cache_key,
        &api_url,
        PRODUCT_CACHE_SECS,
        api_auth,
        request_id,
        subject,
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
    remembered_fetch(
        &cache_key,
        &api_url,
        DATA_CONNECTION_CACHE_SECS,
        api_auth,
        request_id,
        subject,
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

    // ── Cache hit ──────────────────────────────────────────────
    if let Some(mut cached_resp) = cache
        .get(cache_key, false)
        .await
        .map_err(|e| ProxyError::Internal(format!("cache get failed: {}", e)))?
    {
        span.record("cache_hit", true);
        let text = cached_resp
            .text()
            .await
            .map_err(|e| ProxyError::Internal(format!("cache body read failed: {}", e)))?;
        return serde_json::from_str(&text)
            .map_err(|e| ProxyError::Internal(format!("cache JSON parse failed: {}", e)));
    }

    // ── Cache miss — fetch from API ────────────────────────────
    span.record("cache_hit", false);
    let (result, text) =
        fetch_from_api(api_url, method, body, api_auth, request_id, caller, &span).await?;
    cache_put(&cache, cache_key, &text, ttl_secs).await;
    Ok(result)
}

thread_local! {
    // Workers are single-threaded; this is the isolate's memory. Borrowed only
    // for a map operation, never across an `.await`.
    static MEMORY: RefCell<LookupMemory> = RefCell::default();
}

/// When an entry's answer expires, in milliseconds since the epoch: what lets
/// an in-memory copy expire with the original.
const EXPIRES_AT_HEADER: &str = "x-expires-at";

/// `cached_fetch` for a `GET` every read makes: answered from the isolate's
/// memory, then the Cache API, then the Source API. An answer in its last
/// minute is served as it is and refreshed after the response, so a product in
/// steady use never makes a reader wait for the API. No answer is served past
/// `ttl_secs` from when the API was asked.
async fn remembered_fetch<T: serde::de::DeserializeOwned>(
    cache_key: &str,
    api_url: &str,
    ttl_secs: u32,
    api_auth: &crate::ApiAuth,
    request_id: &str,
    subject: Option<&str>,
) -> Result<T, ProxyError> {
    let span = tracing::info_span!(
        "remembered_fetch",
        cache_key = %cache_key,
        cache_hit = tracing::field::Empty,
        api_status = tracing::field::Empty,
    );
    let _guard = span.enter();

    let now = js_sys::Date::now();
    let mut answer = MEMORY.with_borrow(|m| m.get(cache_key, now));
    if answer.is_none() {
        answer = cached_answer(cache_key, ttl_secs)
            .await?
            .map(|(text, expires_at)| {
                let now = js_sys::Date::now();
                MEMORY.with_borrow_mut(|m| m.put(cache_key, &text, expires_at, now));
                Rc::from(text)
            });
    }
    span.record("cache_hit", answer.is_some());

    let Some(text) = answer else {
        let (result, text) = fetch_and_remember(
            cache_key, api_url, ttl_secs, api_auth, request_id, subject, &span,
        )
        .await?;
        // The reader has waited for the API already; the put need not add to it.
        let cache_key = cache_key.to_string();
        api_auth.in_background(async move {
            put_answer(&cache_key, &text.0, text.1, ttl_secs).await;
        });
        return Ok(result);
    };

    if MEMORY.with_borrow_mut(|m| m.claim_refresh(cache_key, js_sys::Date::now())) {
        let (cache_key, api_url) = (cache_key.to_string(), api_url.to_string());
        let (request_id, subject) = (request_id.to_string(), subject.map(str::to_string));
        let auth = api_auth.clone();
        api_auth.in_background(async move {
            refresh::<T>(
                &cache_key,
                &api_url,
                ttl_secs,
                &auth,
                &request_id,
                subject.as_deref(),
            )
            .await;
        });
    }
    serde_json::from_str(&text)
        .map_err(|e| ProxyError::Internal(format!("cache JSON parse failed: {}", e)))
}

/// Replace an answer that is about to expire. Takes a newer one from the Cache
/// API if another isolate has stored it. A refusal drops the answer here and
/// from the Cache API at once; any other failure leaves it to expire on time.
async fn refresh<T: serde::de::DeserializeOwned>(
    cache_key: &str,
    api_url: &str,
    ttl_secs: u32,
    api_auth: &crate::ApiAuth,
    request_id: &str,
    subject: Option<&str>,
) {
    if let Ok(Some((text, expires_at))) = cached_answer(cache_key, ttl_secs).await {
        let now = js_sys::Date::now();
        if !is_refresh_due(expires_at, now) {
            MEMORY.with_borrow_mut(|m| m.put(cache_key, &text, expires_at, now));
            return;
        }
    }
    let span = tracing::Span::none();
    match fetch_and_remember::<T>(
        cache_key, api_url, ttl_secs, api_auth, request_id, subject, &span,
    )
    .await
    {
        Ok((_, (text, expires_at))) => put_answer(cache_key, &text, expires_at, ttl_secs).await,
        Err(ProxyError::AccessDenied | ProxyError::BucketNotFound(_)) => {
            MEMORY.with_borrow_mut(|m| m.remove(cache_key));
            if let Err(e) = worker::Cache::default().delete(cache_key, false).await {
                tracing::warn!("cache delete failed: {}", e);
            }
        }
        Err(e) => tracing::warn!("background refresh failed: {}", e),
    }
}

/// Ask the Source API and keep the answer in memory. Returns it parsed, and as
/// text with its expiry, which counts from before the API was asked.
async fn fetch_and_remember<T: serde::de::DeserializeOwned>(
    cache_key: &str,
    api_url: &str,
    ttl_secs: u32,
    api_auth: &crate::ApiAuth,
    request_id: &str,
    subject: Option<&str>,
    span: &tracing::Span,
) -> Result<(T, (String, f64)), ProxyError> {
    let expires_at = js_sys::Date::now() + f64::from(ttl_secs) * 1000.0;
    let (result, text) = fetch_from_api(
        api_url,
        "GET",
        None,
        api_auth,
        request_id,
        subject.into(),
        span,
    )
    .await?;
    let now = js_sys::Date::now();
    MEMORY.with_borrow_mut(|m| m.put(cache_key, &text, expires_at, now));
    Ok((result, (text, expires_at)))
}

/// The Cache API's unexpired answer for `cache_key`, and when it expires. An
/// entry without the stamp is a miss: its age is unknown.
async fn cached_answer(
    cache_key: &str,
    ttl_secs: u32,
) -> Result<Option<(String, f64)>, ProxyError> {
    let Some(mut cached) = worker::Cache::default()
        .get(cache_key, false)
        .await
        .map_err(|e| ProxyError::Internal(format!("cache get failed: {}", e)))?
    else {
        return Ok(None);
    };
    let now = js_sys::Date::now();
    let stamp = cached.headers().get(EXPIRES_AT_HEADER).ok().flatten();
    // Capped at a whole TTL from now, should another machine's clock run ahead.
    let Some(expires_at) = stamp
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|at| now < *at)
        .map(|at| at.min(now + f64::from(ttl_secs) * 1000.0))
    else {
        return Ok(None);
    };
    let text = cached
        .text()
        .await
        .map_err(|e| ProxyError::Internal(format!("cache body read failed: {}", e)))?;
    Ok(Some((text, expires_at)))
}

/// Store an answer in the Cache API, stamped with when it expires.
async fn put_answer(cache_key: &str, text: &str, expires_at: f64, ttl_secs: u32) {
    let headers = worker::Headers::new();
    let _ = headers.set(EXPIRES_AT_HEADER, &expires_at.to_string());
    let cache = worker::Cache::default();
    cache_put_with(&cache, cache_key, text, ttl_secs, headers).await;
}

/// Ask the Source API, and return its answer parsed and as sent. Anything but a
/// 200 that parses is an error, so the caller never caches one.
async fn fetch_from_api<T: serde::de::DeserializeOwned>(
    api_url: &str,
    method: &str,
    body: Option<&str>,
    api_auth: &crate::ApiAuth,
    request_id: &str,
    caller: ApiCaller<'_>,
    span: &tracing::Span,
) -> Result<(T, String), ProxyError> {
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

    let result: T = serde_json::from_str(&text)
        .map_err(|e| ProxyError::Internal(format!("JSON parse failed: {} for {}", e, api_url)))?;
    Ok((result, text))
}

/// Store `text` under `cache_key` for `ttl_secs`. A failed put costs only a
/// later lookup, so it is logged rather than returned.
async fn cache_put(cache: &worker::Cache, cache_key: &str, text: &str, ttl_secs: u32) {
    cache_put_with(cache, cache_key, text, ttl_secs, worker::Headers::new()).await
}

async fn cache_put_with(
    cache: &worker::Cache,
    cache_key: &str,
    text: &str,
    ttl_secs: u32,
    headers: worker::Headers,
) {
    let _ = headers.set("content-type", "application/json");
    let _ = headers.set("cache-control", &format!("max-age={}", ttl_secs));
    if let Ok(cache_resp) = worker::Response::ok(text) {
        let cache_resp = cache_resp.with_headers(headers);
        if let Err(e) = cache.put(cache_key, cache_resp).await {
            tracing::warn!("cache put failed: {}", e);
        }
    }
}
