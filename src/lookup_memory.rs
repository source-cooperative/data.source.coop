//! An in-memory copy of Source API answers, in front of the Cache API.
//!
//! Every read needs a product and a data connection, and a Cache API hit costs
//! milliseconds for each. An isolate serves many requests, so it keeps the
//! answers it has seen in memory. Three rules keep that from weakening access
//! control:
//!
//! * An entry carries the absolute time its answer expires, set when the Source
//!   API was asked. A copy expires when the original does, so holding one never
//!   lengthens the time a revoked grant keeps working (ADR-007).
//! * The key is the Cache API's key, which names the caller. One caller's
//!   answer is never another's.
//! * An entry in its last [`REFRESH_LEAD_MS`] is still served, and one request
//!   is told to refresh it in the background. An entry past its expiry is never
//!   served, whether or not that refresh worked.
//!
//! Wasm-free, so `tests/lookup_memory.rs` runs it natively.

use std::collections::HashMap;
use std::rc::Rc;

/// How long before expiry an answer is refreshed.
pub(crate) const REFRESH_LEAD_MS: f64 = 60_000.0;

/// How long one request's refresh holds the others off. A refresh that fails or
/// is cancelled is tried again after this.
pub(crate) const REFRESH_CLAIM_MS: f64 = 10_000.0;

/// Entries kept per isolate. An entry is a few KB of JSON at most, against an
/// isolate's 128 MB.
pub(crate) const MAX_ENTRIES: usize = 1024;

struct Entry {
    text: Rc<str>,
    expires_at: f64,
    claimed_at: Option<f64>,
}

/// Answers by cache key. Times are milliseconds since the epoch.
#[derive(Default)]
pub(crate) struct LookupMemory {
    entries: HashMap<String, Entry>,
}

impl LookupMemory {
    /// The unexpired answer for `key`, if any.
    pub fn get(&self, key: &str, now: f64) -> Option<Rc<str>> {
        self.entries
            .get(key)
            .filter(|e| now < e.expires_at)
            .map(|e| e.text.clone())
    }

    /// Whether the caller should refresh `key` now. True for one caller per
    /// [`REFRESH_CLAIM_MS`], and only in the entry's last [`REFRESH_LEAD_MS`].
    pub fn claim_refresh(&mut self, key: &str, now: f64) -> bool {
        let Some(entry) = self.entries.get_mut(key) else {
            return false;
        };
        let due = now < entry.expires_at && is_refresh_due(entry.expires_at, now);
        let claimed = entry
            .claimed_at
            .is_some_and(|at| now - at < REFRESH_CLAIM_MS);
        if !due || claimed {
            return false;
        }
        entry.claimed_at = Some(now);
        true
    }

    /// Keep `text` until `expires_at`. When full, expired entries go first; if
    /// none has expired, everything does, and the Cache API refills it.
    pub fn put(&mut self, key: &str, text: &str, expires_at: f64, now: f64) {
        if now >= expires_at {
            return;
        }
        if self.entries.len() >= MAX_ENTRIES && !self.entries.contains_key(key) {
            self.entries.retain(|_, e| now < e.expires_at);
            if self.entries.len() >= MAX_ENTRIES {
                self.entries.clear();
            }
        }
        self.entries.insert(
            key.to_string(),
            Entry {
                text: text.into(),
                expires_at,
                claimed_at: None,
            },
        );
    }

    /// Forget `key`, whose answer is now a refusal.
    pub fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }
}

/// Whether an answer that expires at `expires_at` is close enough to it to
/// refresh.
pub(crate) fn is_refresh_due(expires_at: f64, now: f64) -> bool {
    expires_at - now <= REFRESH_LEAD_MS
}
