"""Where a 5xx came from, as the reader sees it (see src/error_origin.rs).

The stub's S3 error probe answers every read with S3's 503 SlowDown. The proxy
must keep the status and the S3 <Code>, which SDK retry logic reads, and add:
the origin and class headers, Retry-After, the upstream request id, and a
<Message> that names upstream storage. It must not relay the backing bucket's
name. With the backend 503 retry (data.source.coop#328), the proxy reads the
object twice and still relays the 503, so these tests hold either way.
"""

import requests

from stub_api import (
    ERR_500_ACCOUNT,
    S3_ERROR_BUCKET,
    S3_ERROR_PRODUCT,
    S3_ERROR_REQUEST_ID,
    S3_STALL_KEY,
    S3_STALL_SECONDS,
    WRITE_ACCOUNT,
    ERR_500_PRODUCT,
)
from test_writes import PROXY_URL

BASE = f"{PROXY_URL}/{WRITE_ACCOUNT}/{S3_ERROR_PRODUCT}"
URL = f"{BASE}/slowdown.bin"


def _origin(resp):
    return resp.headers["x-source-error-origin"], resp.headers["x-source-error-class"]


def test_get_slowdown_keeps_status_and_code_and_names_upstream():
    resp = requests.get(URL, headers={"Range": "bytes=0-1023"})
    assert resp.status_code == 503
    assert "<Code>SlowDown</Code>" in resp.text
    assert (
        "<Message>Upstream storage is throttling requests for this dataset; "
        "retry with backoff.</Message>" in resp.text
    )
    assert f"<RequestId>{S3_ERROR_REQUEST_ID}</RequestId>" in resp.text
    assert resp.headers["x-source-error-origin"] == "upstream"
    assert resp.headers["x-source-error-class"] == "s3_slowdown"
    assert resp.headers["retry-after"] == "1"
    assert resp.headers["x-amz-request-id"] == S3_ERROR_REQUEST_ID


def test_get_slowdown_does_not_leak_the_backing_bucket():
    resp = requests.get(URL)
    assert resp.status_code == 503
    assert S3_ERROR_BUCKET not in resp.text
    assert "<BucketName>" not in resp.text and "<HostId>" not in resp.text
    assert all(S3_ERROR_BUCKET not in v for v in resp.headers.values())
    # The resource is the path the reader asked for.
    assert f"<Resource>/{WRITE_ACCOUNT}/{S3_ERROR_PRODUCT}/slowdown.bin</Resource>" in resp.text


def test_head_slowdown_has_no_body_to_read_the_code_from():
    resp = requests.head(URL)
    assert resp.status_code == 503
    assert resp.headers["x-source-error-origin"] == "upstream"
    assert resp.headers["x-source-error-class"] == "s3_503_unknown"
    assert resp.headers["retry-after"] == "1"
    assert resp.headers["x-amz-request-id"] == S3_ERROR_REQUEST_ID


def test_source_api_failure_is_named_as_the_proxy():
    resp = requests.get(f"{PROXY_URL}/{WRITE_ACCOUNT}/{ERR_500_PRODUCT}/any.txt")
    assert resp.status_code == 500
    assert "<Code>InternalError</Code>" in resp.text
    assert resp.headers["x-source-error-origin"] == "proxy"
    assert resp.headers["x-source-error-class"] == "source_api_error"
    assert "retry-after" not in resp.headers


def test_source_api_failure_in_an_account_listing_is_named():
    resp = requests.get(f"{PROXY_URL}/{ERR_500_ACCOUNT}?list-type=2")
    assert resp.status_code == 500
    assert _origin(resp) == ("proxy", "source_api_error")


def test_a_stores_own_retry_after_is_kept():
    resp = requests.get(f"{BASE}/backoff.bin")
    assert resp.status_code == 503
    assert resp.headers["retry-after"] == "60"


def test_a_stores_html_error_page_is_upstream_and_unchanged():
    resp = requests.get(f"{BASE}/nginx.bin")
    assert resp.status_code == 503
    assert _origin(resp) == ("upstream", "upstream_unavailable")
    assert resp.text == "<html><center>nginx</center></html>"


def test_a_cloudflare_error_page_is_cloudflare():
    resp = requests.get(f"{BASE}/cloudflare.bin")
    assert resp.status_code == 502
    assert _origin(resp) == ("cloudflare", "cf_other")
    assert resp.text == "error code: 1016"


def test_an_error_body_that_stalls_does_not_hold_up_the_response():
    resp = requests.get(f"{BASE}/{S3_STALL_KEY}", timeout=S3_STALL_SECONDS - 5)
    assert resp.status_code == 503
    assert _origin(resp) == ("upstream", "upstream_unavailable")
    assert "<Code>ServiceUnavailable</Code>" in resp.text


def test_a_listing_is_classified_by_the_stores_reply_not_the_prefix():
    resp = requests.get(f"{BASE}?list-type=2&prefix=a/")
    assert resp.status_code == 503
    assert _origin(resp) == ("upstream", "s3_slowdown")
    assert resp.headers["retry-after"] == "1"
    resp = requests.get(f"{BASE}?list-type=2&prefix=503/")
    assert resp.status_code == 503
    assert _origin(resp) == ("upstream", "backend_error")
    assert "retry-after" not in resp.headers


def test_success_has_no_error_headers():
    resp = requests.get(f"{PROXY_URL}/")
    assert resp.status_code == 200
    assert "x-source-error-origin" not in resp.headers
    assert "x-source-error-class" not in resp.headers
