//! Custom `BucketRegistry` that resolves product backends via source.coop API.

use multistore::api::response::BucketEntry;
use multistore::error::ProxyError;
use multistore::registry::{BucketRegistry, ResolvedBucket};
use multistore::types::{Action, BucketConfig, ResolvedIdentity, S3Operation};

use std::sync::{Arc, OnceLock};

use crate::authz::{ceiling_permits, decide_backend_auth, is_write_action};

/// Pages of 100 an account's product list may span: 10,000 products.
const MAX_PRODUCT_PAGES: usize = 100;

/// Registry that resolves Source Cooperative products to multistore `BucketConfig`s
/// by calling the Source Cooperative API.
#[derive(Clone)]
pub struct SourceCoopRegistry {
    api_base_url: String,
    api_auth: crate::ApiAuth,
    pub(crate) request_id: String,
    /// The principal this request's signature verified as, kept for analytics:
    /// the gateway resolves it and hands it only to `get_bucket`. Shared with
    /// the clones the gateway makes, and set once — a CopyObject resolves two
    /// buckets with the same identity.
    principal: Arc<OnceLock<String>>,
    /// Set when a Source API lookup fails with a 5xx, so the
    /// response can name the Source API rather than the proxy (see
    /// `error_origin`). Shared like `principal`.
    source_api_failed: Arc<OnceLock<()>>,
}

impl SourceCoopRegistry {
    pub fn new(api_base_url: String, api_auth: crate::ApiAuth, request_id: String) -> Self {
        Self {
            api_base_url,
            api_auth,
            request_id,
            principal: Arc::default(),
            source_api_failed: Arc::default(),
        }
    }

    /// Whether a Source API lookup failed with a 5xx.
    pub fn source_api_failed(&self) -> bool {
        self.source_api_failed.get().is_some()
    }

    /// Pass on a Source API lookup's result, noting a 5xx. Wrap the lookups
    /// alone: a misconfigured connection also fails with a 5xx, and that is not
    /// the API's failure.
    fn note_api_failure<T>(&self, result: Result<T, ProxyError>) -> Result<T, ProxyError> {
        if result.as_ref().is_err_and(|e| e.status_code() >= 500) {
            let _ = self.source_api_failed.set(());
        }
        result
    }

    /// The verified principal of the request, once `get_bucket` has seen it;
    /// `None` for an anonymous request or one refused before that.
    pub fn principal(&self) -> Option<&str> {
        self.principal.get().map(String::as_str)
    }

    /// List products for an account via the Source API, every page of it.
    ///
    /// At most `MAX_PRODUCT_PAGES` pages, so an API whose cursors never run
    /// out fails the request instead of hanging it on endless calls.
    pub async fn list_products(&self, account: &str) -> Result<Vec<String>, ProxyError> {
        let mut ids = Vec::new();
        let mut cursor = None;
        for _ in 0..MAX_PRODUCT_PAGES {
            let page = self.note_api_failure(
                super::cache::get_or_fetch_product_list(
                    &self.api_base_url,
                    account,
                    &self.api_auth,
                    &self.request_id,
                    None,
                    cursor.as_deref(),
                )
                .await,
            )?;
            ids.extend(page.items.into_iter().map(|p| p.product_id));
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Ok(ids);
            }
        }
        Err(ProxyError::Internal(format!(
            "product list for {account} ran past {MAX_PRODUCT_PAGES} pages"
        )))
    }
}

impl BucketRegistry for SourceCoopRegistry {
    async fn get_bucket(
        &self,
        name: &str,
        identity: &ResolvedIdentity,
        operation: &S3Operation,
    ) -> Result<ResolvedBucket, ProxyError> {
        // Bucket names arrive pre-mapped as "account:product".
        let (account, product) = name
            .split_once(crate::BUCKET_SEPARATOR)
            .ok_or_else(|| ProxyError::BucketNotFound(name.to_string()))?;

        let subject = match identity {
            ResolvedIdentity::Authenticated(auth) => {
                self.principal.get_or_init(|| auth.principal_name.clone());
                // The Role ceiling goes first and is local (ADR-011): a session
                // whose Role does not allow the action is refused before
                // anything is fetched, with the AccessDenied every other
                // refusal gets, so the answer says nothing about the product.
                // Only this log line records why.
                if !ceiling_permits(&auth.allowed_scopes, operation.action()) {
                    tracing::info!(
                        principal = %auth.principal_name,
                        action = ?operation.action(),
                        "refused by the Role ceiling"
                    );
                    return Err(ProxyError::AccessDenied);
                }
                Some(auth.principal_name.as_str())
            }
            ResolvedIdentity::Anonymous => None,
        };

        let config = resolve_product(
            self,
            account,
            product,
            subject,
            is_write_action(operation.action()),
        )
        .await?;

        Ok(ResolvedBucket {
            config,
            list_rewrite: None,
            display_name: None,
        })
    }

    async fn list_buckets(
        &self,
        _identity: &ResolvedIdentity,
    ) -> Result<Vec<BucketEntry>, ProxyError> {
        unimplemented!("Bucket listing is not supported")
    }

    async fn authorize_key(
        &self,
        _name: &str,
        _identity: &ResolvedIdentity,
        action: Action,
        _key: &str,
    ) -> bool {
        // Per-key authorization for batch delete. Correctness depends on
        // `get_bucket` having already authorized this caller for `name`: Source
        // Cooperative authorizes writes at the product level there (caller holds
        // product write permission, connection is writable), so every key in a
        // batch delete that reached this point is permitted. The multistore
        // default would deny every key, since callers' STS sessions carry no
        // per-bucket scopes. If a future multistore ever invoked `authorize_key`
        // without a prior successful `get_bucket` for the same `name`, this gate
        // alone would be insufficient — it only confirms the op is a write, not
        // that the caller is entitled. Gating on a write action is thus
        // defense-in-depth: only reached for write batch ops, never blanket-
        // allows a read.
        is_write_action(action)
    }
}

/// Resolve a product to a `BucketConfig` by querying the Source Cooperative API.
async fn resolve_product(
    registry: &SourceCoopRegistry,
    account: &str,
    product: &str,
    subject: Option<&str>,
    is_write: bool,
) -> Result<BucketConfig, ProxyError> {
    let span = tracing::info_span!(
        "resolve_product",
        account = %account,
        product = %product,
        backend_type = tracing::field::Empty,
        auth_type = tracing::field::Empty,
    );
    let _guard = span.enter();

    let SourceCoopRegistry {
        api_base_url,
        api_auth,
        request_id,
        ..
    } = registry;

    // 1. Fetch product metadata
    let source_product = registry.note_api_failure(
        super::cache::get_or_fetch_product(
            api_base_url,
            account,
            product,
            api_auth,
            request_id,
            subject,
        )
        .await,
    )?;

    // 2. Find primary mirror
    let primary_key = &source_product.metadata.primary_mirror;
    let mirror = source_product
        .metadata
        .mirrors
        .get(primary_key)
        .or_else(|| source_product.metadata.mirrors.values().next())
        .ok_or_else(|| {
            ProxyError::BucketNotFound(format!("no mirrors for {}/{}", account, product))
        })?;

    // 3. Fetch the referenced connection by id, so the subject-scoped API
    // authorizes this exact resource (404/403 → BucketNotFound/AccessDenied)
    // instead of the proxy resolving it out of an over-broad cached list.
    let connection = registry.note_api_failure(
        super::cache::get_or_fetch_data_connection(
            api_base_url,
            &mirror.connection_id,
            api_auth,
            request_id,
            subject,
        )
        .await,
    )?;

    // 4. Build BucketConfig
    let (backend_type, mut backend_options) = connection.details.backend_options()?;

    // A write needs the caller's product permissions; fetch them only for an
    // authenticated write, since reads never consult them and an anonymous write
    // is denied before they're read. (Earlier revisions also skipped this fetch
    // for writes the connection itself could not accept — read-only / unsignable —
    // as a micro-opt. Consolidating the whole gate into `decide_backend_auth`
    // trades that for a single source of truth, at the cost of one extra API call
    // on that specific deny path.)
    let permissions = match subject {
        Some(subject) if is_write => registry.note_api_failure(
            super::cache::get_or_fetch_permissions(
                api_base_url,
                account,
                product,
                api_auth,
                request_id,
                subject,
            )
            .await,
        )?,
        _ => Vec::new(),
    };

    // Backend authentication: unsigned (public) by default, or federate the
    // proxy's OIDC identity into the connection's role — but only after the write
    // gate passes. Both decisions live in `decide_backend_auth`.
    //
    // The confused-deputy guard is upstream: the subject-scoped Source API
    // fetches above (get_or_fetch_product / get_or_fetch_data_connection, keyed
    // on the caller's principal) only return the product/connection this caller is
    // authorized for — so reaching here means the caller is already cleared for
    // this connection's backend, hence we pass `Some(..)`. Federation does not
    // re-authorize.
    //
    // This ordering is enforced by data dependency, not just statement order:
    // `connection` only exists once the subject-scoped fetch succeeds, and a
    // 403/404 from that fetch propagates via `?` before we ever get here — so an
    // unauthorized caller can never reach federation. Guarded in CI by the
    // `tests/authz.rs` `decide_backend_auth` unit tests (an unauthorized outcome
    // ⇒ AccessDenied with no options emitted) and end-to-end by
    // tests/test_federation.py's test_restricted_product_denied_to_anonymous.
    span.record("auth_type", connection.authentication.kind());
    decide_backend_auth(
        Some(&connection.authentication),
        connection.read_only,
        is_write,
        subject.is_some(),
        &permissions,
        &connection.data_connection_id,
        &backend_type,
        &mut backend_options,
    )?;

    // 5. Build prefix: connection.base_prefix + mirror.prefix
    let base_prefix = connection.details.base_prefix.as_deref().unwrap_or("");
    let mirror_prefix = &mirror.prefix;
    let full_prefix = format!("{}{}", base_prefix, mirror_prefix);
    let backend_prefix = if full_prefix.is_empty() {
        None
    } else {
        Some(full_prefix)
    };

    let config = BucketConfig {
        name: format!("{}{}{}", account, crate::BUCKET_SEPARATOR, product),
        backend_type: backend_type.parse()?,
        backend_prefix,
        // Proxy-client-facing: Source Cooperative authorizes callers via its own
        // JWT (enforced upstream at the subject-scoped fetch), not S3 request
        // signing to the proxy — so the proxy accepts anonymous S3 requests and
        // does its own authz. Always true, including for private/federated
        // connections (whose backend auth is handled separately above).
        anonymous_access: true,
        allowed_roles: vec![],
        backend_options,
    };

    span.record("backend_type", config.backend_type.as_str());
    tracing::debug!(
        prefix = ?config.backend_prefix,
        options = ?config.backend_options,
        "product resolved",
    );

    Ok(config)
}
