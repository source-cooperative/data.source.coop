#[path = "../src/analytics.rs"]
mod analytics;

use analytics::{access_key_id, hash_ip, strip_range_unit, RequestEvent};

fn event<'a>() -> RequestEvent<'a> {
    RequestEvent {
        account_id: "cholmes",
        product_id: "admin-boundaries",
        file_path: "countries.parquet",
        method: "GET",
        user_id: "",
        access_key_id: "",
        client_ip_hash: "deadbeef",
        range: "0-1023", // already stripped of the "bytes=" unit prefix
        country: "US",
        content_type: "application/octet-stream",
        bytes_sent: 1024.0,
        status_code: 200.0,
        duration_ms: 42.5,
    }
}

// ── RequestEvent schema ─────────────────────────────────────────────

#[test]
fn index_is_account_slash_product() {
    assert_eq!(event().index(), "cholmes/admin-boundaries");
}

#[test]
fn blobs_in_schema_order() {
    assert_eq!(
        event().blobs(),
        [
            "cholmes",                  // blob1: account_id
            "admin-boundaries",         // blob2: product_id
            "countries.parquet",        // blob3: file_path
            "GET",                      // blob4: method
            "",                         // blob5: user_id (anonymous)
            "US",                       // blob6: country
            "application/octet-stream", // blob7: content_type
            "deadbeef",                 // blob8: client_ip_hash
            "0-1023",                   // blob9: range (bytes= prefix stripped)
            "",                         // blob10: access_key_id (anonymous)
        ]
    );
}

#[test]
fn doubles_in_schema_order() {
    assert_eq!(
        event().doubles(),
        [
            1024.0, // double1: bytes_sent
            200.0,  // double2: status_code
            42.5,   // double3: duration_ms
        ]
    );
}

#[test]
fn file_path_blob_truncated_to_256_bytes() {
    let long_path = "a".repeat(300);
    let ev = RequestEvent {
        file_path: &long_path,
        ..event()
    };
    let blobs = ev.blobs();
    assert_eq!(blobs[2].len(), 256);
}

#[test]
fn file_path_truncation_respects_char_boundaries() {
    // 'é' is 2 bytes in UTF-8; 130 of them = 260 bytes, and byte 256 falls
    // mid-character, so truncation must back off to 255 bytes.
    let long_path = "é".repeat(130);
    let ev = RequestEvent {
        file_path: &long_path,
        ..event()
    };
    let blobs = ev.blobs();
    assert!(blobs[2].len() <= 256);
    assert!(blobs[2].chars().all(|c| c == 'é'));
}

// ── hash_ip ─────────────────────────────────────────────────────────

#[test]
fn hash_ip_is_deterministic_and_hex() {
    let a = hash_ip("203.0.113.7", "salt");
    assert_eq!(a, hash_ip("203.0.113.7", "salt"));
    assert_eq!(a.len(), 64); // SHA-256 hex
    assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn hash_ip_salt_changes_output() {
    // Same IP, different salt → different hash (salt actually participates).
    assert_ne!(hash_ip("203.0.113.7", "a"), hash_ip("203.0.113.7", "b"));
}

#[test]
fn hash_ip_empty_ip_stays_empty() {
    // Unknown client → empty, so anonymous requests don't all collapse to one
    // hash of the empty string.
    assert_eq!(hash_ip("", "salt"), "");
}

// ── strip_range_unit ────────────────────────────────────────────────

#[test]
fn strip_range_unit_drops_bytes_prefix() {
    assert_eq!(strip_range_unit("bytes=0-1023"), "0-1023");
    assert_eq!(strip_range_unit("bytes=1024-"), "1024-");
    // Prefix absent → value preserved verbatim (empty stays empty; a non-bytes
    // unit is not silently mangled).
    assert_eq!(strip_range_unit(""), "");
    assert_eq!(strip_range_unit("items=0-5"), "items=0-5");
}

// ── access_key_id ───────────────────────────────────────────────────

#[test]
fn access_key_id_from_authorization_header() {
    let auth = "AWS4-HMAC-SHA256 Credential=STSPRXYABC123/20261116/us-east-1/s3/aws4_request, \
                SignedHeaders=host;x-amz-date, Signature=deadbeef";
    assert_eq!(access_key_id(auth, None), "STSPRXYABC123");
}

/// The `Authorization` header is not signed, so text a client adds to it must
/// not change the recorded key: only the `Credential=` part multistore verified
/// counts.
#[test]
fn access_key_id_ignores_credential_text_outside_the_credential_part() {
    let auth = "AWS4-HMAC-SHA256 X=Credential=OTHERKEY, \
                Credential=STSPRXYABC123/20261116/us-east-1/s3/aws4_request, \
                SignedHeaders=host;x-amz-date, Signature=deadbeef";
    assert_eq!(access_key_id(auth, None), "STSPRXYABC123");
}

#[test]
fn access_key_id_empty_when_unsigned_or_malformed() {
    assert_eq!(access_key_id("", None), "");
    assert_eq!(access_key_id("Bearer abc", None), "");
}

const PRESIGNED: &str = "X-Amz-Algorithm=AWS4-HMAC-SHA256\
    &X-Amz-Credential=STSPRXYQRY456%2F20261116%2Fus-east-1%2Fs3%2Faws4_request\
    &X-Amz-Date=20261116T000000Z&X-Amz-Expires=300&X-Amz-SignedHeaders=host\
    &X-Amz-Signature=deadbeef";

#[test]
fn access_key_id_from_a_presigned_query() {
    assert_eq!(access_key_id("", Some(PRESIGNED)), "STSPRXYQRY456");
    assert_eq!(access_key_id("", Some("list-type=2")), "");
}

/// Multistore verifies the header when there is one and ignores the query, so
/// the recorded key must come from the header too.
#[test]
fn access_key_id_prefers_the_header_as_multistore_does() {
    let auth = "AWS4-HMAC-SHA256 Credential=STSPRXYABC123/20261116/us-east-1/s3/aws4_request, \
                SignedHeaders=host;x-amz-date, Signature=deadbeef";
    assert_eq!(access_key_id(auth, Some(PRESIGNED)), "STSPRXYABC123");
}
