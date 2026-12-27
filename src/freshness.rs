//! When a cached Source API answer is due for a refresh, and how long the
//! first request to see it expire holds the others off.
//!
//! The Cache API is the only state requests in one data center share, so the
//! hold is a lease written there: the request that finds an entry expired
//! stores it again as fresh for `LEASE_SECS`, then refreshes it. Requests that
//! arrive meanwhile read that copy instead of each calling the API. Wasm-free,
//! so `tests/freshness.rs` can run it natively.

/// How long the request that refreshes an expired entry holds the others off.
/// Also how long a failed refresh leaves the old answer in use before the next
/// request tries again.
pub const LEASE_SECS: u64 = 10;

/// Whether an entry stored at `cached_at` still answers for `ttl_secs`. An
/// entry with no stamp predates this logic, or is a refusal stored for its own
/// short TTL, so the Cache API's expiry decides it alone.
pub fn is_fresh(cached_at: Option<u64>, now: u64, ttl_secs: u64) -> bool {
    cached_at.is_none_or(|at| now.saturating_sub(at) < ttl_secs)
}

/// The stamp that makes an expired entry fresh for `LEASE_SECS` more.
pub fn leased_cached_at(now: u64, ttl_secs: u64) -> u64 {
    now.saturating_sub(ttl_secs.saturating_sub(LEASE_SECS))
}
