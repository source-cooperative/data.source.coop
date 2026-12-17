"""A backend read that hangs (#294) or answers 503 (#311) is sent once more.

The hang-probe product's connection points at the stub's fake S3
(tests/stub_api.py), which never answers the first GET or HEAD of an object.
The proxy must stop waiting after BACKEND_TTFB_TIMEOUT_MS (10 s unless set)
and answer from a second read, instead of stalling until Cloudflare mints a
52x. Each test reads its own object, so its first read is the one that hangs.

Objects named slowdown-* answer their first read with S3's 503 SlowDown
instead, and slowdown-always-* answer every read with it. The proxy must read
a 503 once more after BACKEND_503_RETRY_DELAY_MS (50-250 ms unless set), and
never make a third read.

Retries are budgeted per isolate: at most 10% of the reads in the last 10 s,
plus one. `wrangler dev` runs one isolate, so a test that needs several
retries first earns them by reading an ok-* object, which always answers.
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


# The 503 retry waits at most 250 ms; the rest is headroom for a cold runner.
SLOWDOWN_LIMIT_SECONDS = 5


def earn_retry_budget(reads=30):
    """Prompt reads that fund ~reads/10 retries for the next 10 s."""
    for _ in range(reads):
        assert requests.head(f"{BASE}/ok-budget.bin", timeout=10).status_code == 200


def test_over_budget_503s_are_relayed_without_a_retry():
    # Runs before anything earns budget, so the window holds a few reads at
    # most: about one retry for ten 503'd objects.
    keys = [f"slowdown-always-budget-{i}.bin" for i in range(10)]
    statuses = [requests.get(f"{BASE}/{key}", timeout=60).status_code for key in keys]
    assert statuses == [503] * 10
    total = sum(reads("GET", key) for key in keys)
    assert total < 15, f"{total} backend reads for 10 requests: the budget let most retry"


def test_a_503_range_read_is_retried_and_streams_the_range():
    earn_retry_budget()
    started = time.monotonic()
    resp = requests.get(f"{BASE}/slowdown-range.bin", headers={"Range": "bytes=10-19"}, timeout=60)
    elapsed = time.monotonic() - started
    assert resp.status_code == 206
    assert resp.content == OBJECT[10:20]
    assert elapsed < SLOWDOWN_LIMIT_SECONDS
    assert reads("GET", "slowdown-range.bin") == 2


def test_a_503_head_is_retried():
    earn_retry_budget()
    resp = requests.head(f"{BASE}/slowdown-head.bin", timeout=60)
    assert resp.status_code == 200
    assert int(resp.headers["content-length"]) == len(OBJECT)
    assert reads("HEAD", "slowdown-head.bin") == 2


def test_a_second_503_is_relayed_without_a_third_read():
    earn_retry_budget()
    resp = requests.get(f"{BASE}/slowdown-always-get.bin", timeout=60)
    assert resp.status_code == 503
    assert reads("GET", "slowdown-always-get.bin") == 2
