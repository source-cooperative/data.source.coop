"""SigV4 presigned URLs (query-string auth), issue #136.

A presigned URL carries its SigV4 material in the query string, so a browser
viewer can fetch it with no Authorization header. The proxy must verify it
like a header-signed request. Each test below would pass for the wrong reason
if the proxy fell back to treating the request as anonymous (as multistore
0.8.0 did): the restricted product is invisible to anonymous callers, and a
tampered or expired URL must be refused rather than served.

Credentials come from an API-key exchange against the stub, so these run in
CI without a GitHub OIDC token.
"""

import time
from urllib.parse import parse_qs, urlsplit

import pytest
import requests

from stub_api import LIVE_KEY, RESTRICTED_PRODUCT, WRITE_ACCOUNT
from test_api_keys import PROXY_URL, exchange, sts_fields
from test_integration import ACCOUNT, OBJECT_KEY, PRODUCT

RESTRICTED_KEY = f"{RESTRICTED_PRODUCT}/countries.parquet"


@pytest.fixture(scope="module")
def s3():
    import boto3
    from botocore.config import Config

    fields = sts_fields(exchange(LIVE_KEY))
    return boto3.client(
        "s3",
        endpoint_url=PROXY_URL,
        aws_access_key_id=fields["AccessKeyId"],
        aws_secret_access_key=fields["SecretAccessKey"],
        aws_session_token=fields["SessionToken"],
        region_name="us-east-1",
        # SigV4 explicitly: a SigV2 query (AWSAccessKeyId=…&Signature=…) would
        # be read as anonymous and the public-object tests would pass vacuously.
        config=Config(signature_version="s3v4", s3={"addressing_style": "path"}),
    )


def presign(s3, bucket, key, expires=300, method="get_object"):
    url = s3.generate_presigned_url(
        method, Params={"Bucket": bucket, "Key": key}, ExpiresIn=expires
    )
    assert parse_qs(urlsplit(url).query)["X-Amz-Algorithm"] == ["AWS4-HMAC-SHA256"]
    return url


def test_presigned_url_reads_a_restricted_product(s3):
    anonymous = requests.get(f"{PROXY_URL}/{WRITE_ACCOUNT}/{RESTRICTED_KEY}")
    assert anonymous.status_code == 404

    resp = requests.get(presign(s3, WRITE_ACCOUNT, RESTRICTED_KEY))
    assert resp.status_code == 200, resp.text[:300]
    assert len(resp.content) > 0
    assert "private" in resp.headers.get("cache-control", "")


def test_presigned_head_reads_a_restricted_product(s3):
    url = presign(s3, WRITE_ACCOUNT, RESTRICTED_KEY, method="head_object")
    resp = requests.head(url)
    assert resp.status_code == 200
    assert int(resp.headers["content-length"]) > 0


def test_presigned_url_serves_a_range(s3):
    """A viewer (COG, PMTiles) reads by range: Range is an unsigned header,
    as it is for any browser fetch of a presigned URL."""
    resp = requests.get(
        presign(s3, WRITE_ACCOUNT, RESTRICTED_KEY), headers={"Range": "bytes=0-1023"}
    )
    assert resp.status_code == 206
    assert resp.headers["content-range"].startswith("bytes 0-1023/")
    assert len(resp.content) == 1024


def test_a_tampered_presigned_url_is_refused(s3):
    url = presign(s3, ACCOUNT, f"{PRODUCT}/{OBJECT_KEY}")
    assert requests.get(url).status_code == 200
    resp = requests.get(url + "&tampered=1")
    assert resp.status_code == 403
    assert "<Code>SignatureDoesNotMatch</Code>" in resp.text


def test_a_presigned_url_signed_for_another_key_is_refused(s3):
    url = presign(s3, ACCOUNT, f"{PRODUCT}/{OBJECT_KEY}")
    swapped = url.replace(OBJECT_KEY, OBJECT_KEY + "x", 1)
    resp = requests.get(swapped)
    assert resp.status_code == 403
    assert "<Code>SignatureDoesNotMatch</Code>" in resp.text


def test_an_expired_presigned_url_is_refused(s3):
    url = presign(s3, ACCOUNT, f"{PRODUCT}/{OBJECT_KEY}", expires=1)
    # multistore allows 5s past X-Amz-Date + X-Amz-Expires for clock skew.
    time.sleep(8)
    resp = requests.get(url)
    assert resp.status_code == 403, resp.text[:300]
