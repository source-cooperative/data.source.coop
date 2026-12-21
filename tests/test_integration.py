"""Integration tests for the Source Cooperative Data Proxy.

Requires the worker to be running at the URL specified by PROXY_URL
(defaults to http://localhost:8787).
"""

import os

import requests

PROXY_URL = os.environ.get("PROXY_URL", "http://localhost:8787")

# Known public product for testing
ACCOUNT = "cholmes"
PRODUCT = "admin-boundaries"
OBJECT_KEY = "countries.parquet"


def test_index():
    resp = requests.get(f"{PROXY_URL}/")
    assert resp.status_code == 200
    assert "Source Cooperative Data Proxy" in resp.text


def test_index_head():
    # Uptime monitors probe the root with HEAD; it must answer like GET.
    resp = requests.head(f"{PROXY_URL}/")
    assert resp.status_code == 200
    assert resp.content == b""


def test_anonymous_write_denied():
    # Writes route through the gateway and are authorized there. An
    # unauthenticated write to a real product is denied at the gate (403),
    # before any backend call.
    resp = requests.put(f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}")
    assert resp.status_code == 403


def test_options_cors():
    resp = requests.options(f"{PROXY_URL}/", headers={"Origin": "https://example.com"})
    assert resp.status_code == 204
    assert resp.headers["access-control-allow-origin"] == "*"
    assert "GET" in resp.headers["access-control-allow-methods"]
    assert "HEAD" in resp.headers["access-control-allow-methods"]
    assert resp.headers["access-control-max-age"] == "7200"


def test_product_listing():
    resp = requests.get(f"{PROXY_URL}/{ACCOUNT}?list-type=2&delimiter=/")
    assert resp.status_code == 200
    assert "CommonPrefixes" in resp.text
    assert f"{PRODUCT}/" in resp.text


def test_product_listing_follows_every_page():
    # The stub serves ci-tests' products over two pages (stub_api.py).
    resp = requests.get(f"{PROXY_URL}/ci-tests?list-type=2&delimiter=/")
    assert resp.status_code == 200
    assert "write-probe/" in resp.text
    assert "second-page/" in resp.text


def test_file_listing():
    resp = requests.get(
        f"{PROXY_URL}/{ACCOUNT}?list-type=2&prefix={PRODUCT}/&max-keys=5"
    )
    assert resp.status_code == 200
    assert OBJECT_KEY in resp.text


def test_head_object():
    resp = requests.head(f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}")
    assert resp.status_code == 200
    assert "content-length" in resp.headers
    assert int(resp.headers["content-length"]) > 0
    assert "etag" in resp.headers
    assert "last-modified" in resp.headers
    assert resp.headers.get("accept-ranges") == "bytes"


def test_get_object_range():
    resp = requests.get(
        f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}",
        headers={"Range": "bytes=0-1023"},
    )
    assert resp.status_code in (200, 206)
    assert len(resp.content) == 1024


def test_head_object_range():
    resp = requests.head(
        f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}",
        headers={"Range": "bytes=0-1023"},
    )
    assert resp.status_code in (200, 206)
    content_length = int(resp.headers["content-length"])
    assert content_length == 1024


def test_get_object_range_middle():
    """Request a range in the middle of the file."""
    resp = requests.get(
        f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}",
        headers={"Range": "bytes=1000-1999"},
    )
    assert resp.status_code in (200, 206)
    assert len(resp.content) == 1000


def test_stored_content_encoding_passes_through():
    """An object stored brotli-compressed (`Content-Encoding: br`) reaches a
    client that accepts br as stored. On Cloudflare this relies on multistore
    sending `Accept-Encoding` to the backend; `wrangler dev` passes encoded
    bodies through either way, so deploy.yml re-checks it against production.
    """
    key = "source/metadata-catalog/catalog.jsonl"
    stored = requests.get(
        f"https://s3.us-west-2.amazonaws.com/us-west-2.opendata.source.coop/{key}",
        stream=True,
    ).raw.read(decode_content=False)
    resp = requests.get(
        f"{PROXY_URL}/{key}", headers={"Accept-Encoding": "br"}, stream=True
    )
    assert resp.status_code == 200
    assert resp.headers["content-encoding"] == "br"
    assert resp.raw.read(decode_content=False) == stored


def test_cors_on_get():
    resp = requests.get(f"{PROXY_URL}/")
    assert resp.headers["access-control-allow-origin"] == "*"
    assert resp.headers["access-control-expose-headers"] == "*"


def test_not_found():
    resp = requests.get(
        f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/nonexistent-file-abc123.txt"
    )
    assert resp.status_code == 404


# --- Regression tests for bugs fixed during multistore refactor ---


def test_trailing_slash_equivalence():
    """Trailing slash on account should not break list requests."""
    resp = requests.get(
        f"{PROXY_URL}/{ACCOUNT}/?list-type=2&prefix={PRODUCT}/&max-keys=5"
    )
    assert resp.status_code == 200
    assert "<?xml" in resp.text
    assert "ListBucketResult" in resp.text


def test_url_encoded_prefix():
    """URL-encoded %2F in prefix should produce same results as literal /."""
    encoded = requests.get(
        f"{PROXY_URL}/{ACCOUNT}?list-type=2&prefix={PRODUCT}%2F&max-keys=5"
    )
    unencoded = requests.get(
        f"{PROXY_URL}/{ACCOUNT}?list-type=2&prefix={PRODUCT}/&max-keys=5"
    )
    assert encoded.status_code == 200
    assert unencoded.status_code == 200
    # Both should return the same keys
    assert encoded.text == unencoded.text


def test_xml_name_rewriting():
    """<Name> in list response should be the account, not account--product."""
    resp = requests.get(
        f"{PROXY_URL}/{ACCOUNT}?list-type=2&prefix={PRODUCT}/&max-keys=5"
    )
    assert resp.status_code == 200
    assert f"<Name>{ACCOUNT}</Name>" in resp.text
    assert "--" not in resp.text.split("<Name>")[1].split("</Name>")[0]


def test_xml_prefix_rewriting():
    """<Prefix> should contain the original prefix, not the stripped one."""
    resp = requests.get(
        f"{PROXY_URL}/{ACCOUNT}?list-type=2&prefix={PRODUCT}/&max-keys=5"
    )
    assert resp.status_code == 200
    assert f"<Prefix>{PRODUCT}/</Prefix>" in resp.text


def test_key_prefixing():
    """<Key> values in list responses should start with {product}/."""
    resp = requests.get(
        f"{PROXY_URL}/{ACCOUNT}?list-type=2&prefix={PRODUCT}/&max-keys=5"
    )
    assert resp.status_code == 200
    # Extract all <Key> values
    import re

    keys = re.findall(r"<Key>(.*?)</Key>", resp.text)
    assert len(keys) > 0, "Expected at least one key in response"
    for key in keys:
        assert key.startswith(
            f"{PRODUCT}/"
        ), f"Key '{key}' should start with '{PRODUCT}/'"


def test_object_access_via_path():
    """HEAD /{account}/{product}/{key} should return 200."""
    resp = requests.head(f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}")
    assert resp.status_code == 200


# ── Cache-Control (issue #225) ──────────────────────────────────────


def cache_directives(resp):
    """The response's Cache-Control directives, lowercased. multistore appends
    `no-transform` to forwarded responses, so tests check membership rather
    than the exact string."""
    value = resp.headers.get("cache-control") or ""
    return {d.strip().lower() for d in value.split(",") if d.strip()}


def test_object_read_sends_cache_control():
    """A read of an object whose backend sets no Cache-Control gets the default.

    Without it the response carries Last-Modified but no freshness directive,
    and RFC 9111 4.2.2 lets a cache invent one from it -- which is how browsers
    served pre-publish STAC metadata as a plain 200.
    """
    resp = requests.get(f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}")
    assert resp.status_code == 200
    assert "no-cache" in cache_directives(resp)
    assert "private" not in cache_directives(resp)


def test_head_sends_cache_control():
    resp = requests.head(f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}")
    assert resp.status_code == 200
    assert "no-cache" in cache_directives(resp)


def test_ranged_read_sends_cache_control():
    """206s get it too: RFC 9111 4.2.2 heuristic freshness covers them.

    Accepts a 200 as well, like the other range tests above: a backend is
    always free to ignore Range and return the whole body, and either way the
    response is the one we care about the header on.
    """
    resp = requests.get(
        f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}",
        headers={"Range": "bytes=0-99"},
    )
    assert resp.status_code in (200, 206)
    assert "no-cache" in cache_directives(resp)


def test_not_found_sends_cache_control():
    """404 is heuristically cacheable too, so a missing object must not be
    cached as missing for a day after it is created."""
    resp = requests.get(f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/does-not-exist-{os.getpid()}")
    assert resp.status_code == 404
    assert "no-cache" in cache_directives(resp)


def test_listing_sends_cache_control():
    resp = requests.get(f"{PROXY_URL}/{ACCOUNT}?list-type=2&delimiter=/")
    assert resp.status_code == 200
    assert "no-cache" in cache_directives(resp)


def test_control_plane_sends_cache_control():
    """Discovery and JWKS are served by multistore-oidc-provider through
    ProxyResult.json, which sets only content-type -- the same header-less state
    as an object read. They need the default more than objects do: a JWKS cached
    past an OIDC_PROVIDER_KID_PREVIOUS rotation rejects freshly signed tokens.
    """
    for path in ("/.well-known/openid-configuration", "/.well-known/jwks.json"):
        resp = requests.get(f"{PROXY_URL}{path}")
        assert resp.status_code == 200, path
        assert "no-cache" in cache_directives(resp), path


def test_sts_is_never_stored():
    """/.sts answers with temporary credentials, and a GET with the parameters
    in the query string is a valid call, so it is no-store on every path --
    including the 501 when STS is not configured."""
    resp = requests.get(f"{PROXY_URL}/.sts")
    assert resp.headers.get("cache-control") == "no-store"


def test_revalidation_still_returns_304():
    """no-cache costs a conditional request, not a full transfer -- which only
    holds if revalidation works. And RFC 9111 4.3.4 merges a 304's headers into
    the stored response, so the proxy must not inject its default there: it
    would overwrite a publisher's own directive one revalidation after it was
    honoured."""
    resp = requests.get(f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}")
    assert resp.status_code == 200
    etag = resp.headers.get("etag")
    assert etag, "no ETag to revalidate against"

    revalidated = requests.get(
        f"{PROXY_URL}/{ACCOUNT}/{PRODUCT}/{OBJECT_KEY}",
        headers={"If-None-Match": etag},
    )
    assert revalidated.status_code == 304
    assert not revalidated.content
    # The fixture object sets no Cache-Control, so the 200's no-cache is ours;
    # the 304 must not carry it.
    assert "no-cache" not in cache_directives(revalidated)