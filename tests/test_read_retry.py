"""A backend read that hangs is given up on and sent once more (#294).

The hang-probe product's connection points at the stub's fake S3
(tests/stub_api.py), which never answers the first GET or HEAD of an object.
The proxy must stop waiting after BACKEND_TTFB_TIMEOUT_MS (10 s unless set)
and answer from a second read, instead of stalling until Cloudflare mints a
52x. Each test reads its own object, so its first read is the one that hangs.
"""

import os
import time

import requests

PROXY_URL = os.environ.get("PROXY_URL", "http://localhost:8787")
STUB_URL = "http://localhost:9000"
BASE = f"{PROXY_URL}/ci-tests/hang-probe"
OBJECT = bytes(range(256)) * 16  # HANG_OBJECT in tests/stub_api.py

# The default bound, plus headroom for the second read on a cold CI runner.
# Well under the stub's 60 s hang, so passing means the proxy gave up.
LIMIT_SECONDS = 10 + 15


def reads(method, key):
    counts = requests.get(f"{STUB_URL}/_stub/hang-reads").json()
    return counts.get(f"{method} /hang-probe/ci-tests/hang-probe/{key}", 0)


def test_hung_range_read_is_retried_and_streams_the_range():
    started = time.monotonic()
    resp = requests.get(f"{BASE}/range.bin", headers={"Range": "bytes=100-1123"}, timeout=60)
    elapsed = time.monotonic() - started
    assert resp.status_code == 206
    assert resp.content == OBJECT[100:1124]
    assert resp.headers["content-range"] == f"bytes 100-1123/{len(OBJECT)}"
    assert elapsed < LIMIT_SECONDS
    assert reads("GET", "range.bin") == 2


def test_hung_head_is_retried():
    started = time.monotonic()
    resp = requests.head(f"{BASE}/head.bin", timeout=60)
    elapsed = time.monotonic() - started
    assert resp.status_code == 200
    assert int(resp.headers["content-length"]) == len(OBJECT)
    assert elapsed < LIMIT_SECONDS
    assert reads("HEAD", "head.bin") == 2


def test_a_prompt_read_is_sent_once():
    # The first read of an object hangs, so warm this one through the proxy:
    # its retry is the stub's second read, and the next proxy read its third.
    requests.get(f"{BASE}/prompt.bin", timeout=60)
    resp = requests.get(f"{BASE}/prompt.bin", timeout=60)
    assert resp.status_code == 200
    assert resp.content == OBJECT
    assert reads("GET", "prompt.bin") == 3
