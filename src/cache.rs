use crate::config::get_notifier_sleep;
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::time::Instant;

#[derive(Clone)]
struct CacheEntry<T> {
    value: T,
    // `None` is used only if a very large TTL overflows the instant range.
    expires_at: Option<Instant>,
}

#[derive(Clone)]
pub struct Cache<T: Clone + Send + Sync + 'static> {
    cache: Arc<RwLock<HashMap<String, CacheEntry<T>>>>,
    ttl_seconds: u64,
}

impl<T: Clone + Send + Sync + 'static> Cache<T> {
    pub fn new(ttl_seconds: u64) -> Self {
        Self {
            cache: Arc::new(RwLock::new(HashMap::new())),
            ttl_seconds,
        }
    }

    pub fn get(&self, key: &str) -> Option<T> {
        let cache = self.cache.read().unwrap();
        let now = Instant::now();

        if let Some(entry) = cache.get(key) {
            match entry.expires_at {
                Some(expires_at) if expires_at > now => return Some(entry.value.clone()),
                // A failed `checked_add` means the TTL is beyond Tokio's range;
                // keep it available rather than treating it as immediately expired.
                None => return Some(entry.value.clone()),
                _ => {}
            }
        }

        None
    }

    pub fn set(&self, key: &str, value: T) {
        let expires_at = Instant::now().checked_add(Duration::from_secs(self.ttl_seconds));
        let mut cache = self.cache.write().unwrap();
        cache.insert(key.to_string(), CacheEntry { value, expires_at });
    }
}

/// Short-term cache for Telegram's chat discovery (10-minute TTL).
pub static SHORT_CACHE: Lazy<Cache<String>> = Lazy::new(|| Cache::new(600));

/// CoinGecko prices are refreshed on the same cadence as the notifier polls.
pub static PRICE_CACHE: Lazy<Cache<String>> = Lazy::new(|| Cache::new(get_notifier_sleep() as u64));

/// Long-term cache with 12-hour TTL.
pub static LONG_CACHE: Lazy<Cache<String>> = Lazy::new(|| Cache::new(43200));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_cache_uses_the_configured_poll_cadence() {
        assert_eq!(PRICE_CACHE.ttl_seconds, get_notifier_sleep() as u64);
    }
}
