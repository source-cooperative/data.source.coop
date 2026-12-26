"""Application context on the invocation's trace span, which Cloudflare shows
on the trace and on a Workers Issue.

Reads spans and logs back from the local observability store of `wrangler dev`.
Requires the worker at PROXY_URL and tests/stub_api.py, as in CI.
"""

import json
import time
import uuid
import xml.etree.ElementTree as ET
from concurrent.futures import ThreadPoolExecutor

import requests
from botocore.auth import SigV4Auth
from botocore.awsrequest import AWSRequest
from botocore.credentials import Credentials

from stub_api import (
    ACCOUNT,
    CONNECTION,
    ERR_500_PRODUCT,
    KEY_ACCOUNT,
    LIVE_KEY,
    PRODUCT,
    WRITE_ACCOUNT,
    WRITE_CONNECTION,
    WRITE_PRODUCT,
)

PROXY_URL = "http://localhost:8787"
QUERY_URL = f"{PROXY_URL}/cdn-cgi/local/explorer/api/local/observability/query"
CALLER = ("user.id", "session.id")


def _query(sql):
    resp = requests.post(QUERY_URL, json={"sql": sql})
    assert resp.status_code == 200, resp.text[:300]
    return resp.json()["result"]["rows"]


def _root_spans(trace_ids):
    """The root span attributes of each request, by the trace ID its response
    named. Spans are stored after the response is sent, so wait for them."""
    wanted = set(trace_ids)
    names = ", ".join(f"'{t}'" for t in wanted)
    sql = (
        "SELECT json(attributes) FROM spans WHERE parent_id IS NULL "
        f"AND json_extract(attributes, '$.\"source.trace_id\"') IN ({names})"
    )
    deadline = time.monotonic() + 10
    while True:
        spans = [json.loads(row[0]) for row in _query(sql)]
        found = {s["source.trace_id"]: s for s in spans}
        if found.keys() == wanted or time.monotonic() > deadline:
            assert found.keys() == wanted, f"no span for {wanted - found.keys()}"
            return found
        time.sleep(0.2)


def _span(resp):
    trace_id = resp.headers["x-source-trace-id"]
    return _root_spans([trace_id])[trace_id]


def _credentials():
    resp = requests.post(
        f"{PROXY_URL}/.sts",
        data={
            "Action": "AssumeRoleWithWebIdentity",
            "RoleArn": "arn:aws:iam::000000000000:role/_default",
            "WebIdentityToken": LIVE_KEY,
        },
    )
    assert resp.status_code == 200, resp.text[:300]
    fields = {el.tag.rpartition("}")[2]: el.text for el in ET.fromstring(resp.text).iter()}
    return Credentials(
        fields["AccessKeyId"], fields["SecretAccessKey"], fields["SessionToken"]
    )


def _signed_get(path, creds):
    req = AWSRequest(
        "GET", f"{PROXY_URL}{path}", headers={"x-amz-content-sha256": "UNSIGNED-PAYLOAD"}
    )
    SigV4Auth(creds, "s3", "us-east-1").add_auth(req)
    return requests.get(req.url, headers=dict(req.headers))


def test_an_anonymous_read_names_its_product_and_backend_but_no_caller():
    span = _span(requests.get(f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{uuid.uuid4().hex}"))
    assert span["account.id"] == ACCOUNT
    assert span["product.id"] == PRODUCT
    assert span["backend.connection_id"] == CONNECTION
    assert span["backend.type"] == "s3"
    assert not any(k in span for k in CALLER)


def test_a_listing_names_the_product_in_its_prefix():
    span = _span(requests.get(f"{PROXY_URL}/{ACCOUNT}?list-type=2&prefix={PRODUCT}/"))
    assert (span["account.id"], span["product.id"]) == (ACCOUNT, PRODUCT)


def test_a_request_that_fails_before_the_backend_still_names_its_product():
    resp = requests.get(f"{PROXY_URL}/{WRITE_ACCOUNT}/{ERR_500_PRODUCT}/key")
    assert resp.status_code >= 500
    span = _span(resp)
    assert (span["account.id"], span["product.id"]) == (WRITE_ACCOUNT, ERR_500_PRODUCT)
    assert "backend.connection_id" not in span


def test_a_special_endpoint_names_no_account():
    span = _span(requests.get(f"{PROXY_URL}/.well-known/openid-configuration"))
    assert "account.id" not in span


def test_a_signed_request_names_its_caller_on_the_span_and_the_5xx_line():
    creds = _credentials()
    # The probe's role can't be assumed with a test key, so the read is a 5xx.
    resp = _signed_get(f"/{WRITE_ACCOUNT}/{WRITE_PRODUCT}/key", creds)
    assert resp.status_code >= 500, resp.text[:300]
    span = _span(resp)
    assert span["user.id"] == KEY_ACCOUNT
    assert span["session.id"] == creds.access_key
    assert span["backend.connection_id"] == WRITE_CONNECTION

    trace_id = resp.headers["x-source-trace-id"]
    lines = json.dumps(_query("SELECT * FROM logs ORDER BY rowid DESC LIMIT 200"))
    line = next(m for m in lines.split("server error response") if trace_id in m)
    for value in (KEY_ACCOUNT, creds.access_key, WRITE_CONNECTION):
        assert value in line


def test_an_unverified_caller_is_not_recorded():
    creds = _credentials()
    forged = Credentials(creds.access_key, "not-the-secret", creds.token)
    resp = _signed_get(f"/{WRITE_ACCOUNT}/{WRITE_PRODUCT}/key", forged)
    assert resp.status_code == 403
    assert not any(k in _span(resp) for k in CALLER)


def test_concurrent_requests_keep_their_own_context():
    """Requests in one isolate share the executor that polls their futures, so
    a span looked up at the wrong time would be another request's."""
    creds = _credentials()

    def get(i):
        path = f"/{WRITE_ACCOUNT}/no-such-product-{uuid.uuid4().hex[:8]}/key"
        signed = i % 2 == 0
        resp = _signed_get(path, creds) if signed else requests.get(f"{PROXY_URL}{path}")
        return resp.headers["x-source-trace-id"], path, signed

    with ThreadPoolExecutor(16) as pool:
        sent = list(pool.map(get, range(64)))
    spans = _root_spans(t for t, _, _ in sent)
    for trace_id, path, signed in sent:
        span = spans[trace_id]
        assert span["url.path"] == path
        assert f"/{span['account.id']}/{span['product.id']}/key" == path
        assert span.get("user.id") == (KEY_ACCOUNT if signed else None)
