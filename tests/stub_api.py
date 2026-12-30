"""Static Source API stub for the CI integration tests.

The integration tests used to resolve products against the live prod API
(https://source.coop). That broke without any code change when the live
``aws-opendata-us-west-2`` data connection gained an ``s3_web_identity_role``:
the proxy then tries AWS STS federation, which CI's throwaway OIDC key can
never sign, and every object read 502s.

This stub serves the three control-plane endpoints the proxy fetches, with the
connection left *unsigned* so reads go to the (genuinely public) backing bucket
without credentials. The data plane still exercises the real bucket; only the
control plane is pinned.

Response bodies live in tests/fixtures/*.json, shared with tests/fixtures.rs,
which deserializes each one through the proxy's real serde structs
(src/source_api/types.rs) — so "the stub serves what the proxy parses" is a
compiled fact, not a comment. Fixtures carry just the fields the proxy
deserializes; serde ignores the rest anyway.

CI starts this before `wrangler dev` and points the worker at it via
SOURCE_API_URL in .dev.vars.
"""

import base64
import hashlib
import json
import os
import re
import time
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlsplit

PORT = 9000

_FIXTURES = Path(__file__).parent / "fixtures"


def _fixture(name):
    return json.loads((_FIXTURES / f"{name}.json").read_text())


# Must match the constants in test_integration.py and the real layout of the
# public bucket, since object reads hit it for real.
ACCOUNT = "cholmes"
PRODUCT = "admin-boundaries"
CONNECTION = "aws-opendata-us-west-2"

PRODUCT_JSON = _fixture("product")

# ── Write probe ────────────────────────────────────────────────────
# A synthetic product on a federated (s3_web_identity_role) connection, used by
# test_writes.py for the proxy-side write path (anonymous denial, /.sts + SigV4
# identity). The bucket/role are deliberately unresolvable: CI's worker signs
# with a throwaway key, so AWS federation can never succeed here — the
# placeholder connection instead pins that federation failures stay fail-closed
# (see test_control_plane.py). Real federated e2e lives in test_federation.py
# against deployed environments. The stub does no per-subject authz: the
# permissions endpoint grants write to every authenticated subject.
WRITE_ACCOUNT = "ci-tests"
WRITE_PRODUCT = "write-probe"
WRITE_CONNECTION = "ci-write-probe"

WRITE_PRODUCT_JSON = _fixture("product_write_probe")

WRITE_CONNECTION_JSON = _fixture("data_connection_write_probe")
# Activation plumbing: the same CI_WRITE_PROBE_* variables that un-skip
# test_multipart_roundtrip_hive_partition replace the fixture placeholders
# here, so the test gate and the served connection can't drift apart.
_details = WRITE_CONNECTION_JSON["details"]
_details["bucket"] = os.environ.get("CI_WRITE_PROBE_BUCKET", _details["bucket"])
_details["region"] = os.environ.get("CI_WRITE_PROBE_REGION", _details["region"])
WRITE_CONNECTION_JSON["authentication"]["role_arn"] = os.environ.get(
    "CI_WRITE_PROBE_ROLE_ARN", WRITE_CONNECTION_JSON["authentication"]["role_arn"]
)

# ── Failure probes ─────────────────────────────────────────────────
# Synthetic products that make the control plane misbehave on purpose, so the
# proxy's fail-closed error mapping is exercised in CI (the original incident
# was an untested control-plane failure path). See test_control_plane.py.
ERR_500_PRODUCT = "err-500"
ERR_BAD_JSON_PRODUCT = "err-bad-json"

# A restricted product: the real API hides products a caller isn't entitled
# to (404, so existence doesn't leak). The stub's version of "entitled" is
# simply presenting an Authorization header — the proxy only sends one when
# it recovered an authenticated subject. Its mirror points at the same public
# bucket data as the read product, so an authorized read serves real bytes.
RESTRICTED_PRODUCT = "restricted-probe"
RESTRICTED_PRODUCT_JSON = _fixture("product_restricted")

ROUTES = {
    f"/api/v1/products/{ACCOUNT}": {"items": [PRODUCT_JSON], "next_cursor": None},
    f"/api/v1/products/{ACCOUNT}/{PRODUCT}": PRODUCT_JSON,
    # No `authentication` field -> BackendAuth::Unsigned -> unsigned reads.
    f"/api/v1/data-connections/{CONNECTION}": _fixture("data_connection"),
    # Write probe (see above).
    f"/api/v1/products/{WRITE_ACCOUNT}/{WRITE_PRODUCT}": WRITE_PRODUCT_JSON,
    f"/api/v1/products/{WRITE_ACCOUNT}/{WRITE_PRODUCT}/permissions": ["read", "write"],
    f"/api/v1/data-connections/{WRITE_CONNECTION}": WRITE_CONNECTION_JSON,
}

# The write account's listing spans two pages, so the proxy has to follow
# next_cursor to list both products. The cursor holds the characters a real
# (base64) one does, which reach here intact only if the proxy encodes them:
# an unencoded "+" arrives as a space.
SECOND_PAGE_PRODUCT = "second-page"
SECOND_PAGE_CURSOR = "eyJw+/Ig=="
PRODUCT_LIST_PAGES = {
    None: {"items": [WRITE_PRODUCT_JSON], "next_cursor": SECOND_PAGE_CURSOR},
    SECOND_PAGE_CURSOR: {
        "items": [{**WRITE_PRODUCT_JSON, "product_id": SECOND_PAGE_PRODUCT}],
        "next_cursor": None,
    },
}

# ── S3 error probe ─────────────────────────────────────────────────
# A product whose connection points back at this stub as its S3 endpoint.
# Every read of an object under it answers S3's 503 SlowDown, with an
# x-amz-request-id and a <BucketName> naming the backing bucket. The proxy
# must keep the status and <Code>, say where the error came from, and never
# relay the backing bucket's name. See test_error_origin.py.
S3_ERROR_PRODUCT = "s3-error-probe"
S3_ERROR_CONNECTION = "ci-s3-error-probe"
S3_ERROR_PRODUCT_JSON = _fixture("product_s3_error_probe")
S3_ERROR_CONNECTION_JSON = _fixture("data_connection_s3_error_probe")
S3_ERROR_BUCKET = S3_ERROR_CONNECTION_JSON["details"]["bucket"]
S3_ERROR_REQUEST_ID = "STUBERRORPROBE01"
S3_ERROR_BODY = (
    '<?xml version="1.0" encoding="UTF-8"?>\n<Error><Code>SlowDown</Code>'
    "<Message>Please reduce your request rate.</Message>"
    f"<BucketName>{S3_ERROR_BUCKET}</BucketName>"
    f"<RequestId>{S3_ERROR_REQUEST_ID}</RequestId><HostId>stub-host-id=</HostId></Error>"
).encode()
# Keys that answer something else: (status, content type, extra headers, body).
S3_ERROR_REPLIES = {
    "backoff.bin": (503, "application/xml", {"retry-after": "60"}, S3_ERROR_BODY),
    "nginx.bin": (503, "text/html", {}, b"<html><center>nginx</center></html>"),
    "cloudflare.bin": (502, "text/plain", {}, b"error code: 1016"),
}
# A key whose error body stops partway through, on an open connection.
S3_STALL_KEY = "stall.bin"
S3_STALL_SECONDS = 15
# An account whose product list fails with a 500.
ERR_500_ACCOUNT = "err-500-account"
ROUTES.update(
    {
        f"/api/v1/products/{WRITE_ACCOUNT}/{S3_ERROR_PRODUCT}": S3_ERROR_PRODUCT_JSON,
        f"/api/v1/data-connections/{S3_ERROR_CONNECTION}": S3_ERROR_CONNECTION_JSON,
    }
)
assert S3_ERROR_PRODUCT_JSON["product_id"] == S3_ERROR_PRODUCT
assert S3_ERROR_CONNECTION in S3_ERROR_PRODUCT_JSON["metadata"]["mirrors"]
assert S3_ERROR_CONNECTION_JSON["details"]["endpoint"] == f"http://localhost:{PORT}"

# Import-time drift guards: routes are keyed on the constants above, bodies
# carry fixture literals. A mismatch must crash the stub at startup (CI's
# readiness curl then fails loudly) instead of surfacing as a mystery
# NoSuchBucket mid-suite.
assert PRODUCT_JSON["product_id"] == PRODUCT
assert CONNECTION in PRODUCT_JSON["metadata"]["mirrors"]
assert WRITE_PRODUCT_JSON["product_id"] == WRITE_PRODUCT
assert WRITE_CONNECTION in WRITE_PRODUCT_JSON["metadata"]["mirrors"]
assert RESTRICTED_PRODUCT_JSON["product_id"] == RESTRICTED_PRODUCT
assert ROUTES[f"/api/v1/data-connections/{CONNECTION}"]["data_connection_id"] == CONNECTION
assert (
    ROUTES[f"/api/v1/data-connections/{WRITE_CONNECTION}"]["data_connection_id"]
    == WRITE_CONNECTION
)


# ── API keys ───────────────────────────────────────────────────────
# Opaque keys the proxy resolves by SHA-256 at POST
# /api/v1/service-account-keys/exchanges (ADR-013), as itself. The stub keys
# its answers on the hash of each constant, so test_api_keys.py presents the
# key and never the hash — exactly what the proxy is meant to send. A counter
# per hash lets the tests prove the proxy's 60s standing cache is doing its
# job: the second exchange of a key must not reach here.
BASE62 = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"


def _key(char):
    """A well-formed key: 30 of `char`, then their CRC-32 in six base62 digits."""
    body, n, checksum = char * 30, zlib.crc32((char * 30).encode()), ""
    for _ in range(6):
        n, digit = divmod(n, 62)
        checksum = BASE62[digit] + checksum
    return "sck_" + body + checksum


LIVE_KEY = _key("L")
REVOKED_KEY = _key("R")
UNKNOWN_KEY = _key("U")
ERR_500_KEY = _key("E")
KEY_ACCOUNT = "ci-tests--nightly-sync"


def _hash(key):
    return hashlib.sha256(key.encode()).hexdigest()


KEY_STANDINGS = {
    _hash(LIVE_KEY): (200, {"account_id": KEY_ACCOUNT, "key_id": "k-live", "active": True}),
    _hash(REVOKED_KEY): (200, {"active": False}),
    _hash(ERR_500_KEY): (500, {}),
}
KEY_EXCHANGE_COUNTS = {}


# ── Account trusts ─────────────────────────────────────────────────
# Whether an account trusts a platform token's issuer and subject, at POST
# /api/v1/accounts/{account}/trusts/exchanges (ADR-014). The proxy asks as the
# account itself. Only TRUST_ACCOUNT trusts anyone, and only the exact subject
# of the token CI minted for this run (CI_TRUSTED_SUBJECT, set by ci.yml), as
# source.coop matches a trust exactly. SAYS_NO_ACCOUNT answers no with a 200,
# which the real route never does, so the proxy's read of the body is pinned.
# A counter per account lets test_platform_trust.py prove the proxy caches.
TRUST_ACCOUNT = "ci-tests--github-ci"
SAYS_NO_ACCOUNT = "ci-tests--says-no-with-200"
TRUSTED_ISSUER = "https://token.actions.githubusercontent.com"
TRUSTED_SUBJECT = os.environ.get("CI_TRUSTED_SUBJECT")
TRUST_EXCHANGE_COUNTS = {}

# Who the proxy said it was asking as, per product path, so a test can check
# which principal a session carries: see test_platform_trust.py.
PRODUCT_LOOKUP_SUBJECTS = {}
PRODUCT_LOOKUP_TRACEPARENTS = {}


def _bearer_subject(authorization):
    """The `sub` of the proxy's assertion, unverified: the stub has no key."""
    try:
        payload = authorization.removeprefix("Bearer ").split(".")[1]
        return json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))["sub"]
    except (IndexError, ValueError, KeyError):
        return None


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        path = self.path.split("?")[0]
        trust = re.fullmatch(r"/api/v1/accounts/([^/]+)/trusts/exchanges", path)
        if trust:
            return self._trust_exchange(unquote(trust.group(1)))
        if path != "/api/v1/service-account-keys/exchanges":
            return self._send(404, b"{}")
        # The proxy authenticates as itself; the stub cannot verify the
        # signature, but a missing header would mean the proxy sent nothing.
        if not self.headers.get("Authorization", "").startswith("Bearer "):
            return self._send(401, b"{}")
        length = int(self.headers.get("content-length") or 0)
        try:
            key_hash = json.loads(self.rfile.read(length))["key_hash"]
        except (ValueError, KeyError, TypeError):
            return self._send(400, b"{}")
        KEY_EXCHANGE_COUNTS[key_hash] = KEY_EXCHANGE_COUNTS.get(key_hash, 0) + 1
        status, body = KEY_STANDINGS.get(key_hash, (200, {"active": False}))
        self._send(status, json.dumps(body).encode())

    def _trust_exchange(self, account):
        # Anyone but the account itself is refused, as the real route does.
        if _bearer_subject(self.headers.get("Authorization", "")) != account:
            return self._send(401, b'{"error": "Unauthorized"}')
        length = int(self.headers.get("content-length") or 0)
        try:
            body = json.loads(self.rfile.read(length))
            issuer, subject = body["issuer"], body["subject"]
        except (ValueError, KeyError, TypeError):
            return self._send(400, b"{}")
        TRUST_EXCHANGE_COUNTS[account] = TRUST_EXCHANGE_COUNTS.get(account, 0) + 1
        if account == SAYS_NO_ACCOUNT:
            return self._send(200, b'{"trusted": false}')
        trusted = (
            account == TRUST_ACCOUNT
            and issuer == TRUSTED_ISSUER
            and subject == TRUSTED_SUBJECT
        )
        self._send(200 if trusted else 403, json.dumps({"trusted": trusted}).encode())

    def do_HEAD(self):
        if self.path.startswith(f"/{S3_ERROR_BUCKET}/"):
            return self._s3_slowdown(send_body=False)
        self._send(404, b"")

    def _s3_error(self, key, query):
        if key in S3_ERROR_REPLIES:
            status, content_type, headers, body = S3_ERROR_REPLIES[key]
            self.send_response(status)
            self.send_header("content-type", content_type)
            self.send_header("content-length", str(len(body)))
            for name, value in headers.items():
                self.send_header(name, value)
            self.end_headers()
            return self.wfile.write(body)
        if key == S3_STALL_KEY:
            self.send_response(503)
            self.send_header("content-type", "application/xml")
            self.send_header("content-length", str(len(S3_ERROR_BODY)))
            self.end_headers()
            self.wfile.write(S3_ERROR_BODY[:40])
            self.wfile.flush()
            return time.sleep(S3_STALL_SECONDS)
        # A listing of a `503/` prefix fails for good, with a 400.
        if parse_qs(query).get("prefix", [""])[0].endswith("503/"):
            return self._send(400, b"<Error><Code>InvalidRequest</Code></Error>")
        return self._s3_slowdown(send_body=True)

    def _s3_slowdown(self, send_body):
        self.send_response(503)
        self.send_header("content-type", "application/xml")
        self.send_header("content-length", str(len(S3_ERROR_BODY)))
        self.send_header("x-amz-request-id", S3_ERROR_REQUEST_ID)
        self.send_header("x-amz-id-2", "stub-host-id=")
        self.end_headers()
        if send_body:
            self.wfile.write(S3_ERROR_BODY)

    def do_GET(self):
        path = self.path.split("?")[0]
        # The S3 error probe's fake S3 (see above).
        if f"{path}/".startswith(f"/{S3_ERROR_BUCKET}/"):
            # The name alone: the mirror's prefix comes before it.
            return self._s3_error(path.rsplit("/", 1)[-1], urlsplit(self.path).query)
        # Test-only: how many times each key's standing was asked for.
        if path == "/_stub/key-exchange-counts":
            return self._send(200, json.dumps(KEY_EXCHANGE_COUNTS).encode())
        # Test-only: how many times each account's trust was asked for.
        if path == "/_stub/trust-exchange-counts":
            return self._send(200, json.dumps(TRUST_EXCHANGE_COUNTS).encode())
        # Test-only: the subject each product was last looked up as.
        if path == "/_stub/product-lookup-subjects":
            return self._send(200, json.dumps(PRODUCT_LOOKUP_SUBJECTS).encode())
        # Test-only: the traceparent each product was last looked up with.
        if path == "/_stub/product-lookup-traceparents":
            return self._send(200, json.dumps(PRODUCT_LOOKUP_TRACEPARENTS).encode())
        if path.startswith("/api/v1/products/"):
            PRODUCT_LOOKUP_TRACEPARENTS[path] = self.headers.get("traceparent")
        if path.startswith("/api/v1/products/") and self.headers.get("Authorization"):
            PRODUCT_LOOKUP_SUBJECTS[path] = _bearer_subject(self.headers["Authorization"])
        if path in (
            f"/api/v1/products/{WRITE_ACCOUNT}/{ERR_500_PRODUCT}",
            f"/api/v1/products/{ERR_500_ACCOUNT}",
        ):
            return self._send(500, b"{}")
        if path == f"/api/v1/products/{WRITE_ACCOUNT}/{ERR_BAD_JSON_PRODUCT}":
            return self._send(200, b"{this is not json")
        if path == f"/api/v1/products/{WRITE_ACCOUNT}/{RESTRICTED_PRODUCT}":
            if self.headers.get("Authorization"):
                return self._send(200, json.dumps(RESTRICTED_PRODUCT_JSON).encode())
            return self._send(404, b"{}")
        if path == f"/api/v1/products/{WRITE_ACCOUNT}":
            cursor = parse_qs(urlsplit(self.path).query).get("cursor", [None])[0]
            body = PRODUCT_LIST_PAGES.get(cursor)
        else:
            body = ROUTES.get(path)
        if body is None:
            return self._send(404, b"{}")
        self._send(200, json.dumps(body).encode())

    def _send(self, status, body):
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.end_headers()
        self.wfile.write(body)


if __name__ == "__main__":
    print(f"source api stub listening on :{PORT}", flush=True)
    ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
