//! Native unit tests for the 5xx origin classifier (`error_origin`), included
//! via `#[path]` like `tests/trace.rs`.

#[path = "../src/error_origin.rs"]
#[allow(dead_code)]
mod error_origin;

use error_origin::{
    classify, is_cloudflare_page, user_message, xml_tag, ErrorOrigin, Origin, Signals,
    STS_TIMEOUT_MS,
};
use multistore::error::ProxyError;

const SLOWDOWN: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>SlowDown</Code>\
    <Message>Please reduce your request rate.</Message><RequestId>PYXJWZW9DDWRF00D</RequestId>\
    <HostId>abc=</HostId></Error>";

fn relayed(status: u16) -> Signals<'static> {
    Signals {
        status,
        relayed: true,
        duration_ms: 30.0,
        ..Signals::default()
    }
}

fn gateway(status: u16, duration_ms: f64) -> Signals<'static> {
    Signals {
        status,
        relayed: false,
        duration_ms,
        ..Signals::default()
    }
}

fn is(origin: Origin, class: &'static str) -> ErrorOrigin {
    ErrorOrigin::new(origin, class)
}

// ── Relayed responses ───────────────────────────────────────────────

#[test]
fn s3_slowdown_is_upstream_throttling() {
    let s = Signals {
        amz_request_id: "PYXJWZW9DDWRF00D",
        code: xml_tag(SLOWDOWN, "Code"),
        ..relayed(503)
    };
    assert_eq!(classify(&s, None), is(Origin::Upstream, "s3_slowdown"));
}

#[test]
fn s3_503_without_a_body_is_unknown() {
    // A HEAD 503 carries no body, so no code: the amz id alone says S3 answered.
    let s = Signals {
        amz_request_id: "W1H7E2DE5HKFZ632",
        ..relayed(503)
    };
    assert_eq!(classify(&s, None), is(Origin::Upstream, "s3_503_unknown"));
}

#[test]
fn s3_503_with_another_code_is_upstream_unavailable() {
    let s = Signals {
        amz_request_id: "W1H7E2DE5HKFZ632",
        code: Some("ServiceUnavailable"),
        ..relayed(503)
    };
    assert_eq!(classify(&s, None), is(Origin::Upstream, "s3_unavailable"));
}

#[test]
fn s3_500_is_upstream_error() {
    let s = Signals {
        amz_request_id: "0PZXMH7EA7CNQZ49",
        code: Some("InternalError"),
        ..relayed(500)
    };
    assert_eq!(classify(&s, None), is(Origin::Upstream, "s3_error"));
}

#[test]
fn azure_server_busy_is_upstream_throttling() {
    let s = Signals {
        ms_request_id: "1f2e3d4c-0000",
        code: Some("ServerBusy"),
        ..relayed(503)
    };
    assert_eq!(classify(&s, None), is(Origin::Upstream, "azure_throttled"));
    // Without its request id header, Azure's code still identifies it.
    let s = Signals {
        code: Some("ServerBusy"),
        ..relayed(503)
    };
    assert_eq!(classify(&s, None), is(Origin::Upstream, "azure_throttled"));
}

#[test]
fn cloudflare_52x_with_no_upstream_id_is_cloudflare() {
    // The PUT 520s (#206): no amz id, a 16-byte text/plain body.
    let s = Signals { ..relayed(520) };
    assert_eq!(classify(&s, None), is(Origin::Cloudflare, "cf_52x"));
    let s = Signals { ..relayed(522) };
    assert_eq!(classify(&s, None), is(Origin::Cloudflare, "cf_52x"));
}

#[test]
fn a_52x_with_an_amz_id_is_still_upstream() {
    let s = Signals {
        amz_request_id: "X",
        ..relayed(520)
    };
    assert_eq!(classify(&s, None).origin, Origin::Upstream);
}

#[test]
fn a_cloudflare_error_page_is_cloudflare() {
    let s = Signals {
        cloudflare_page: true,
        ..relayed(502)
    };
    assert_eq!(classify(&s, None), is(Origin::Cloudflare, "cf_other"));
    // Only Cloudflare sends a 530, so a HEAD's needs no page to say so.
    assert_eq!(
        classify(&relayed(530), None),
        is(Origin::Cloudflare, "cf_other")
    );
}

#[test]
fn another_front_ends_error_page_is_upstream() {
    // An S3-compatible endpoint behind nginx answers 502/503 in HTML.
    assert_eq!(
        classify(&relayed(503), None),
        is(Origin::Upstream, "upstream_unavailable")
    );
    assert_eq!(
        classify(&relayed(502), None),
        is(Origin::Upstream, "upstream_error")
    );
}

#[test]
fn cloudflare_pages_are_known_by_their_body() {
    assert!(is_cloudflare_page("error code: 1016"));
    assert!(is_cloudflare_page(
        "<!DOCTYPE html><div id=\"cf-error-details\">Bad gateway</div>"
    ));
    assert!(!is_cloudflare_page(
        "<html><head><title>502 Bad Gateway</title></head><hr><center>nginx</center></html>"
    ));
    assert!(!is_cloudflare_page(SLOWDOWN));
}

#[test]
fn a_bodiless_azure_503_is_throttling() {
    let s = Signals {
        ms_request_id: "1f2e3d4c-0000",
        ..relayed(503)
    };
    assert_eq!(classify(&s, None), is(Origin::Upstream, "azure_throttled"));
}

#[test]
fn gcs_5xx_is_upstream_whatever_its_body() {
    // Google's front end serves GCS's 502/503 as HTML.
    let s = Signals {
        gcs_upload_id: "ADPycdt",
        ..relayed(503)
    };
    assert_eq!(
        classify(&s, None),
        is(Origin::Upstream, "upstream_unavailable")
    );
    let s = Signals {
        gcs_upload_id: "ADPycdt",
        ..relayed(520)
    };
    assert_eq!(classify(&s, None).origin, Origin::Upstream);
}

#[test]
fn relayed_bodiless_5xx_without_upstream_id_is_upstream() {
    // A HEAD 5xx has no body and so no content type; Cloudflare's pages have one.
    let s = Signals { ..relayed(500) };
    assert_eq!(classify(&s, None), is(Origin::Upstream, "upstream_error"));
}

#[test]
fn relayed_xml_5xx_without_upstream_id_is_upstream() {
    assert_eq!(
        classify(&relayed(503), None),
        is(Origin::Upstream, "upstream_unavailable")
    );
    assert_eq!(
        classify(&relayed(500), None),
        is(Origin::Upstream, "upstream_error")
    );
}

// ── Gateway-built responses with a recorded cause ───────────────────

#[test]
fn sts_transport_error_at_the_timeout_is_sts_timeout() {
    let c = ProxyError::CredentialBrokerUnavailable("error sending request".into());
    let s = gateway(503, STS_TIMEOUT_MS as f64 + 10.0);
    assert_eq!(classify(&s, Some(&c)), is(Origin::Upstream, "sts_timeout"));
    // The same error, early, is a transport failure rather than a timeout.
    let s = gateway(503, 120.0);
    assert_eq!(
        classify(&s, Some(&c)),
        is(Origin::Upstream, "sts_unreachable")
    );
}

#[test]
fn sts_refusal_is_upstream_and_signing_failure_is_proxy() {
    let refused = ProxyError::BackendAuthError("InvalidIdentityToken".into());
    assert_eq!(
        classify(&gateway(502, 80.0), Some(&refused)),
        is(Origin::Upstream, "sts_refused")
    );
    // An Azure AD or GCP rejection arrives the same way as an AWS one.
    let azure = ProxyError::BackendAuthError("invalid_client".into());
    assert_eq!(
        classify(&gateway(502, 80.0), Some(&azure)),
        is(Origin::Upstream, "sts_refused")
    );
    let signing = ProxyError::BackendAuthError("ProviderKeyError".into());
    assert_eq!(
        classify(&gateway(502, 1.0), Some(&signing)),
        is(Origin::Proxy, "oidc_signing")
    );
}

#[test]
fn sts_throttling_and_outages_are_not_refusals() {
    for (code, class) in [
        ("Throttling", "sts_throttled"),
        ("ThrottlingException", "sts_throttled"),
        ("ServiceUnavailable", "sts_unavailable"),
        ("InternalFailure", "sts_unavailable"),
        ("IDPCommunicationError", "sts_unavailable"),
    ] {
        let c = ProxyError::BackendAuthError(code.into());
        assert_eq!(
            classify(&gateway(502, 80.0), Some(&c)),
            is(Origin::Upstream, class),
            "{code}"
        );
    }
}

#[test]
fn a_misconfigured_connection_is_proxy() {
    for code in ["UnsupportedAuthType", "ProviderMismatch"] {
        let c = ProxyError::BackendAuthError(code.into());
        assert_eq!(
            classify(&gateway(502, 40.0), Some(&c)),
            is(Origin::Proxy, "connection_config"),
            "{code}"
        );
    }
}

#[test]
fn source_api_failure_is_proxy() {
    // The registry flags its own failure: the error alone is an `Internal`.
    let c = ProxyError::Internal("API returned status 500".into());
    let s = Signals {
        source_api_failed: true,
        ..gateway(500, 40.0)
    };
    assert_eq!(
        classify(&s, Some(&c)),
        is(Origin::Proxy, "source_api_error")
    );
}

#[test]
fn azure_listing_cut_off_is_upstream() {
    // radiantearth/landcovernet, #329.
    let c = ProxyError::BackendError(
        "Generic MicrosoftAzure error: Error performing list request: Network connection lost."
            .into(),
    );
    assert_eq!(
        classify(&gateway(503, 40_000.0), Some(&c)),
        is(Origin::Upstream, "azure_list_cutoff")
    );
}

#[test]
fn r2_rejecting_auth_is_upstream_r2_auth() {
    // dynamical/, #331.
    let c = ProxyError::BackendError(
            "Generic S3 error: Error performing list request: Server returned non-2xx status \
             code: 400 Bad Request: <Error><Code>InvalidArgument</Code><Message>Authorization</Message></Error>"
                .into(),
        );
    assert_eq!(
        classify(&gateway(503, 50.0), Some(&c)),
        is(Origin::Upstream, "r2_auth")
    );
}

#[test]
fn a_key_with_an_empty_segment_is_proxy() {
    // #330.
    let c = ProxyError::BackendError(
        "Encountered object with invalid path: Path \"a//b\" contained empty path segment".into(),
    );
    assert_eq!(
        classify(&gateway(503, 300.0), Some(&c)),
        is(Origin::Proxy, "invalid_key_path")
    );
}

/// `object_store`'s text for a listing the store refused.
fn listing_error(store: &str, prefix: &str, status: &str, body: &str) -> ProxyError {
    ProxyError::BackendError(format!(
        "Generic {store} error: Error performing list request: Error performing GET \
         https://example.com/bucket?list-type=2&prefix={prefix} in 503ms - Server returned \
         non-2xx status code: {status}: {body}"
    ))
}

#[test]
fn listing_errors_by_status_and_code() {
    let slowdown = SLOWDOWN;
    for (store, prefix, status, body, origin, class) in [
        (
            "S3",
            "a/",
            "503 Service Unavailable",
            slowdown,
            Origin::Upstream,
            "s3_slowdown",
        ),
        (
            "S3",
            "a/",
            "503 Service Unavailable",
            "",
            Origin::Upstream,
            "s3_unavailable",
        ),
        (
            "GCS",
            "a/",
            "503 Service Unavailable",
            "",
            Origin::Upstream,
            "upstream_unavailable",
        ),
        (
            "GCS",
            "a/",
            "500 Internal Server Error",
            "",
            Origin::Upstream,
            "upstream_error",
        ),
        (
            "MicrosoftAzure",
            "a/",
            "503 Service Unavailable",
            "",
            Origin::Upstream,
            "azure_throttled",
        ),
        (
            "S3",
            "a/",
            "520 <unknown status code>",
            "error code: 520",
            Origin::Cloudflare,
            "cf_52x",
        ),
        // The caller's prefix and the elapsed time are not the status.
        (
            "S3",
            "tiles/503/",
            "400 Bad Request",
            "",
            Origin::Upstream,
            "backend_error",
        ),
        (
            "S3",
            "SlowDown/",
            "500 Internal Server Error",
            "",
            Origin::Upstream,
            "backend_error",
        ),
        (
            "MicrosoftAzure",
            "ServerBusy/503/",
            "400 Bad Request",
            "",
            Origin::Upstream,
            "azure_error",
        ),
        (
            "S3",
            "InvalidArgument/Authorization/",
            "400 Bad Request",
            "",
            Origin::Upstream,
            "backend_error",
        ),
    ] {
        let c = listing_error(store, prefix, status, body);
        assert_eq!(
            classify(&gateway(503, 30.0), Some(&c)),
            is(origin, class),
            "{store} {prefix} {status}"
        );
    }
    let unknown = ProxyError::BackendError("boom".into());
    assert_eq!(
        classify(&gateway(503, 30.0), Some(&unknown)),
        is(Origin::Upstream, "backend_error")
    );
}

#[test]
fn a_refused_batch_delete_by_status() {
    for (status, origin, class) in [
        (520, Origin::Cloudflare, "cf_52x"),
        (503, Origin::Upstream, "s3_unavailable"),
        (403, Origin::Upstream, "backend_error"),
    ] {
        let c = ProxyError::BackendError(format!(
            "backend rejected batch delete with status {status}"
        ));
        assert_eq!(
            classify(&gateway(503, 30.0), Some(&c)),
            is(origin, class),
            "{status}"
        );
    }
}

#[test]
fn internal_error_at_dispatch_is_proxy() {
    let c = ProxyError::Internal("bug".into());
    assert_eq!(
        classify(&gateway(500, 1.0), Some(&c)),
        is(Origin::Proxy, "internal")
    );
}

// ── Gateway-built responses with no recorded cause ──────────────────

#[test]
fn a_forwarded_read_that_never_answered_is_upstream() {
    // multistore-cf-workers' error when the forwarded fetch fails outright.
    let c = ProxyError::BackendError("fetch failed: Network connection lost.".into());
    assert_eq!(
        classify(&gateway(503, 20_000.0), Some(&c)),
        is(Origin::Upstream, "upstream_no_response")
    );
}

#[test]
fn a_failed_upload_does_not_blame_the_store() {
    let put = Signals {
        upload: true,
        ..gateway(503, 900.0)
    };
    // The body stream or the store's connection broke: the text can't say which.
    let lost = ProxyError::BackendError("fetch failed: Network connection lost.".into());
    assert_eq!(
        classify(&put, Some(&lost)),
        is(Origin::Upstream, "upload_interrupted")
    );
    assert_eq!(user_message("upload_interrupted"), None);
    // The Workers runtime refusing the I/O is the proxy's bug.
    let io = ProxyError::BackendError(
        "fetch failed: Error: Cannot perform I/O on behalf of a different request.".into(),
    );
    assert_eq!(classify(&put, Some(&io)), is(Origin::Proxy, "internal"));
}

#[test]
fn gateway_503_with_no_cause_is_a_backend_read_that_never_answered() {
    assert_eq!(
        classify(&gateway(503, 20_000.0), None),
        is(Origin::Upstream, "upstream_no_response")
    );
}

#[test]
fn gateway_500_with_no_cause_is_proxy_internal() {
    assert_eq!(
        classify(&gateway(500, 1.0), None),
        is(Origin::Proxy, "internal")
    );
    assert_eq!(
        classify(&gateway(501, 1.0), None),
        is(Origin::Proxy, "not_implemented")
    );
}

#[test]
fn a_source_api_failure_wins_over_response_signals() {
    let c = ProxyError::Internal("api fetch failed".into());
    let s = Signals {
        amz_request_id: "X",
        source_api_failed: true,
        ..relayed(503)
    };
    assert_eq!(classify(&s, Some(&c)).class, "source_api_error");
}

// ── Response details ────────────────────────────────────────────────

#[test]
fn retry_after_only_on_a_transient_upstream_503() {
    assert!(!is(Origin::Upstream, "r2_auth").retry_after(503));
    assert!(!is(Origin::Upstream, "backend_error").retry_after(503));
    assert!(is(Origin::Upstream, "s3_slowdown").retry_after(503));
    assert!(!is(Origin::Upstream, "s3_error").retry_after(500));
    assert!(!is(Origin::Proxy, "internal").retry_after(503));
    assert!(!is(Origin::Cloudflare, "cf_52x").retry_after(520));
}

#[test]
fn transient_upstream_classes_get_a_message_naming_upstream() {
    for class in [
        "s3_slowdown",
        "s3_unavailable",
        "azure_throttled",
        "upstream_no_response",
        "azure_list_cutoff",
        "sts_timeout",
        "sts_throttled",
        "sts_unavailable",
    ] {
        let m = user_message(class).unwrap_or_else(|| panic!("{class} has a message"));
        assert!(
            m.contains("Upstream storage") || m.contains("upstream storage"),
            "{m}"
        );
    }
    assert_eq!(
        user_message("s3_slowdown"),
        Some("Upstream storage is throttling requests for this dataset; retry with backoff.")
    );
    // Proxy and Cloudflare failures, refusals, and upstream errors retrying
    // won't fix keep the message they have.
    for class in [
        "internal",
        "source_api_error",
        "cf_52x",
        "sts_refused",
        "r2_auth",
        "s3_error",
        "azure_error",
        "upstream_error",
        "backend_error",
    ] {
        assert_eq!(user_message(class), None, "{class}");
    }
}

#[test]
fn xml_tag_reads_the_first_element() {
    assert_eq!(xml_tag(SLOWDOWN, "Code"), Some("SlowDown"));
    assert_eq!(xml_tag(SLOWDOWN, "RequestId"), Some("PYXJWZW9DDWRF00D"));
    assert_eq!(xml_tag(SLOWDOWN, "BucketName"), None);
    assert_eq!(xml_tag("error code: 520", "Code"), None);
}
