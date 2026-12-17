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
import threading
import time
import zlib
from http.server import BaseHTTPRequestHandler, HTTPServer, ThreadingHTTPServer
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

# ── Hang probe ─────────────────────────────────────────────────────
# A product whose connection points at a fake S3 on HANG_PORT that never
# answers the first read of each object, the way S3 subrequests hung in #294.
# The proxy must give up on it within BACKEND_TTFB_TIMEOUT_MS and read again.
# Objects named slowdown-* instead answer the first read with S3's 503
# SlowDown (#311), and slowdown-always-* answer every read with it; the proxy
# must read a 503 once more after a short delay, and never a third time.
# Objects named ok-* always answer, so tests can earn retry budget.
# See test_read_retry.py.
HANG_PRODUCT = "hang-probe"
HANG_CONNECTION = "ci-hang-probe"
HANG_PORT = 9001
HANG_PRODUCT_JSON = _fixture("product_hang_probe")
HANG_CONNECTION_JSON = _fixture("data_connection_hang_probe")
# Longer than any bound the proxy would use, so a hung read is only ever
# answered by the proxy giving up on it.
HANG_SECONDS = 60
HANG_OBJECT = bytes(range(256)) * 16
SLOWDOWN_PREFIX = "slowdown-"
SLOWDOWN_ALWAYS_PREFIX = "slowdown-always-"
OK_PREFIX = "ok-"
SLOWDOWN_BODY = (
    b'<?xml version="1.0" encoding="UTF-8"?>\n<Error><Code>SlowDown</Code>'
    b"<Message>Please reduce your request rate.</Message>"
    b"<RequestId>STUBSLOWDOWN0001</RequestId></Error>"
)
# Reads per (method, object key), for the tests to count retries.
HANG_READS = {}
_hang_lock = threading.Lock()

ROUTES = {
    f"/api/v1/products/{ACCOUNT}": {"items": [PRODUCT_JSON], "next_cursor": None},
    f"/api/v1/products/{ACCOUNT}/{PRODUCT}": PRODUCT_JSON,
    # No `authentication` field -> BackendAuth::Unsigned -> unsigned reads.
    f"/api/v1/data-connections/{CONNECTION}": _fixture("data_connection"),
    # Write probe (see above).
    f"/api/v1/products/{WRITE_ACCOUNT}/{WRITE_PRODUCT}": WRITE_PRODUCT_JSON,
    f"/api/v1/products/{WRITE_ACCOUNT}/{WRITE_PRODUCT}/permissions": ["read", "write"],
    f"/api/v1/data-connections/{WRITE_CONNECTION}": WRITE_CONNECTION_JSON,
    # Hang probe (see above).
    f"/api/v1/products/{WRITE_ACCOUNT}/{HANG_PRODUCT}": HANG_PRODUCT_JSON,
    f"/api/v1/data-connections/{HANG_CONNECTION}": HANG_CONNECTION_JSON,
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
assert HANG_PRODUCT_JSON["product_id"] == HANG_PRODUCT
assert HANG_CONNECTION in HANG_PRODUCT_JSON["metadata"]["mirrors"]
assert HANG_CONNECTION_JSON["details"]["endpoint"] == f"http://localhost:{HANG_PORT}"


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

    def do_GET(self):
        path = self.path.split("?")[0]
        # Test-only: how many times each key's standing was asked for.
        if path == "/_stub/key-exchange-counts":
            return self._send(200, json.dumps(KEY_EXCHANGE_COUNTS).encode())
        # Test-only: how many times each account's trust was asked for.
        if path == "/_stub/trust-exchange-counts":
            return self._send(200, json.dumps(TRUST_EXCHANGE_COUNTS).encode())
        # Test-only: the subject each product was last looked up as.
        if path == "/_stub/product-lookup-subjects":
            return self._send(200, json.dumps(PRODUCT_LOOKUP_SUBJECTS).encode())
        # Test-only: reads of each hang-probe object, by method.
        if path == "/_stub/hang-reads":
            with _hang_lock:
                counts = {f"{m} {k}": n for (m, k), n in HANG_READS.items()}
            return self._send(200, json.dumps(counts).encode())
        # Test-only: the traceparent each product was last looked up with.
        if path == "/_stub/product-lookup-traceparents":
            return self._send(200, json.dumps(PRODUCT_LOOKUP_TRACEPARENTS).encode())
        if path.startswith("/api/v1/products/"):
            PRODUCT_LOOKUP_TRACEPARENTS[path] = self.headers.get("traceparent")
        if path.startswith("/api/v1/products/") and self.headers.get("Authorization"):
            PRODUCT_LOOKUP_SUBJECTS[path] = _bearer_subject(self.headers["Authorization"])
        if path == f"/api/v1/products/{WRITE_ACCOUNT}/{ERR_500_PRODUCT}":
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


class HangingS3(BaseHTTPRequestHandler):
    """Path-style S3 for the hang probe: the first GET or HEAD of each object
    never answers, or answers 503 SlowDown for slowdown-* objects; later ones,
    and every read of ok-* objects, serve HANG_OBJECT, honouring a single
    Range."""

    def do_GET(self):
        self._read(send_body=True)

    def do_HEAD(self):
        self._read(send_body=False)

    def _read(self, send_body):
        key = urlsplit(self.path).path
        with _hang_lock:
            n = HANG_READS.get((self.command, key), 0) + 1
            HANG_READS[(self.command, key)] = n
        name = key.rsplit("/", 1)[-1]
        if name.startswith(SLOWDOWN_ALWAYS_PREFIX) or (n == 1 and name.startswith(SLOWDOWN_PREFIX)):
            return self._slowdown(send_body)
        if n == 1 and not name.startswith(OK_PREFIX):
            time.sleep(HANG_SECONDS)
            return
        body, status = HANG_OBJECT, 200
        match = re.fullmatch(r"bytes=(\d+)-(\d+)", self.headers.get("Range", ""))
        if match:
            start, end = int(match.group(1)), int(match.group(2))
            body, status = HANG_OBJECT[start : end + 1], 206
        self.send_response(status)
        self.send_header("content-type", "application/octet-stream")
        self.send_header("content-length", str(len(body)))
        self.send_header("etag", '"hang-probe"')
        if status == 206:
            self.send_header("content-range", f"bytes {start}-{end}/{len(HANG_OBJECT)}")
        self.end_headers()
        if send_body:
            self.wfile.write(body)

    def _slowdown(self, send_body):
        self.send_response(503)
        self.send_header("content-type", "application/xml")
        self.send_header("content-length", str(len(SLOWDOWN_BODY)))
        self.send_header("x-amz-request-id", "STUBSLOWDOWN0001")
        self.end_headers()
        if send_body:
            self.wfile.write(SLOWDOWN_BODY)

    def handle(self):
        # The proxy hangs up on a hung read; nothing to report.
        try:
            super().handle()
        except (BrokenPipeError, ConnectionResetError):
            pass

    def log_message(self, *args):
        pass


if __name__ == "__main__":
    print(f"source api stub listening on :{PORT}", flush=True)
    s3 = ThreadingHTTPServer(("127.0.0.1", HANG_PORT), HangingS3)
    s3.daemon_threads = True
    threading.Thread(target=s3.serve_forever, daemon=True).start()
    HTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
