//! The proxy's OIDC signing key, held either as a PEM secret or in AWS KMS
//! (ADR-006).
//!
//! With `OIDC_PROVIDER_KMS_KEY_ARN` set, the proxy's assertions are signed by
//! an asymmetric KMS key whose private half never leaves AWS. The Worker
//! reaches KMS through the `OIDC_KMS` federated-credentials binding, which
//! exchanges a Cloudflare-issued token for AWS credentials inside the runtime,
//! so the Worker holds no AWS secret either. The JWT's header and claims are
//! laid out exactly as multistore's `JwtSigner` lays them out, so relying
//! parties see no difference beyond the `kid`.
//!
//! The wire format (claims, KMS `Sign` body, response decoding) is plain Rust
//! and tested natively in `tests/signer.rs`; the Worker half is wasm-only.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use rsa::pkcs8::DecodePublicKey;
use rsa::RsaPublicKey;
use sha2::{Digest, Sha256};

/// Lifetime of a minted assertion, matching the PEM signer's.
pub(crate) const TTL_SECS: i64 = 60;

/// An asymmetric RSA KMS key the proxy signs with.
pub(crate) struct KmsKey {
    pub arn: String,
    pub region: String,
    pub kid: String,
    pub public_key: RsaPublicKey,
}

impl KmsKey {
    /// `arn` is the key's full ARN (its region names the KMS endpoint);
    /// `public_key` is its SPKI public key: the one-line base64 DER that
    /// `aws kms get-public-key` returns, bare or between `BEGIN/END PUBLIC
    /// KEY` lines, wrapped at any width. The public key is configured rather
    /// than fetched so JWKS needs no KMS call.
    pub fn new(arn: String, kid: String, public_key: &str) -> Result<Self, String> {
        let region = match arn.split(':').collect::<Vec<_>>()[..] {
            ["arn", _, "kms", region, _, key] if !region.is_empty() && key.starts_with("key/") => {
                region.to_string()
            }
            _ => return Err(format!("not a KMS key ARN: {arn}")),
        };
        // Strict PEM parsing wants 64-column lines, which KMS's one-line
        // output is not: drop the armour and whitespace and read the DER. A
        // var set on one line may carry its breaks as a literal `\n`.
        let base64: String = public_key
            .replace("\\n", "\n")
            .lines()
            .filter(|line| !line.trim_start().starts_with("-----"))
            .flat_map(|line| line.split_whitespace())
            .collect();
        let der = STANDARD
            .decode(base64)
            .map_err(|e| format!("bad KMS public key: not base64: {e}"))?;
        let public_key = RsaPublicKey::from_public_key_der(&der)
            .map_err(|e| format!("bad KMS public key: {e}"))?;
        Ok(Self {
            arn,
            region,
            kid,
            public_key,
        })
    }

    pub fn endpoint(&self) -> String {
        format!("https://kms.{}.amazonaws.com/", self.region)
    }
}

/// The `header.payload` half of an RS256 JWT, laid out as `JwtSigner::sign`
/// lays it out.
pub(crate) fn signing_input(
    kid: &str,
    subject: &str,
    issuer: &str,
    audience: &str,
    now: i64,
    jti: &str,
) -> String {
    let header = serde_json::json!({ "alg": "RS256", "typ": "JWT", "kid": kid });
    let payload = serde_json::json!({
        "iss": issuer,
        "sub": subject,
        "aud": audience,
        "exp": now + TTL_SECS,
        "iat": now,
        "nbf": now,
        "jti": jti,
    });
    format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(payload.to_string())
    )
}

/// The JSON body of a KMS `Sign` call over `signing_input`.
pub(crate) fn sign_request(key_arn: &str, signing_input: &str) -> String {
    serde_json::json!({
        "KeyId": key_arn,
        "Message": STANDARD.encode(signing_input),
        "MessageType": "RAW",
        "SigningAlgorithm": "RSASSA_PKCS1_V1_5_SHA_256",
    })
    .to_string()
}

/// Hex SHA-256 of a request body. The binding streams bodies rather than
/// hashing them, so a non-S3 call must carry this as `X-Amz-Content-Sha256`.
pub(crate) fn payload_hash(body: &str) -> String {
    Sha256::digest(body)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The finished JWT from a KMS `Sign` response: its standard-base64
/// `Signature`, re-encoded as JWT's unpadded base64url. A KMS error body
/// (`{"__type": ..., "message": ...}`) becomes the `Err`.
pub(crate) fn jwt_from_response(signing_input: &str, response: &str) -> Result<String, String> {
    let body: serde_json::Value =
        serde_json::from_str(response).map_err(|e| format!("KMS response is not JSON: {e}"))?;
    let Some(signature) = body["Signature"].as_str() else {
        return Err(format!(
            "KMS Sign failed: {}: {}",
            body["__type"].as_str().unwrap_or("unknown"),
            body["message"]
                .as_str()
                .or(body["Message"].as_str())
                .unwrap_or("")
        ));
    };
    let signature = STANDARD
        .decode(signature)
        .map_err(|e| format!("KMS signature is not base64: {e}"))?;
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature)
    ))
}

#[cfg(target_arch = "wasm32")]
pub(crate) use worker_half::*;

#[cfg(target_arch = "wasm32")]
mod worker_half {
    use super::*;
    use multistore::error::ProxyError;
    use multistore::middleware::{DispatchContext, Middleware, Next};
    use multistore::route_handler::{
        HandlerAction, ProxyResult, RequestInfo, RouteHandler, RouteHandlerFuture,
    };
    use multistore::types::{BackendType, BucketConfig};
    use multistore_oidc_provider::cache::CredentialCache;
    use multistore_oidc_provider::exchange::aws::AwsExchange;
    use multistore_oidc_provider::exchange::CredentialExchange;
    use multistore_oidc_provider::jwt::JwtSigner;
    use multistore_oidc_provider::{HttpExchange, OidcProviderError};
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex};
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::JsFuture;

    /// Name of the federated-credentials binding that reaches KMS.
    const KMS_BINDING: &str = "OIDC_KMS";

    /// Where the proxy's signing key lives.
    // One per isolate, in the static config: boxing would save nothing.
    #[allow(clippy::large_enum_variant)]
    pub(crate) enum OidcKey {
        Pem(JwtSigner),
        Kms(KmsKey),
    }

    impl OidcKey {
        pub fn kid(&self) -> &str {
            match self {
                OidcKey::Pem(s) => s.kid(),
                OidcKey::Kms(k) => &k.kid,
            }
        }

        pub fn public_key(&self) -> &RsaPublicKey {
            match self {
                OidcKey::Pem(s) => s.public_key(),
                OidcKey::Kms(k) => &k.public_key,
            }
        }
    }

    /// Assertions minted through KMS, reused while at least half their
    /// lifetime remains: the Source API is called with one on every cache
    /// miss, and a KMS round trip each time would add latency to all of them.
    /// Keyed by `aud` + `sub`. The lock is never held across an `.await`
    /// (see PR #197).
    // ponytail: unbounded between sweeps, but entries are one per subject and
    // expired ones are dropped on every insert.
    static TOKENS: LazyLock<Mutex<HashMap<String, (String, i64)>>> =
        LazyLock::new(Default::default);

    /// Backend credentials, shared across requests as the multistore provider
    /// shared them, so a role is not re-assumed on every request.
    static CREDENTIALS: LazyLock<CredentialCache> = LazyLock::new(CredentialCache::new);

    fn now() -> i64 {
        (js_sys::Date::now() / 1000.0) as i64
    }

    /// Mints the proxy's assertions for one request. Cheap to clone.
    #[derive(Clone)]
    pub(crate) struct Signer {
        key: &'static OidcKey,
        /// The `OIDC_KMS` binding, looked up per request: a JS object cannot
        /// live in the isolate-wide config.
        kms: Option<JsValue>,
    }

    impl Signer {
        pub fn new(key: &'static OidcKey, env: &worker::Env) -> Self {
            let kms = match key {
                OidcKey::Kms(_) => js_sys::Reflect::get(env.as_ref(), &KMS_BINDING.into())
                    .ok()
                    .filter(|b| !b.is_undefined()),
                OidcKey::Pem(_) => None,
            };
            Self { key, kms }
        }

        pub async fn sign(
            &self,
            subject: &str,
            issuer: &str,
            audience: &str,
        ) -> Result<String, OidcProviderError> {
            let key = match self.key {
                OidcKey::Pem(signer) => return signer.sign(subject, issuer, audience, &[]),
                OidcKey::Kms(key) => key,
            };
            let cache_key = format!("{audience}\u{1f}{subject}");
            let now = now();
            if let Some((token, exp)) = TOKENS.lock().unwrap().get(&cache_key) {
                if exp - now >= TTL_SECS / 2 {
                    return Ok(token.clone());
                }
            }
            let jti = URL_SAFE_NO_PAD.encode(crate::random::<16>());
            let input = signing_input(&key.kid, subject, issuer, audience, now, &jti);
            let token = self
                .kms_sign(key, &input)
                .await
                .map_err(OidcProviderError::SigningError)?;
            let mut tokens = TOKENS.lock().unwrap();
            tokens.retain(|_, (_, exp)| *exp > now);
            tokens.insert(cache_key, (token.clone(), now + TTL_SECS));
            Ok(token)
        }

        /// `kms_call`, bounded like the STS call (`STS_REQUEST_TIMEOUT`): a
        /// hung KMS would otherwise stall every API cache miss and every
        /// federation refresh until the edge kills the request.
        async fn kms_sign(&self, key: &KmsKey, input: &str) -> Result<String, String> {
            use futures_util::future::{select, Either};
            let call = std::pin::pin!(self.kms_call(key, input));
            let timeout = std::pin::pin!(worker::Delay::from(crate::STS_REQUEST_TIMEOUT));
            match select(call, timeout).await {
                Either::Left((result, _)) => result,
                Either::Right(_) => Err("KMS Sign timed out".to_string()),
            }
        }

        async fn kms_call(&self, key: &KmsKey, input: &str) -> Result<String, String> {
            let binding = self
                .kms
                .as_ref()
                .ok_or_else(|| format!("{KMS_BINDING} binding is not configured"))?;
            let body = sign_request(&key.arn, input);
            let headers = web_sys::Headers::new().map_err(|e| format!("{e:?}"))?;
            for (name, value) in [
                ("content-type", "application/x-amz-json-1.1"),
                ("x-amz-target", "TrentService.Sign"),
                ("x-amz-content-sha256", payload_hash(&body).as_str()),
            ] {
                headers.set(name, value).map_err(|e| format!("{e:?}"))?;
            }
            let init = web_sys::RequestInit::new();
            init.set_method("POST");
            init.set_headers(&headers);
            init.set_body(&JsValue::from_str(&body));
            let request = web_sys::Request::new_with_str_and_init(&key.endpoint(), &init)
                .map_err(|e| format!("{e:?}"))?;

            let fetch: js_sys::Function = js_sys::Reflect::get(binding, &"fetch".into())
                .and_then(|f| f.dyn_into())
                .map_err(|_| format!("{KMS_BINDING} binding has no fetch"))?;
            let promise: js_sys::Promise = fetch
                .call1(binding, &request)
                .and_then(|p| p.dyn_into())
                .map_err(|e| format!("KMS fetch failed: {e:?}"))?;
            let response: web_sys::Response = JsFuture::from(promise)
                .await
                .and_then(|r| r.dyn_into())
                .map_err(|e| format!("KMS fetch failed: {e:?}"))?;
            let text = JsFuture::from(response.text().map_err(|e| format!("{e:?}"))?)
                .await
                .map_err(|e| format!("KMS body read failed: {e:?}"))?
                .as_string()
                .unwrap_or_default();
            jwt_from_response(input, &text)
        }
    }

    /// Backend federation: for a connection with `auth_type=oidc`, mint the
    /// proxy's assertion, exchange it at AWS STS and inject the temporary
    /// credentials. A local copy of multistore's `AwsBackendAuth`, whose signer
    /// is a synchronous in-memory RSA key and so cannot reach KMS.
    pub(crate) struct FederatedAuth<H: HttpExchange> {
        pub signer: Signer,
        pub http: H,
        pub issuer: String,
    }

    impl<H: HttpExchange> FederatedAuth<H> {
        async fn resolve(&self, config: &BucketConfig) -> Result<BucketConfig, ProxyError> {
            if config.backend_type != BackendType::S3 {
                return Err(ProxyError::ConfigError(format!(
                    "OIDC backend auth not yet supported for backend_type '{}'",
                    config.backend_type
                )));
            }
            let role_arn = config.option("oidc_role_arn").ok_or_else(|| {
                ProxyError::ConfigError(
                    "auth_type=oidc requires 'oidc_role_arn' in backend_options".into(),
                )
            })?;
            let subject = config.option("oidc_subject").unwrap_or("s3-proxy");
            let mut exchange = AwsExchange::new(role_arn.to_string());
            exchange.session_name = sts_session_name(subject);
            // Scoped by role and subject, as multistore's provider keys it: a
            // credential minted for one connection is not another's.
            let creds = CREDENTIALS
                .get_or_fetch(&format!("{role_arn}\u{1f}{subject}"), || async {
                    let token = self
                        .signer
                        .sign(subject, &self.issuer, crate::backend_auth::AWS_STS_AUDIENCE)
                        .await?;
                    let creds = exchange.exchange(&self.http, &token).await?;
                    Ok::<_, OidcProviderError>(Arc::new(creds))
                })
                .await?;
            let mut resolved = config.clone();
            creds.apply_to(&mut resolved);
            for key in ["auth_type", "oidc_role_arn", "oidc_subject"] {
                resolved.backend_options.remove(key);
            }
            Ok(resolved)
        }
    }

    impl<H: HttpExchange> Middleware for FederatedAuth<H> {
        async fn handle<'a>(
            &'a self,
            mut ctx: DispatchContext<'a>,
            next: Next<'a>,
        ) -> Result<HandlerAction, ProxyError> {
            if let Some(config) = ctx.bucket_config.as_deref() {
                if config.option("auth_type") == Some("oidc") {
                    ctx.bucket_config = Some(Cow::Owned(self.resolve(config).await?));
                }
            }
            next.run(ctx).await
        }
    }

    /// `RoleSessionName` for a subject, as multistore names it (its helper is
    /// crate-private): STS allows only `[\w+=,.@-]`, 2–64 characters, and the
    /// name is a CloudTrail label, not a security boundary.
    fn sts_session_name(subject: &str) -> String {
        let name: String = subject
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || "+=,.@-_".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();
        if name.len() < 2 {
            "s3-proxy".to_string()
        } else {
            name
        }
    }

    /// A fixed JSON document served on `GET`.
    struct StaticJson(String);

    impl RouteHandler for StaticJson {
        fn handle<'a>(&'a self, req: &'a RequestInfo<'a>) -> RouteHandlerFuture<'a> {
            let get = req.method.as_str() == "GET";
            Box::pin(async move { get.then(|| ProxyResult::json(200, self.0.clone())) })
        }
    }

    /// The OIDC discovery document and JWKS, serving every key in `keys` (the
    /// active one first, then any previous one kept for rotation).
    pub(crate) fn with_discovery(
        router: multistore::router::Router,
        issuer: &str,
        keys: &[&OidcKey],
    ) -> multistore::router::Router {
        use multistore_oidc_provider::{discovery, jwks};
        let jwks_uri = format!("{issuer}/.well-known/jwks.json");
        let keys: Vec<_> = keys.iter().map(|k| (k.public_key(), k.kid())).collect();
        router
            .route(
                "/.well-known/openid-configuration",
                StaticJson(discovery::openid_configuration_json(issuer, &jwks_uri)),
            )
            .route("/.well-known/jwks.json", StaticJson(jwks::jwks_json(&keys)))
    }
}
