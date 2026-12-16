//! Deserialize every stub fixture (tests/fixtures/*.json, served by
//! tests/stub_api.py) through the proxy's real serde structs, asserting the
//! parsed *semantics* the integration tests depend on. This is what ties the
//! stub to src/source_api/types.rs: a field rename or a new required field
//! fails here at `cargo test` time instead of as a mystery 500 in the
//! integration job.
//!
//! Wasm-free modules are included via `#[path]` (the lib is `cdylib` with
//! `test = false`), mirroring tests/authz.rs.

#[path = "../src/backend_auth.rs"]
mod backend_auth;
#[path = "../src/source_api/types.rs"]
mod types;

use backend_auth::BackendAuth;
use types::{DataConnection, SourceProduct, SourceProductList};

#[test]
fn product_fixture_is_public_with_resolvable_mirror() {
    let p: SourceProduct = serde_json::from_str(include_str!("fixtures/product.json")).unwrap();
    assert!(
        p.is_public(),
        "reads through the stub assume a public product"
    );
    assert!(
        p.metadata.mirrors.contains_key(&p.metadata.primary_mirror),
        "primary_mirror must resolve or every request is BucketNotFound"
    );
}

#[test]
fn write_probe_product_fixture_is_public_with_resolvable_mirror() {
    let p: SourceProduct =
        serde_json::from_str(include_str!("fixtures/product_write_probe.json")).unwrap();
    assert!(p.is_public());
    assert!(p.metadata.mirrors.contains_key(&p.metadata.primary_mirror));
}

#[test]
fn read_connection_fixture_is_unsigned_and_writable() {
    let c: DataConnection =
        serde_json::from_str(include_str!("fixtures/data_connection.json")).unwrap();
    assert_eq!(
        c.authentication,
        BackendAuth::Unsigned,
        "CI reads the public bucket without credentials on purpose"
    );
    assert!(!c.read_only);
}

#[test]
fn write_probe_connection_fixture_is_federated() {
    let c: DataConnection =
        serde_json::from_str(include_str!("fixtures/data_connection_write_probe.json")).unwrap();
    assert!(
        matches!(c.authentication, BackendAuth::S3WebIdentityRole { .. }),
        "the write probe exists to route through the federated auth path"
    );
}

#[test]
fn restricted_product_fixture_is_not_public() {
    let p: SourceProduct =
        serde_json::from_str(include_str!("fixtures/product_restricted.json")).unwrap();
    assert!(
        !p.is_public(),
        "the restricted probe exists to exercise the non-public path"
    );
}

#[test]
fn only_public_and_unlisted_products_are_edge_cacheable() {
    let product = |visibility: &str, disabled: bool| -> SourceProduct {
        let mut p: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/product.json")).unwrap();
        p["visibility"] = visibility.into();
        p["disabled"] = disabled.into();
        serde_json::from_value(p).unwrap()
    };
    assert!(product("public", false).is_edge_cacheable());
    let unlisted = product("unlisted", false);
    assert!(unlisted.is_edge_cacheable());
    assert!(
        !unlisted.is_public(),
        "unlisted stays private to downstream caches"
    );
    assert!(!product("restricted", false).is_edge_cacheable());
    assert!(!product("something-new", false).is_edge_cacheable());
    assert!(!product("public", true).is_edge_cacheable());
    let restricted: SourceProduct =
        serde_json::from_str(include_str!("fixtures/product_restricted.json")).unwrap();
    assert!(!restricted.is_edge_cacheable());
}

#[test]
fn product_list_wrapper_parses() {
    // The stub wraps the product fixture as a page, {"items": [...],
    // "next_cursor": ...}, for the account listing route; pin that shape, and
    // the unpaged {"products": [...]} the API answered with before it.
    let product = include_str!("fixtures/product.json");
    let page: SourceProductList =
        serde_json::from_str(&format!(r#"{{"items":[{product}],"next_cursor":"abc"}}"#)).unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.next_cursor.as_deref(), Some("abc"));
    let last: SourceProductList =
        serde_json::from_str(&format!(r#"{{"items":[{product}],"next_cursor":null}}"#)).unwrap();
    assert_eq!(last.next_cursor, None);
    let unpaged: SourceProductList =
        serde_json::from_str(&format!(r#"{{"products":[{product}]}}"#)).unwrap();
    assert_eq!((unpaged.items.len(), unpaged.next_cursor), (1, None));
}

// ── backend_options: provider → (backend_type, multistore options) ──────────

fn details(json: &str) -> types::DataConnectionDetails {
    serde_json::from_str(json).unwrap()
}

#[test]
fn s3_endpoint_derived_from_region_when_absent() {
    let (backend_type, opts) = details(r#"{"provider":"s3","bucket":"b","region":"us-west-2"}"#)
        .backend_options()
        .unwrap();
    assert_eq!(backend_type, "s3");
    assert_eq!(opts["endpoint"], "https://s3.us-west-2.amazonaws.com");
    assert_eq!(opts["region"], "us-west-2");
    assert_eq!(opts["bucket_name"], "b");
}

#[test]
fn explicit_endpoint_wins_over_region() {
    // An S3-compatible connection (Cloudflare R2) carries region "auto"; deriving
    // the endpoint from it yields the unresolvable https://s3.auto.amazonaws.com
    // and every backend fetch dies at DNS (Cloudflare 1016 → 530 to the client).
    let (_, opts) = details(
        r#"{"provider":"s3","bucket":"b","region":"auto",
            "endpoint":"https://acct.r2.cloudflarestorage.com"}"#,
    )
    .backend_options()
    .unwrap();
    assert_eq!(opts["endpoint"], "https://acct.r2.cloudflarestorage.com");
    assert_eq!(opts["region"], "auto");
}

#[test]
fn unsupported_provider_errors() {
    assert!(details(r#"{"provider":"ftp"}"#).backend_options().is_err());
}
