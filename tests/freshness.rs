//! Native unit tests for the wasm-free `freshness` module, included via
//! `#[path]` (the lib itself is `cdylib` with `test = false`).

#[path = "../src/freshness.rs"]
mod freshness;

use freshness::{is_fresh, leased_cached_at, LEASE_SECS};

const TTL: u64 = 300;

#[test]
fn an_entry_is_fresh_until_its_ttl_has_passed() {
    assert!(is_fresh(Some(1_000), 1_000, TTL));
    assert!(is_fresh(Some(1_000), 1_000 + TTL - 1, TTL));
    assert!(!is_fresh(Some(1_000), 1_000 + TTL, TTL));
}

#[test]
fn an_entry_with_no_stamp_is_left_to_the_cache_api() {
    assert!(is_fresh(None, 1_000_000, TTL));
}

#[test]
fn a_stamp_in_the_future_reads_as_fresh() {
    // Clocks differ between data centers; a skewed stamp must not make an
    // entry expire at once.
    assert!(is_fresh(Some(2_000), 1_000, TTL));
}

/// The point of the lease: after the first request re-stores an expired entry,
/// requests in the next `LEASE_SECS` read it as fresh, and the one after that
/// finds it expired again, so a failed refresh is retried.
#[test]
fn a_lease_holds_the_others_off_for_exactly_the_lease() {
    let expired_at = 1_000 + TTL;
    let leased = leased_cached_at(expired_at, TTL);
    assert!(is_fresh(Some(leased), expired_at, TTL));
    assert!(is_fresh(Some(leased), expired_at + LEASE_SECS - 1, TTL));
    assert!(!is_fresh(Some(leased), expired_at + LEASE_SECS, TTL));
}

#[test]
fn a_ttl_shorter_than_the_lease_does_not_underflow() {
    let leased = leased_cached_at(1_000, 5);
    assert!(is_fresh(Some(leased), 1_000, 5));
}
