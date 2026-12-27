use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const QUOTA_UNIT_REUSE: Duration = Duration::from_secs(300);

struct CachedUnit {
    expires_at: Instant,
    unit: f64,
}

fn cache() -> &'static Mutex<HashMap<String, CachedUnit>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedUnit>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(origin: &str) -> String {
    origin.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// The New API display unit one station published in `/api/status`.
///
/// Both the account balance and a usage row's charge are expressed in the
/// station's own credits.  They therefore share this one cache: a row and the
/// balance above it must land on the same dollars, and a successful read stays
/// usable for five minutes just as the account store's own reader does.
pub(crate) fn cached(origin: &str) -> Option<f64> {
    let mut cache = cache().lock().ok()?;
    let origin = key(origin);
    match cache.get(&origin) {
        Some(entry) if entry.expires_at > Instant::now() => Some(entry.unit),
        Some(_) => {
            cache.remove(&origin);
            None
        }
        None => None,
    }
}

pub(crate) fn remember(origin: &str, unit: f64) {
    if !unit.is_finite() || unit <= 0.0 {
        return;
    }
    if let Ok(mut cache) = cache().lock() {
        cache.insert(
            key(origin),
            CachedUnit {
                expires_at: Instant::now() + QUOTA_UNIT_REUSE,
                unit,
            },
        );
    }
}

#[cfg(test)]
pub(crate) fn forget(origin: &str) {
    if let Ok(mut cache) = cache().lock() {
        cache.remove(&key(origin));
    }
}
