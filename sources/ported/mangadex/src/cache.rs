//! Small bounded TTL response cache for one worker process.
//!
//! Keys are request URLs, so repeated popular/latest/search listings and
//! back-to-back detail/chapter-page reads inside the TTL skip the network.
//! Entries expire after 90 seconds and the table is capped at 64 entries.

use std::sync::Mutex;
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(90);
const MAX_ENTRIES: usize = 64;

struct Entry {
    key: String,
    stored: Instant,
    body: String,
}

static ENTRIES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

fn lock() -> std::sync::MutexGuard<'static, Vec<Entry>> {
    ENTRIES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Cached response body for `key`, if still fresh.
pub(crate) fn get(key: &str) -> Option<String> {
    let mut entries = lock();
    let now = Instant::now();
    entries.retain(|entry| now.duration_since(entry.stored) < TTL);
    entries
        .iter()
        .find(|entry| entry.key == key)
        .map(|entry| entry.body.clone())
}

/// Store a successful response body under `key`.
pub(crate) fn put(key: &str, body: &str) {
    let mut entries = lock();
    let now = Instant::now();
    entries.retain(|entry| entry.key != key && now.duration_since(entry.stored) < TTL);
    while entries.len() >= MAX_ENTRIES {
        entries.remove(0);
    }
    entries.push(Entry {
        key: key.to_string(),
        stored: now,
        body: body.to_string(),
    });
}
