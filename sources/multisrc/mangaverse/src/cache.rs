//! Bounded per-instance TTL caches for listing/search/chapter/page results.
//!
//! The server keeps one plugin instance per installed source, so caching on the
//! instance (rather than globally) gives repeated UI requests fast results
//! without stale data leaking across sources. Entries are stored as JSON so the
//! cache does not need the models to be `Clone`, and every map is bounded and
//! expires entries on read (90 s for listings/search, 120 s for chapter/page
//! lists).
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{de::DeserializeOwned, Serialize};

const LISTING_MAX: usize = 32;
const DETAIL_MAX: usize = 32;
const LISTING_TTL: Duration = Duration::from_secs(90);
const DETAIL_TTL: Duration = Duration::from_secs(120);

#[derive(Default)]
pub struct PerfCache {
    listing: Mutex<HashMap<String, (Instant, String)>>,
    detail: Mutex<HashMap<String, (Instant, String)>>,
}

impl PerfCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_listing<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        get(&self.listing, key, LISTING_TTL)
    }

    pub fn put_listing<T: Serialize>(&self, key: &str, value: &T) {
        put(&self.listing, key, value, LISTING_MAX)
    }

    pub fn get_chapter<T: DeserializeOwned>(&self, key: &str) -> Option<T> {
        get(&self.detail, key, DETAIL_TTL)
    }

    pub fn put_chapter<T: Serialize>(&self, key: &str, value: &T) {
        put(&self.detail, key, value, DETAIL_MAX)
    }
}

fn get<T: DeserializeOwned>(
    map: &Mutex<HashMap<String, (Instant, String)>>,
    key: &str,
    ttl: Duration,
) -> Option<T> {
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    if let Some((at, body)) = guard.get(key) {
        if now.duration_since(*at) < ttl {
            if let Ok(value) = serde_json::from_str(body) {
                return Some(value);
            }
            guard.remove(key);
        } else {
            guard.remove(key);
        }
    }
    None
}

fn put<T: Serialize>(
    map: &Mutex<HashMap<String, (Instant, String)>>,
    key: &str,
    value: &T,
    max: usize,
) {
    let Ok(body) = serde_json::to_string(value) else {
        return;
    };
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.len() >= max && !guard.contains_key(key) {
        if let Some(oldest) = guard
            .iter()
            .min_by_key(|(_, (at, _))| *at)
            .map(|(old_key, _)| old_key.clone())
        {
            guard.remove(&oldest);
        }
    }
    guard.insert(key.to_string(), (Instant::now(), body));
}
