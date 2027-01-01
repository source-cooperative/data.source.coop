//! The in-memory lookup tier's expiry, refresh and isolation rules.

#[path = "../src/lookup_memory.rs"]
mod lookup_memory;

use lookup_memory::{LookupMemory, MAX_ENTRIES, REFRESH_CLAIM_MS, REFRESH_LEAD_MS};

const EXPIRES: f64 = 300_000.0;

fn with_entry() -> LookupMemory {
    let mut memory = LookupMemory::default();
    memory.put("k", "v", EXPIRES, 0.0);
    memory
}

#[test]
fn an_answer_is_served_until_it_expires_and_not_after() {
    let memory = with_entry();
    assert_eq!(memory.get("k", EXPIRES - 1.0).as_deref(), Some("v"));
    assert_eq!(memory.get("k", EXPIRES), None);
}

#[test]
fn a_failed_refresh_does_not_extend_an_answer() {
    let mut memory = with_entry();
    assert!(memory.claim_refresh("k", EXPIRES - 1.0));
    assert_eq!(memory.get("k", EXPIRES), None);
    assert!(!memory.claim_refresh("k", EXPIRES));
}

#[test]
fn an_answer_that_already_expired_is_not_kept() {
    let mut memory = LookupMemory::default();
    memory.put("k", "v", EXPIRES, EXPIRES);
    assert_eq!(memory.get("k", 0.0), None);
}

#[test]
fn one_request_refreshes_and_only_near_expiry() {
    let mut memory = with_entry();
    let due = EXPIRES - REFRESH_LEAD_MS;
    assert!(!memory.claim_refresh("k", due - 1.0));
    assert!(memory.claim_refresh("k", due));
    assert!(!memory.claim_refresh("k", due + 1.0));
    // An abandoned refresh is retried.
    assert!(memory.claim_refresh("k", due + REFRESH_CLAIM_MS));
}

#[test]
fn a_refreshed_answer_replaces_the_old_one() {
    let mut memory = with_entry();
    let now = EXPIRES - 1.0;
    assert!(memory.claim_refresh("k", now));
    memory.put("k", "new", now + EXPIRES, now);
    assert_eq!(memory.get("k", EXPIRES).as_deref(), Some("new"));
    assert!(!memory.claim_refresh("k", EXPIRES));
}

#[test]
fn a_refusal_removes_the_answer() {
    let mut memory = with_entry();
    memory.remove("k");
    assert_eq!(memory.get("k", 0.0), None);
}

#[test]
fn keys_do_not_share_answers() {
    let memory = with_entry();
    assert_eq!(memory.get("k?subject=someone", 0.0), None);
}

#[test]
fn a_full_memory_drops_expired_entries_first_and_stays_bounded() {
    let mut memory = LookupMemory::default();
    memory.put("live", "v", EXPIRES, 0.0);
    for i in 1..MAX_ENTRIES {
        memory.put(&format!("old{i}"), "v", 10.0, 0.0);
    }
    memory.put("new", "v", EXPIRES, 10.0);
    assert!(memory.get("live", 10.0).is_some());
    assert!(memory.get("new", 10.0).is_some());

    for i in 0..MAX_ENTRIES {
        memory.put(&format!("more{i}"), "v", EXPIRES, 10.0);
    }
    let kept = (0..MAX_ENTRIES)
        .filter(|i| memory.get(&format!("more{i}"), 10.0).is_some())
        .count();
    assert!(kept < MAX_ENTRIES && kept > 0);
}
