//! Process-wide configuration parsed once from Worker env vars + secrets.

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::signer::{KmsKey, OidcKey};
use multistore_oidc_provider::jwt::JwtSigner;
use multistore_sts::sealed_token::TokenKey;
use worker::Env;

static CONFIG: OnceLock<AppConfig> = OnceLock::new();

/// Default for `DEFAULT_CACHE_CONTROL` when the var is unset. `no-cache` is the
/// conservative choice: it allows a cache to store the response but forces
/// revalidation before reuse, so a re-published object is never served stale.
const DEFAULT_CACHE_CONTROL_FALLBACK: &str = "no-cache";

/// Return the process-wide config, parsing env/secrets the first time it's
/// called. Subsequent calls within the same isolate are free — in particular,
/// the RSA OIDC signing keys are parsed from PEM exactly once.
pub fn load_config(env: &Env) -> &'static AppConfig {
    CONFIG.get_or_init(|| build_config(env))
}

fn build_config(env: &Env) -> AppConfig {
    let api_base_url = env
        .var("SOURCE_API_URL")
        .map(|v| v.to_string())
        .expect("SOURCE_API_URL must be set");
    let oidc = {
        let kid = env
            .var("OIDC_PROVIDER_KID")
            .expect("OIDC_PROVIDER_KID must be set")
            .to_string();
        let issuer = env
            .var("OIDC_PROVIDER_ISSUER")
            .expect("OIDC_PROVIDER_ISSUER must be set")
            .to_string();

        // The active key: in KMS when `OIDC_PROVIDER_KMS_KEY_ARN` is set
        // (signing through the `OIDC_KMS` binding), otherwise the PEM secret.
        let key = match env.var("OIDC_PROVIDER_KMS_KEY_ARN") {
            Ok(arn) => {
                if env.secret("OIDC_PROVIDER_KEY").is_ok() {
                    tracing::warn!(
                        "OIDC_PROVIDER_KEY is set but unused: signing with \
                         OIDC_PROVIDER_KMS_KEY_ARN; delete the secret, or move it to \
                         OIDC_PROVIDER_KEY_PREVIOUS while relying parties pick up the new kid"
                    );
                }
                let public_key = env
                    .var("OIDC_PROVIDER_KMS_PUBLIC_KEY")
                    .expect(
                        "OIDC_PROVIDER_KMS_PUBLIC_KEY must be set with OIDC_PROVIDER_KMS_KEY_ARN",
                    )
                    .to_string();
                // Without the binding every assertion would fail per request,
                // and API calls would quietly go out anonymous: fail here.
                let has_binding = js_sys::Reflect::get(env.as_ref(), &"OIDC_KMS".into())
                    .is_ok_and(|b| !b.is_undefined());
                assert!(
                    has_binding,
                    "OIDC_PROVIDER_KMS_KEY_ARN is set but the OIDC_KMS binding is not"
                );
                OidcKey::Kms(
                    KmsKey::new(arn.to_string(), kid, &public_key)
                        .expect("invalid OIDC_PROVIDER_KMS_KEY_ARN / OIDC_PROVIDER_KMS_PUBLIC_KEY"),
                )
            }
            Err(_) => {
                let pem = env
                    .secret("OIDC_PROVIDER_KEY")
                    .expect("OIDC_PROVIDER_KEY must be set")
                    .to_string();
                OidcKey::Pem(
                    JwtSigner::from_pem(&pem, kid, 60)
                        .expect("failed to create JwtSigner from OIDC_PROVIDER_KEY"),
                )
            }
        };

        // Optional previous key for rotation
        let previous_key = env
            .secret("OIDC_PROVIDER_KEY_PREVIOUS")
            .ok()
            .and_then(|prev_pem| {
                let prev_kid = match env.var("OIDC_PROVIDER_KID_PREVIOUS") {
                    Ok(k) => k.to_string(),
                    Err(_) => {
                        tracing::warn!(
                            "OIDC_PROVIDER_KEY_PREVIOUS is set but OIDC_PROVIDER_KID_PREVIOUS \
                             is missing -- previous key omitted from JWKS; set \
                             OIDC_PROVIDER_KID_PREVIOUS to complete rotation"
                        );
                        return None;
                    }
                };
                match JwtSigner::from_pem(&prev_pem.to_string(), prev_kid, 60) {
                    Ok(s) => Some(OidcKey::Pem(s)),
                    Err(e) => {
                        tracing::warn!("failed to load previous OIDC key: {}", e);
                        None
                    }
                }
            });

        OidcConfig {
            key,
            issuer,
            previous_key,
        }
    };

    let session_token_key = TokenKey::from_base64(
        &env.secret("SESSION_TOKEN_KEY")
            .expect("SESSION_TOKEN_KEY must be set")
            .to_string(),
    )
    .expect("SESSION_TOKEN_KEY must be valid base64-encoded 32-byte key");

    let auth_issuer = env
        .var("AUTH_ISSUER")
        .map(|v| v.to_string())
        .expect("AUTH_ISSUER must be set");

    // AUTH_AUDIENCE is a comma-separated list of OAuth client IDs whose tokens
    // `/.sts` accepts (e.g. the web app and the CLI). A token is accepted if its
    // `aud` matches any entry.
    let auth_audiences: Vec<String> = env
        .var("AUTH_AUDIENCE")
        .map(|v| v.to_string())
        .ok()
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if auth_audiences.is_empty() {
        // Fail closed: without an audience restriction, an ID token minted for
        // ANY OAuth client of AUTH_ISSUER could be exchanged for a user's
        // credentials, so its exchange is disabled (returns 501) until set.
        tracing::warn!(
            "AUTH_AUDIENCE not set: person-token exchange at /.sts is disabled (returns 501)"
        );
    }

    // Platform identity providers (GitHub Actions, say), each with its own
    // audiences. Unset trusts none. `var` takes only a string and
    // `object_var` only an object, which is how a TOML table arrives.
    let mut platform_issuers = match env.var("PLATFORM_ISSUERS") {
        Ok(json) => crate::platform::parse_issuers(serde_json::Value::String(json.to_string())),
        Err(_) => env
            .object_var::<serde_json::Value>("PLATFORM_ISSUERS")
            .map(crate::platform::parse_issuers)
            .unwrap_or_default(),
    };
    // The platform path claims its issuers' tokens ahead of the STS route, so
    // an entry for the person issuer would refuse every person exchange.
    if platform_issuers.remove(&auth_issuer).is_some() {
        tracing::error!(issuer = %auth_issuer, "PLATFORM_ISSUERS names AUTH_ISSUER; ignoring that entry");
    }

    // Ceiling for client-requested DurationSeconds on /.sts. Unset → 3600 (1h),
    // matching multistore's own default so behavior is unchanged until raised.
    let sts_max_session_duration_secs = match env.var("STS_MAX_SESSION_DURATION_SECS") {
        Err(_) => 3600, // unset
        Ok(v) => match v.to_string().parse::<u64>() {
            Err(_) => {
                tracing::warn!(
                    "STS_MAX_SESSION_DURATION_SECS is not a valid integer; falling back to 3600"
                );
                3600
            }
            // multistore clamps the requested duration to `(900, this)`, which
            // panics if `this` < 900, so floor it at multistore's 900s minimum.
            Ok(n) if n < 900 => {
                tracing::warn!(
                    value = n,
                    "STS_MAX_SESSION_DURATION_SECS is below the 900s floor; using 900"
                );
                900
            }
            Ok(n) => n,
        },
    };

    // Salt for hashing client IPs in analytics. Optional: when unset we still
    // hash (so raw IPs never land in the dataset), but without a secret salt the
    // small IPv4 space is brute-forceable, so prod should set it.
    let ip_hash_salt = env
        .secret("IP_HASH_SALT")
        .map(|v| v.to_string())
        .unwrap_or_default();
    if ip_hash_salt.is_empty() {
        tracing::warn!("IP_HASH_SALT not set: client-IP hashes are unsalted (brute-forceable)");
    }

    // `Cache-Control` to add to read responses that carry none of their own.
    // Unset → `no-cache`, which permits storing but requires revalidation; the
    // proxy already answers `If-None-Match` with a 304, so the cost is one
    // conditional request rather than a full transfer. Set to the empty string
    // to disable and send no header at all — an all-whitespace value too, since
    // `cache-control: ` would carry no directive. See `crate::cache_control`.
    let default_cache_control = match env.var("DEFAULT_CACHE_CONTROL") {
        Err(_) => Some(DEFAULT_CACHE_CONTROL_FALLBACK.to_string()),
        Ok(v) => Some(v.to_string().trim().to_string()).filter(|v| !v.is_empty()),
    }
    .map(|v| {
        // A value that isn't a valid header would fail on every response and
        // silently send none, so fall back here, once.
        if http::HeaderValue::from_str(&v).is_ok() {
            v
        } else {
            tracing::warn!(value = %v, "invalid DEFAULT_CACHE_CONTROL; using no-cache");
            DEFAULT_CACHE_CONTROL_FALLBACK.to_string()
        }
    });

    AppConfig {
        api_base_url,
        oidc,
        session_token_key,
        auth_issuer,
        auth_audiences,
        platform_issuers,
        sts_max_session_duration_secs,
        ip_hash_salt,
        default_cache_control,
    }
}

pub struct AppConfig {
    pub api_base_url: String,
    pub oidc: OidcConfig,
    /// AES key for sealing/unsealing STS session tokens.
    pub session_token_key: TokenKey,
    /// OIDC issuer URL for the Source Cooperative auth provider (e.g.
    /// `https://auth.source.coop`): the person issuer, whose tokens say who the
    /// caller is.
    pub auth_issuer: String,
    /// OAuth client IDs that subject tokens presented to `/.sts` may be issued
    /// to (the `aud` claim); a token is accepted if it matches any. Parsed from
    /// the comma-separated `AUTH_AUDIENCE`. Empty disables `/.sts` entirely
    /// (returns 501) rather than accepting any audience.
    pub auth_audiences: Vec<String>,
    /// Platform issuers and the audiences each one's tokens must carry, from
    /// the JSON object in `PLATFORM_ISSUERS`. A platform token acts as the
    /// account `RoleArn` names, if that account trusts it (ADR-014).
    pub platform_issuers: HashMap<String, Vec<String>>,
    /// Ceiling for client-requested STS session length (`DurationSeconds`),
    /// in seconds. From `STS_MAX_SESSION_DURATION_SECS`; defaults to 3600 (1h).
    pub sts_max_session_duration_secs: u64,
    /// Secret salt for hashing client IPs before they enter analytics. Empty
    /// when `IP_HASH_SALT` is unset (hashes still happen, just unsalted).
    pub ip_hash_salt: String,
    /// `Cache-Control` added to read responses that carry none of their own,
    /// from `DEFAULT_CACHE_CONTROL`, trimmed. Defaults to `no-cache`; `None`
    /// (set blank) disables the behaviour. Never overrides a value the backend
    /// already sent, and credentialed reads get `private, no-cache` instead.
    pub default_cache_control: Option<String>,
}

pub struct OidcConfig {
    pub issuer: String,
    pub key: OidcKey,
    /// Previous key for rotation — served in JWKS but not used for signing.
    pub previous_key: Option<OidcKey>,
}
