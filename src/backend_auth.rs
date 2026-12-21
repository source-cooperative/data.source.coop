//! Per-connection backend authentication: the model the Source API reports for a
//! data connection, and its translation into multistore `backend_options`.
//!
//! Kept in its own module — free of wasm-only deps — so it can be unit-tested on
//! native targets despite the crate's `[lib] test = false`. See
//! `tests/backend_auth.rs`.

use multistore::error::ProxyError;
use serde::Deserialize;
use std::collections::HashMap;

/// `aud` claim for the proxy's AWS `AssumeRoleWithWebIdentity` assertions. AWS's
/// fixed web-identity convention — the value the customer registers their IAM
/// OIDC provider with and conditions the role trust policy on — so it is constant
/// across connections. Applied at the OIDC backend-auth provider (see `lib.rs`).
pub(crate) const AWS_STS_AUDIENCE: &str = "sts.amazonaws.com";

/// Per-connection backend authentication, as reported by the Source API
/// (a sibling of `details` on the connection).
///
/// Internally tagged on `type`; defaults to [`Unsigned`](BackendAuth::Unsigned)
/// when the field is omitted, so existing connections keep issuing unsigned
/// requests until a role is configured. Unknown `type`s (e.g. the app-side
/// GCP/Azure workload-identity variants) are mapped to
/// [`Unsupported`](BackendAuth::Unsupported) by [`deserialize_lenient`] instead
/// of failing the request.
///
/// The AWS variant carries only `role_arn`; the audience is the fixed constant
/// [`AWS_STS_AUDIENCE`] set on the OIDC backend-auth provider, and session
/// duration / subject scope may be added later.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackendAuth {
    /// Public bucket — issue unsigned requests, no backend credentials.
    #[default]
    Unsigned,
    /// Federate the proxy's OIDC identity into a customer-owned AWS role via
    /// `AssumeRoleWithWebIdentity`, signing backend requests with the resulting
    /// temporary credentials. (S3 only for now.)
    S3WebIdentityRole {
        /// ARN of the IAM role the proxy assumes for this connection.
        role_arn: String,
    },
    /// An authentication type this proxy build does not implement — e.g. the
    /// Source API's `gcp_workload_identity` / `azure_workload_identity` variants,
    /// scaffolded app-side but without proxy/multistore support yet. Produced by
    /// [`deserialize_lenient`], which maps any `authentication` that doesn't parse
    /// as a known variant to this; `apply_backend_auth` then fails closed on it.
    Unsupported,
}

impl BackendAuth {
    /// Short, stable label for logs/spans (no secrets — the role ARN is not
    /// included).
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            BackendAuth::Unsigned => "unsigned",
            BackendAuth::S3WebIdentityRole { .. } => "s3_web_identity_role",
            BackendAuth::Unsupported => "unsupported",
        }
    }
}

/// Lenient `deserialize_with` for a connection's `authentication` field.
///
/// A *present* value that doesn't parse as a known [`BackendAuth`] — unknown
/// `type`, missing `role_arn`, wrong shape — becomes [`Unsupported`], and `null`
/// becomes [`Unsigned`]. This keeps a single malformed `authentication` from
/// failing deserialization of the *entire* data-connection list, which the proxy
/// parses in one `serde_json::from_str`. An *absent* field is handled by
/// `#[serde(default)]` and never reaches this function.
///
/// Deliberately JSON-only: it buffers into a `serde_json::Value` to
/// attempt-then-degrade, which is exact for serde_json's own data model. The sole
/// caller is the data-connection list (always JSON from the Source API). If this
/// is ever reused with a non-JSON deserializer (TOML, etc.), the buffer round-trip
/// could shift types; switch to a `try_from` on `BackendAuth` then.
pub(crate) fn deserialize_lenient<'de, D>(deserializer: D) -> Result<BackendAuth, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(BackendAuth::Unsigned);
    }
    Ok(serde_json::from_value(value).unwrap_or(BackendAuth::Unsupported))
}

/// Translate a connection's [`BackendAuth`] into multistore `backend_options`.
///
/// `backend_type` is the normalized backend (`s3`/`az`/`gcs`) — not the raw
/// `connection.details.provider` string it was mapped from.
///
/// - [`Unsigned`](BackendAuth::Unsigned) sets `skip_signature` so the proxy
///   issues an unsigned request to a public bucket.
/// - [`S3WebIdentityRole`](BackendAuth::S3WebIdentityRole) hands the role ARN and
///   a per-connection subject (`scv1:conn:{id}`) to multistore's OIDC backend-auth
///   middleware (wired in `lib.rs`), which mints the assertion (with the fixed AWS
///   audience set on the provider), exchanges it at AWS STS, and injects the
///   temporary credentials — clearing `skip_signature` so the request is signed.
///   Restricted to `s3` providers (STS credentials only sign S3 requests).
/// - [`Unsupported`](BackendAuth::Unsupported) can't be fulfilled, so it **fails
///   closed** with [`ProxyError::BackendAuthError`] rather than silently serving
///   unsigned.
///
/// On failure the error carries a short, client-safe code (`ProviderMismatch`,
/// `UnsupportedAuthType`) — surfaced to the caller verbatim by
/// [`ProxyError::safe_message`] — while the connection-specific detail is logged
/// for operators rather than leaked in the response.
pub(crate) fn apply_backend_auth(
    auth: &BackendAuth,
    connection_id: &str,
    backend_type: &str,
    options: &mut HashMap<String, String>,
) -> Result<(), ProxyError> {
    match auth {
        BackendAuth::Unsigned => {
            options.insert("skip_signature".to_string(), "true".to_string());
        }
        // STS credentials only sign S3 requests. Fail clean if the API ever pairs
        // this with a non-S3 provider, rather than injecting AWS options into an
        // Azure/GCS request that would fail opaquely downstream.
        BackendAuth::S3WebIdentityRole { .. } if backend_type != "s3" => {
            tracing::warn!(
                connection_id,
                backend_type,
                "s3_web_identity_role on a non-s3 connection",
            );
            return Err(ProxyError::BackendAuthError("ProviderMismatch".into()));
        }
        BackendAuth::S3WebIdentityRole { role_arn } => {
            options.insert("auth_type".to_string(), "oidc".to_string());
            options.insert("oidc_role_arn".to_string(), role_arn.clone());
            options.insert(
                "oidc_subject".to_string(),
                format!("scv1:conn:{connection_id}"),
            );
        }
        // Fail closed: a scheme we can't fulfill (the app-side GCP/Azure
        // workload-identity variants, or a malformed `authentication`) must not
        // fall back to unsigned — that could expose an anonymously-readable
        // backend. Deny so the misconfiguration surfaces explicitly.
        BackendAuth::Unsupported => {
            tracing::warn!(connection_id, "unsupported backend authentication type");
            return Err(ProxyError::BackendAuthError("UnsupportedAuthType".into()));
        }
    }
    Ok(())
}

/// A static key the proxy itself holds for one connection: the read-only R2
/// token of the access log bucket (ADR-024).
///
/// R2 takes no web identity, and the Source API never returns a static key, so
/// the connection arrives here unsigned and this signs it. It is matched by
/// connection ID, which only an admin can create without an owner's `--`
/// prefix, and the token opens no other bucket.
pub struct ConnectionKey {
    pub connection_id: String,
    pub access_key_id: String,
    pub secret_access_key: String,
}

impl ConnectionKey {
    /// Sign requests to `connection_id` with this key, if it is the key's. Call
    /// only once the request is authorized, after [`apply_backend_auth`].
    pub(crate) fn apply(&self, connection_id: &str, options: &mut HashMap<String, String>) {
        if connection_id != self.connection_id {
            return;
        }
        options.remove("skip_signature");
        options.insert("access_key_id".into(), self.access_key_id.clone());
        options.insert("secret_access_key".into(), self.secret_access_key.clone());
    }
}
