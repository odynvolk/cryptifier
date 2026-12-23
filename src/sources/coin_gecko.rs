//! CoinGecko API integration for cryptocurrency prices.
use crate::cache::PRICE_CACHE;
use crate::logger;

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

/// Fetches the current price of a cryptocurrency from CoinGecko.
pub async fn get_ticker(id: &str) -> Option<std::collections::HashMap<String, CoinPrice>> {
    let cache_key = format!("coin_gecko_{}", id);
    let cached = PRICE_CACHE.get(&cache_key);
    if let Some(cached) = cached {
        if let Ok(data) = serde_json::from_str::<std::collections::HashMap<String, CoinPrice>>(&cached) {
            if let Some(data) = validate_ticker(id, data) {
                if let Some(price) = data.get(id).and_then(|price| price.usd) {
                    logger::debug(format!("Got ticker {} from CoinGecko (cached) ${}", id, price).as_str());
                }
                return Some(data);
            }
            logger::error(format!("Ignoring invalid cached CoinGecko payload for {}", id).as_str());
        }
    }

    match fetch_ticker(id).await {
        Ok(data) => {
            let Some(data) = validate_ticker(id, data) else {
                logger::error(format!("Ignoring invalid CoinGecko payload for {}", id).as_str());
                return None;
            };
            if let Ok(cached_value) = serde_json::to_string(&data) {
                PRICE_CACHE.set(&cache_key, cached_value);
            }
            if let Some(price) = data.get(id).and_then(|price| price.usd) {
                logger::debug(format!("Got ticker {} from CoinGecko ${}", id, price).as_str());
            }
            Some(data)
        }
        Err(e) => {
            logger::error(format!("Failed to get ticker {} from CoinGecko: {}", id, e).as_str());
            None
        }
    }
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
