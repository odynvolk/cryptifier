//! CoinGecko API integration for cryptocurrency prices.
use crate::cache::PRICE_CACHE;
use crate::logger;
use once_cell::sync::Lazy;
use std::future::Future;
use tokio::sync::Mutex;

/// Price data for a cryptocurrency from CoinGecko.
use crate::http::{json_response, shared_client};
#[derive(Debug, serde::Deserialize, serde::Serialize, Clone)]
pub struct CoinPrice {
    pub usd: Option<f64>,
    pub usd_24h_vol: Option<f64>,
}

fn validate_ticker(
    id: &str,
    data: std::collections::HashMap<String, CoinPrice>,
) -> Option<std::collections::HashMap<String, CoinPrice>> {
    let price = data.get(id)?;
    price.usd.filter(|usd| usd.is_finite() && *usd > 0.0)?;
    if price
        .usd_24h_vol
        .is_some_and(|volume| !volume.is_finite() || volume < 0.0)
    {
        return None;
    }
    Some(data)
}

static FETCH_LOCKS: Lazy<Mutex<std::collections::HashMap<String, std::sync::Arc<Mutex<()>>>>> =
    Lazy::new(|| Mutex::new(std::collections::HashMap::new()));

/// Starts a fresh polling cycle, preventing stale cross-cycle prices.
pub async fn begin_cycle() {
    PRICE_CACHE.clear();
}

/// Fetches a price, coalescing duplicate calls within the current cycle.
async fn get_ticker_with<F, Fut>(id: &str, fetch: F) -> Option<std::collections::HashMap<String, CoinPrice>>
where
    F: FnOnce() -> Fut + Send,
    Fut: Future<Output = Result<std::collections::HashMap<String, CoinPrice>, reqwest::Error>> + Send,
{
    let lock = {
        let mut locks = FETCH_LOCKS.lock().await;
        locks
            .entry(id.to_string())
            .or_insert_with(|| std::sync::Arc::new(Mutex::new(())))
            .clone()
    };
    let _guard = lock.lock().await;
    if let Some(cached) = PRICE_CACHE.get(id) {
        if let Ok(data) = serde_json::from_str::<std::collections::HashMap<String, CoinPrice>>(&cached) {
            if let Some(data) = validate_ticker(id, data) {
                return Some(data);
            }
        }
    }

    let data = match fetch().await {
        Ok(data) => {
            let Some(data) = validate_ticker(id, data) else {
                logger::error(format!("Ignoring invalid CoinGecko payload for {}", id).as_str());
                return None;
            };
            data
        }
        Err(e) => {
            logger::error(format!("Failed to get ticker {} from CoinGecko: {}", id, e).as_str());
            return None;
        }
    };

    if let Ok(cached_value) = serde_json::to_string(&data) {
        PRICE_CACHE.set(id, cached_value);
    }
    if let Some(price) = data.get(id).and_then(|price| price.usd) {
        logger::debug(format!("Got ticker {} from CoinGecko ${}", id, price).as_str());
    }
    Some(data)
}

/// Fetches the current price of a cryptocurrency from CoinGecko.
pub async fn get_ticker(id: &str) -> Option<std::collections::HashMap<String, CoinPrice>> {
    get_ticker_with(id, || fetch_ticker(id)).await
}

/// Fetches raw JSON response from the CoinGecko API.
pub async fn fetch_ticker(id: &str) -> Result<std::collections::HashMap<String, CoinPrice>, reqwest::Error> {
    let client = shared_client();

    json_response(
        client
            .get(format!(
                "https://api.coingecko.com/api/v3/simple/price?ids={}&vs_currencies=usd&include_24hr_vol=true",
                id
            ))
            .header("content-type", "application/json")
            .header("User-Agent", "Cryptifier/1.0")
            .timeout(std::time::Duration::from_secs(5)),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ticker_fetches_are_coalesced_within_a_cycle_and_refreshed_next_cycle() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let calls = Arc::new(AtomicUsize::new(0));
        let fetch = {
            let calls = calls.clone();
            move || {
                let calls = calls.clone();
                async move {
                    let price = calls.fetch_add(1, Ordering::SeqCst) as f64 + 1.0;
                    let mut data = std::collections::HashMap::new();
                    data.insert(
                        "bitcoin".to_string(),
                        CoinPrice {
                            usd: Some(price),
                            usd_24h_vol: Some(0.0),
                        },
                    );
                    Ok::<_, reqwest::Error>(data)
                }
            }
        };

        begin_cycle().await;
        let first = get_ticker_with("bitcoin", &fetch).await.unwrap();
        let cached = get_ticker_with("bitcoin", &fetch).await.unwrap();
        assert_eq!(first.get("bitcoin").unwrap().usd, Some(1.0));
        assert_eq!(cached.get("bitcoin").unwrap().usd, Some(1.0));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        begin_cycle().await;
        let fresh = get_ticker_with("bitcoin", &fetch).await.unwrap();
        assert_eq!(fresh.get("bitcoin").unwrap().usd, Some(2.0));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn ticker_validation_rejects_empty_and_invalid_prices() {
        let mut data = std::collections::HashMap::new();
        assert!(validate_ticker("bitcoin", data.clone()).is_none());

        for usd in [None, Some(0.0), Some(-1.0), Some(f64::NAN)] {
            data.insert(
                "bitcoin".to_string(),
                CoinPrice {
                    usd,
                    usd_24h_vol: Some(0.0),
                },
            );
            assert!(validate_ticker("bitcoin", data.clone()).is_none());
        }

        data.insert(
            "bitcoin".to_string(),
            CoinPrice {
                usd: Some(100.0),
                usd_24h_vol: Some(0.0),
            },
        );
        assert!(validate_ticker("bitcoin", data).is_some());
    }
}
