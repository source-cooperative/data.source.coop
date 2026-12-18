use crate::signer::Signer;
use crate::trace::TraceContext;

/// The subject the proxy signs with when it calls the API as itself rather
/// than on behalf of an account (ADR-013, amending ADR-005). Only the API-key
/// standing lookup accepts it: the API-key exchange happens before anything
/// names an account. A URN, so no account id can ever equal it, and refused
/// as an on-behalf-of subject so no request can claim it.
pub(crate) const PROXY_SELF_SUBJECT: &str = "urn:source:data-proxy";

/// Who an API request is made as.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ApiCaller<'a> {
    /// No credentials: the API answers as it would any stranger.
    Anonymous,
    /// As an account: one the proxy has authenticated, or, for the trusts
    /// lookup alone, the account a platform token names, before its trust is
    /// established (ADR-014).
    Account(&'a str),
    /// The proxy itself.
    Proxy,
}

impl<'a> From<Option<&'a str>> for ApiCaller<'a> {
    fn from(subject: Option<&'a str>) -> Self {
        subject.map_or(ApiCaller::Anonymous, ApiCaller::Account)
    }
}

/// How the proxy authenticates to the Source Cooperative API, and the trace its
/// calls belong to: every API call is made with one, so it carries the
/// request's trace context too (ADR-016).
#[derive(Clone)]
pub(crate) struct ApiAuth {
    signer: Signer,
    issuer: String,
    audience: String,
    trace: TraceContext,
}

impl ApiAuth {
    pub fn new(signer: Signer, issuer: String, audience: String, trace: TraceContext) -> Self {
        Self {
            signer,
            issuer,
            audience,
            trace,
        }
    }

    /// A `traceparent` for one API call, each with its own span ID.
    pub fn traceparent(&self) -> String {
        self.trace.child(crate::random())
    }

    /// Build the `Authorization` header value for an API request on behalf of
    /// `subject`.
    ///
    /// Returns `None` if signing fails, or if `subject` is the proxy's own
    /// sentinel — that is `authorization_header_as_self`'s to sign, never a
    /// caller's to claim. A PEM key is validated at startup, so signing with
    /// it rarely fails; a KMS key can fail at call time (KMS unreachable,
    /// access denied). Either way the error is logged and the caller falls
    /// through to an unauthenticated request, which the API surfaces as
    /// `AccessDenied` (403) rather than a 500.
    pub async fn authorization_header(&self, subject: &str) -> Option<String> {
        if subject == PROXY_SELF_SUBJECT {
            tracing::error!("refusing to sign an on-behalf-of assertion as the proxy itself");
            return None;
        }
        self.sign(subject).await
    }

    /// The `Authorization` header value for a request the proxy makes as
    /// itself. See `PROXY_SELF_SUBJECT`.
    pub async fn authorization_header_as_self(&self) -> Option<String> {
        self.sign(PROXY_SELF_SUBJECT).await
    }

    /// The header for `caller`, or `None` when the request goes out anonymous.
    pub async fn authorization_header_for(&self, caller: ApiCaller<'_>) -> Option<String> {
        match caller {
            ApiCaller::Anonymous => None,
            ApiCaller::Account(subject) => self.authorization_header(subject).await,
            ApiCaller::Proxy => self.authorization_header_as_self().await,
        }
    }

    async fn sign(&self, subject: &str) -> Option<String> {
        match self
            .signer
            .sign(subject, &self.issuer, &self.audience)
            .await
        {
            Ok(token) => Some(format!("Bearer {}", token)),
            Err(e) => {
                tracing::error!("failed to sign API auth JWT: {}", e);
                None
            }
        }
    }
}
