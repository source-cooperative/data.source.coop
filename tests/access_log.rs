//! The access log records of ADR-024 (`src/access_log.rs`).

#[path = "../src/access_log.rs"]
mod access_log;
#[path = "../src/analytics.rs"]
#[allow(dead_code)]
mod analytics;

pub(crate) const BUCKET_SEPARATOR: &str = ":";

use access_log::{Network, Record, Request};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use multistore::middleware::CompletedRequest;
use multistore::types::{AuthenticatedIdentity, ResolvedIdentity, S3Operation};
use std::time::Duration;

const BUCKET: &str = "acct:prod";
const AUTH: &str = "AWS4-HMAC-SHA256 Credential=AKID/20261221/us-east-1/s3/aws4_request, \
                    SignedHeaders=host;x-amz-date, Signature=deadbeef";

fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    pairs
        .iter()
        .map(|(k, v)| {
            (
                HeaderName::from_static(k),
                HeaderValue::from_str(v).unwrap(),
            )
        })
        .collect()
}

fn request(method: Method, uri: &str, pairs: &[(&'static str, &str)]) -> Request {
    Request {
        request_id: "ray-IAD".into(),
        trace_id: "trace".into(),
        time: "2026-12-21T00:00:00.000Z".into(),
        method,
        uri: uri.into(),
        headers: headers(pairs),
        network: Network {
            asn: Some(38),
            latitude: Some(40.1),
            ..Network::default()
        },
    }
}

fn get(key: &str) -> S3Operation {
    S3Operation::GetObject {
        bucket: BUCKET.into(),
        key: key.into(),
        version: None,
    }
}

fn signed() -> ResolvedIdentity {
    ResolvedIdentity::Authenticated(AuthenticatedIdentity {
        principal_name: "user-1".into(),
        allowed_scopes: vec![],
    })
}

fn completed<'a>(operation: &'a S3Operation, response: &'a HeaderMap) -> CompletedRequest<'a> {
    CompletedRequest {
        request_id: "multistore-uuid",
        identity: Some(&ResolvedIdentity::Anonymous),
        operation: Some(operation),
        bucket: Some(BUCKET),
        status: 200,
        response_bytes: Some(100),
        request_bytes: None,
        was_forwarded: true,
        reached_backend: true,
        backend_time: Some(Duration::from_millis(7)),
        response_headers: response,
        error_code: None,
        deleted_keys: &[],
        source_ip: None,
    }
}

fn one(request: Request, completed: CompletedRequest<'_>) -> Record {
    let mut records = request.records(&completed, 12);
    assert_eq!(records.len(), 1, "{records:?}");
    records.remove(0)
}

/// Pipelines accepts a record that does not match the stream's schema and then
/// drops it, so a column added on one side only would lose every record.
#[test]
fn a_record_has_exactly_the_columns_of_the_stream() {
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../pipelines/product_requests.schema.json")).unwrap();
    let response = headers(&[("content-length", "100")]);
    let record = one(
        request(Method::GET, "/acct/prod/k", &[]),
        completed(&get("k"), &response),
    );
    let record = serde_json::to_value(record).unwrap();
    let record = record.as_object().unwrap();

    let fields = schema["fields"].as_array().unwrap();
    let mut columns: Vec<&str> = fields.iter().map(|f| f["name"].as_str().unwrap()).collect();
    let mut keys: Vec<&str> = record.keys().map(String::as_str).collect();
    columns.sort_unstable();
    keys.sort_unstable();
    assert_eq!(columns, keys);

    for field in fields {
        let (name, kind) = (
            field["name"].as_str().unwrap(),
            field["type"].as_str().unwrap(),
        );
        let value = &record[name];
        let matches = match kind {
            "string" | "timestamp" => value.is_string(),
            "int32" | "int64" => value.is_u64() || value.is_null(),
            "float64" => value.is_f64() || value.is_null(),
            other => panic!("unexpected type {other}"),
        };
        assert!(matches, "{name} is {value}, not {kind}");
        assert!(
            !(field["required"].as_bool().unwrap() && value.is_null()),
            "{name} is required"
        );
    }
}

#[test]
fn an_anonymous_read() {
    let response = headers(&[("content-type", "image/tiff"), ("content-length", "100")]);
    let r = one(
        request(
            Method::GET,
            "/acct/prod/a%20b.tif?x=1",
            &[
                ("cf-connecting-ip", "192.0.2.7"),
                ("cf-ipcountry", "US"),
                ("user-agent", "GDAL"),
                ("referer", "https://example.com/map?token=secret#frag"),
                // Unverified, so neither column may show it.
                ("authorization", AUTH),
            ],
        ),
        completed(&get("a b.tif"), &response),
    );
    assert_eq!((r.account.as_str(), r.product.as_str()), ("acct", "prod"));
    assert_eq!((r.key.as_str(), r.seq), ("a b.tif", 0));
    assert_eq!(r.request_uri, "/acct/prod/a%20b.tif?x=1");
    assert_eq!(
        (r.request_id.as_str(), r.operation),
        ("ray-IAD", "GetObject")
    );
    assert_eq!((r.total_time, r.turn_around_time), (12, Some(7)));
    assert_eq!((r.bytes_sent, r.object_size), (100, Some(100)));
    assert_eq!(r.remote_ip, "192.0.2.7");
    assert_eq!(r.referer, "https://example.com/map");
    assert_eq!(r.content_type, "image/tiff");
    assert_eq!((r.authentication_type, r.signature_version), ("", ""));
    assert_eq!((r.user_id.as_str(), r.access_key_id.as_str()), ("", ""));
}

#[test]
fn only_a_request_a_backend_answered_is_logged() {
    let response = HeaderMap::new();
    let op = get("k");
    let count = |c: CompletedRequest<'_>| {
        request(Method::GET, "/acct/prod/k", &[])
            .records(&c, 1)
            .len()
    };
    let base = || completed(&op, &response);
    assert_eq!(
        count(CompletedRequest {
            status: 404,
            ..base()
        }),
        1
    );
    assert_eq!(
        count(CompletedRequest {
            reached_backend: false,
            ..base()
        }),
        0
    );
    // Cloudflare's own answer when it cannot resolve the backend.
    assert_eq!(
        count(CompletedRequest {
            status: 530,
            ..base()
        }),
        0
    );
}

#[test]
fn signed_requests_name_the_principal_and_how_they_signed() {
    let (response, op, identity) = (HeaderMap::new(), get("k"), signed());
    let sign = |uri: &str, pairs: &[(&'static str, &str)]| {
        let c = CompletedRequest {
            identity: Some(&identity),
            ..completed(&op, &response)
        };
        one(request(Method::GET, uri, pairs), c)
    };
    let header = sign("/acct/prod/k", &[("authorization", AUTH)]);
    assert_eq!(header.authentication_type, "AuthHeader");
    assert_eq!(header.signature_version, "SigV4");
    assert_eq!(
        (header.user_id.as_str(), header.access_key_id.as_str()),
        ("user-1", "AKID")
    );

    let query = sign(
        "/acct/prod/k?X-Amz-Algorithm=AWS4-HMAC-SHA256\
         &X-Amz-Credential=QKID%2F20261221%2Fus-east-1%2Fs3%2Faws4_request\
         &X-Amz-Date=20261221T000000Z&X-Amz-Expires=300&X-Amz-SignedHeaders=host\
         &X-Amz-Signature=deadbeef",
        &[],
    );
    assert_eq!(query.authentication_type, "QueryString");
    assert_eq!(query.access_key_id, "QKID");
}

#[test]
fn a_presigned_url_is_logged_without_what_makes_it_usable() {
    let (response, op) = (HeaderMap::new(), get("k"));
    let uri =
        |uri: &str| one(request(Method::GET, uri, &[]), completed(&op, &response)).request_uri;
    assert_eq!(
        uri("/a/p/k?X-Amz-Date=1&X-Amz-Signature=s&X-Amz-Credential=c&X-Amz-Security-Token=t&y=2"),
        "/a/p/k?X-Amz-Date=1&y=2"
    );
    // However the names are spelled.
    assert_eq!(
        uri("/a/p/k?x-amz-signature=s&X%2DAmz%2dSecurity-Token=t"),
        "/a/p/k"
    );
    // The parameters go before the cut, so none can straddle it.
    let long = format!("/a/p/k?pad={}&X-Amz-Signature=SECRET", "x".repeat(1000));
    let logged = uri(&long);
    assert!(
        logged.len() <= 1024 && !logged.contains("X-Amz-S"),
        "{logged}"
    );
    assert_eq!(uri(&format!("/{}", "x".repeat(2000))).len(), 1024);
}

#[test]
fn a_listing_is_logged_for_the_product_it_names_in_the_query() {
    let response = HeaderMap::new();
    let list = |query: Option<&str>| S3Operation::ListBucket {
        bucket: BUCKET.into(),
        raw_query: query.map(str::to_string),
    };
    let op = list(Some("list-type=2&prefix=dir/"));
    let r = one(
        request(Method::GET, "/acct?list-type=2&prefix=prod/dir/", &[]),
        completed(&op, &response),
    );
    assert_eq!((r.product.as_str(), r.key.as_str()), ("prod", ""));
    assert_eq!(r.operation, "ListObjectsV2");
    assert_eq!(r.request_uri, "/acct?list-type=2&prefix=prod/dir/");
    assert_eq!(r.object_size, None);

    let op = list(None);
    let r = one(
        request(Method::GET, "/acct/prod", &[]),
        completed(&op, &response),
    );
    assert_eq!(r.operation, "ListObjects");
}

#[test]
fn a_batch_delete_gives_one_record_for_each_key_sent() {
    let response = HeaderMap::new();
    let op = S3Operation::DeleteObjects {
        bucket: BUCKET.into(),
    };
    let keys = ["a".to_string(), "b".to_string()];
    let c = CompletedRequest {
        deleted_keys: &keys,
        ..completed(&op, &response)
    };
    let r = request(
        Method::POST,
        "/acct/prod?delete",
        &[("content-length", "50")],
    )
    .records(&c, 1);
    let seen: Vec<_> = r
        .iter()
        .map(|r| (r.seq, r.key.as_str(), r.bytes_sent, r.bytes_received))
        .collect();
    // The request's sizes appear once, so summing the records is right.
    assert_eq!(seen, [(0, "a", 100, 50), (1, "b", 0, 0)]);
}

#[test]
fn a_copy_gives_the_source_and_destination_accounts_a_record_each() {
    let response = HeaderMap::new();
    let op = S3Operation::CopyObject {
        bucket: BUCKET.into(),
        key: "to".into(),
        src_bucket: "other:data".into(),
        src_key: "from".into(),
        src_version: None,
    };
    let r = request(Method::PUT, "/acct/prod/to", &[]).records(&completed(&op, &response), 1);
    let seen: Vec<_> = r
        .iter()
        .map(|r| {
            (
                r.seq,
                r.account.as_str(),
                r.product.as_str(),
                r.key.as_str(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [(0, "other", "data", "from"), (1, "acct", "prod", "to")]
    );
}

#[test]
fn sizes() {
    let op = get("k");
    let head = S3Operation::HeadObject {
        bucket: BUCKET.into(),
        key: "k".into(),
    };
    let size = |method, op, status, pairs: &[(&'static str, &str)]| {
        let response = headers(pairs);
        let c = CompletedRequest {
            status,
            ..completed(op, &response)
        };
        let r = one(
            request(method, "/acct/prod/k", &[("range", "bytes=0-9")]),
            c,
        );
        (r.object_size, r.bytes_sent, r.range)
    };
    let range = || "0-9".to_string();
    let part = [
        ("content-range", "bytes 0-9/4096"),
        ("content-length", "10"),
    ];
    assert_eq!(
        size(Method::GET, &op, 206, &part),
        (Some(4096), 100, range())
    );
    let unknown = [("content-range", "bytes 0-9/*")];
    assert_eq!(size(Method::GET, &op, 206, &unknown).0, None);
    let whole = [("content-length", "4096")];
    assert_eq!(
        size(Method::HEAD, &head, 200, &whole),
        (Some(4096), 0, range())
    );
    assert_eq!(size(Method::GET, &op, 404, &whole).0, None);
}

#[test]
fn an_upload_logs_the_decoded_size() {
    let response = HeaderMap::new();
    let op = S3Operation::PutObject {
        bucket: BUCKET.into(),
        key: "k".into(),
    };
    let received = |pairs: &[(&'static str, &str)]| {
        one(
            request(Method::PUT, "/acct/prod/k", pairs),
            completed(&op, &response),
        )
        .bytes_received
    };
    let chunked = [
        ("content-length", "120"),
        ("x-amz-decoded-content-length", "100"),
    ];
    assert_eq!(received(&chunked), 100);
    assert_eq!(received(&[("content-length", "120")]), 120);
    assert_eq!(received(&[]), 0);
}
