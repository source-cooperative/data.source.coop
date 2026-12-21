//! Access log records (ADR-024): one per product request that a storage backend
//! answered, for the account that owns the product.
//!
//! Builds the records; [`crate::access_log_sink`] sends them. Kept wasm-free so
//! it can be unit-tested natively (see `tests/access_log.rs`).

use http::HeaderMap;
use multistore::middleware::CompletedRequest;
use multistore::types::{ResolvedIdentity, S3Operation};
use percent_encoding::percent_decode_str;
use serde::Serialize;

use crate::analytics::{access_key_id, strip_range_unit, truncate_to_byte_limit};

const MAX_TEXT_BYTES: usize = 256;
const MAX_URI_BYTES: usize = 1024;

/// The query parameters of a presigned URL that make it usable, or name who
/// signed it. Lowercase.
const SIGNING_PARAMS: [&str; 3] = [
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
];

/// One access log record. The field names are the columns of the
/// `product_requests` stream, whose schema is
/// `pipelines/product_requests.schema.json`; a test keeps the two in step,
/// because Pipelines drops a record that does not match, silently.
///
/// Text the client did not send is empty, as in Analytics Engine (ADR-008). A
/// number that is not known is null.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Record {
    pub request_id: String,
    /// The record's number within the request. `(request_id, seq)` is unique.
    pub seq: u32,
    pub trace_id: String,
    pub time: String,
    pub account: String,
    pub product: String,
    pub key: String,
    pub request_uri: String,
    pub method: String,
    pub operation: &'static str,
    pub http_status: u16,
    pub error_code: String,
    pub total_time: u64,
    pub turn_around_time: Option<u64>,
    pub authentication_type: &'static str,
    pub signature_version: &'static str,
    pub user_id: String,
    pub access_key_id: String,
    pub content_type: String,
    pub range: String,
    pub object_size: Option<u64>,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub remote_ip: String,
    pub user_agent: String,
    pub referer: String,
    pub country: String,
    #[serde(flatten)]
    pub network: Network,
}

/// What Cloudflare knows about the client's connection, from `request.cf`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Network {
    pub asn: Option<u32>,
    pub as_organization: String,
    pub region: String,
    pub city: String,
    pub postal_code: String,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub timezone: String,
    pub colo: String,
    pub http_protocol: String,
    pub tls_version: String,
    pub client_rtt_ms: Option<u32>,
}

/// What is known of a request before it is dispatched.
pub struct Request {
    pub request_id: String,
    pub trace_id: String,
    /// When the request arrived, in RFC 3339.
    pub time: String,
    pub method: http::Method,
    /// Path and query as the client sent them, still percent-encoded.
    pub uri: String,
    pub headers: HeaderMap,
    pub network: Network,
}

impl Request {
    /// The records `completed` calls for: none unless a backend answered, one
    /// for each key of a batch delete, two for a copy, and one otherwise.
    pub fn records(&self, completed: &CompletedRequest<'_>, total_time: u64) -> Vec<Record> {
        // Cloudflare answers 530 itself when it can't resolve or connect to
        // the backend, so that status never came from storage.
        if !completed.reached_backend || completed.status == 530 {
            return Vec::new();
        }
        let Some(operation) = completed.operation else {
            return Vec::new();
        };
        let record = |seq: usize, bucket: &str, key: &str| {
            // `bucket` is the resolved product, not the raw path: a path-style
            // listing (`/acct?prefix=prod/`) names its product in the query.
            let (account, product) = bucket.split_once(crate::BUCKET_SEPARATOR)?;
            Some(Record {
                seq: seq as u32,
                account: account.to_string(),
                product: product.to_string(),
                key: cut(key),
                ..self.common(completed, operation, total_time)
            })
        };
        let bucket = completed.bucket.unwrap_or_default();
        match operation {
            S3Operation::DeleteObjects { .. } => completed
                .deleted_keys
                .iter()
                .enumerate()
                .filter_map(|(seq, key)| {
                    let mut record = record(seq, bucket, key)?;
                    if seq > 0 {
                        // The sizes are the whole request's. On one record only,
                        // so that a sum over the records counts them once.
                        record.bytes_sent = 0;
                        record.bytes_received = 0;
                    }
                    Some(record)
                })
                .collect(),
            S3Operation::CopyObject {
                key,
                src_bucket,
                src_key,
                ..
            } => [record(0, src_bucket, src_key), record(1, bucket, key)]
                .into_iter()
                .flatten()
                .collect(),
            _ => record(0, bucket, operation.key()).into_iter().collect(),
        }
    }

    /// The columns every record of the request shares.
    fn common(&self, c: &CompletedRequest<'_>, op: &S3Operation, total_time: u64) -> Record {
        let header = |name: &str| text(&self.headers, name);
        let (path, query) = match self.uri.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (self.uri.as_str(), None),
        };
        let authorization = header("authorization");
        let principal = match c.identity {
            Some(ResolvedIdentity::Authenticated(auth)) => Some(auth.principal_name.as_str()),
            _ => None,
        };
        let is_head = self.method == http::Method::HEAD;
        Record {
            request_id: self.request_id.clone(),
            trace_id: self.trace_id.clone(),
            time: self.time.clone(),
            request_uri: request_uri(path, query),
            method: self.method.to_string(),
            operation: operation_name(op, query),
            http_status: c.status,
            error_code: c.error_code.unwrap_or_default().to_string(),
            total_time,
            turn_around_time: c.backend_time.map(|t| t.as_millis() as u64),
            // Multistore checks the header first and the query only without
            // one, so this says which signature was verified.
            authentication_type: match principal {
                None => "",
                Some(_) if authorization.is_empty() => "QueryString",
                Some(_) => "AuthHeader",
            },
            signature_version: if principal.is_some() { "SigV4" } else { "" },
            user_id: principal.unwrap_or_default().to_string(),
            // Unverified until there is a principal.
            access_key_id: principal
                .map(|_| access_key_id(authorization, query))
                .unwrap_or_default(),
            content_type: cut(text(c.response_headers, "content-type")),
            range: cut(strip_range_unit(header("range"))),
            object_size: object_size(op, c.status, c.response_headers),
            bytes_sent: if is_head {
                0
            } else {
                c.response_bytes.unwrap_or(0)
            },
            bytes_received: ["x-amz-decoded-content-length", "content-length"]
                .iter()
                .find_map(|name| header(name).parse().ok())
                .unwrap_or(0),
            remote_ip: header("cf-connecting-ip").to_string(),
            user_agent: cut(header("user-agent")),
            referer: cut(header("referer").split(['?', '#']).next().unwrap_or("")),
            country: header("cf-ipcountry").to_string(),
            network: self.network.clone(),
            ..Record::default()
        }
    }
}

fn cut(s: &str) -> String {
    truncate_to_byte_limit(s, MAX_TEXT_BYTES).to_string()
}

/// A header's value, empty when absent or not visible ASCII.
fn text<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// Path and query without the parameters that would make a presigned URL
/// usable. They go before the cut, and their names are compared decoded, since
/// `X%2DAmz-Signature` names the same parameter.
fn request_uri(path: &str, query: Option<&str>) -> String {
    let kept: Vec<&str> = query
        .unwrap_or("")
        .split('&')
        .filter(|param| {
            let name = param.split('=').next().unwrap_or("");
            let name = percent_decode_str(name).decode_utf8_lossy().to_lowercase();
            !param.is_empty() && !SIGNING_PARAMS.contains(&name.as_str())
        })
        .collect();
    let uri = if kept.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", kept.join("&"))
    };
    truncate_to_byte_limit(&uri, MAX_URI_BYTES).to_string()
}

/// The operation's name in the S3 API.
fn operation_name(op: &S3Operation, query: Option<&str>) -> &'static str {
    match op {
        S3Operation::GetObject { .. } => "GetObject",
        S3Operation::HeadObject { .. } => "HeadObject",
        S3Operation::PutObject { .. } => "PutObject",
        S3Operation::CreateMultipartUpload { .. } => "CreateMultipartUpload",
        S3Operation::UploadPart { .. } => "UploadPart",
        S3Operation::CompleteMultipartUpload { .. } => "CompleteMultipartUpload",
        S3Operation::AbortMultipartUpload { .. } => "AbortMultipartUpload",
        S3Operation::DeleteObject { .. } => "DeleteObject",
        S3Operation::CopyObject { .. } => "CopyObject",
        S3Operation::DeleteObjects { .. } => "DeleteObjects",
        S3Operation::ListBucket { .. } => {
            let v2 = query.is_some_and(|q| q.split('&').any(|p| p == "list-type=2"));
            if v2 {
                "ListObjectsV2"
            } else {
                "ListObjects"
            }
        }
        S3Operation::ListBuckets => "ListBuckets",
    }
}

/// The full size of the object a read returned, whole or in part.
fn object_size(op: &S3Operation, status: u16, headers: &HeaderMap) -> Option<u64> {
    if !matches!(
        op,
        S3Operation::GetObject { .. } | S3Operation::HeadObject { .. }
    ) {
        return None;
    }
    match status {
        200 => text(headers, "content-length").parse().ok(),
        // `bytes 0-1023/4096`; the total is `*` when the backend doesn't know.
        206 => text(headers, "content-range")
            .rsplit_once('/')?
            .1
            .parse()
            .ok(),
        _ => None,
    }
}
