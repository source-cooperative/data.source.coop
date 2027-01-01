"""A read whose product is already known asks the Source API nothing.

The product is restricted and the caller signs in with an API key, so the
anonymous view of the product is a 404, which is never cached: a lookup of it
on the request path would cost a Source API round trip on every read.
"""

import boto3
import requests
from botocore.config import Config
from botocore.exceptions import ClientError

from stub_api import LIVE_KEY, RESTRICTED_PRODUCT, WRITE_ACCOUNT
from test_api_keys import PROXY_URL, STUB_URL, exchange, sts_fields

PATH = f"/api/v1/products/{WRITE_ACCOUNT}/{RESTRICTED_PRODUCT}"


def lookups():
    return requests.get(f"{STUB_URL}/_stub/product-lookup-counts").json().get(PATH, 0)


def read(s3):
    """The read's Cache-Control, whatever the backend answered."""
    try:
        resp = s3.head_object(Bucket=WRITE_ACCOUNT, Key=f"{RESTRICTED_PRODUCT}/countries.parquet")
    except ClientError as e:
        resp = e.response
    return resp["ResponseMetadata"]["HTTPHeaders"]["cache-control"]


def test_repeat_reads_of_a_restricted_product_make_no_lookups():
    fields = sts_fields(exchange(LIVE_KEY))
    s3 = boto3.client(
        "s3",
        endpoint_url=PROXY_URL,
        aws_access_key_id=fields["AccessKeyId"],
        aws_secret_access_key=fields["SecretAccessKey"],
        aws_session_token=fields["SessionToken"],
        region_name="us-east-1",
        config=Config(s3={"addressing_style": "path"}, retries={"max_attempts": 0}),
    )
    read(s3)
    before = lookups()
    assert before > 0
    for _ in range(3):
        assert "private" in read(s3)
    assert lookups() == before
