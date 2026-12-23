//! Price change detection logic.
use crate::common::PriceChange;
use crate::logger;
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Clone, Copy)]
struct PriceState {
    baseline: f64,
    pending: Option<f64>,
}

/// Thread-safe cache of the last delivered price and any unconfirmed observation.
static LAST_FLOOR_PRICES: Lazy<Mutex<HashMap<String, PriceState>>> = Lazy::new(|| Mutex::new(HashMap::new()));

/// Detects if a cryptocurrency price has changed by a significant percentage.
///
/// The first observation establishes a baseline. A significant move is returned
/// without advancing that baseline; call [`confirm_price_change`] after delivery
/// succeeds. Smaller moves leave the baseline untouched, preserving the
/// cumulative change since the last alert. A newer significant observation
/// supersedes an unconfirmed one; only the latest pending observation is retried.
/// Invalid prices are ignored.
pub fn get_price_change(ticker: &str, price: f64, percentage_threshold: f64) -> (PriceChange, f64) {
    if !price.is_finite() || price <= 0.0 {
        logger::error(&format!("Ignoring invalid price for {ticker}: {price}"));
        return (PriceChange::NoChange, 0.0);
    }

    let mut last_prices = LAST_FLOOR_PRICES.lock().unwrap();

    let Some(state) = last_prices.get(ticker).copied() else {
        last_prices.insert(
            ticker.to_string(),
            PriceState {
                baseline: price,
                pending: None,
            },
        );
        return (PriceChange::NoChange, 0.0);
    };

    let last_price = state.baseline;
    logger::debug(&format!("The last price for {} is {}", ticker, last_price));
    let percent_change = ((price - last_price) / last_price) * 100.0;

    logger::debug(&format!(
        "The price percentage change is {} and the threshold is {}",
        percent_change.abs(),
        percentage_threshold
    ));

    if !percent_change.is_finite() {
        return (PriceChange::NoChange, 0.0);
    }

    let change = if percent_change < 0.0 {
        Some(PriceChange::Down)
    } else if percent_change > 0.0 {
        Some(PriceChange::Up)
    } else {
        None
    };

    if percent_change.abs() > percentage_threshold {
        if let Some(change) = change {
            last_prices.insert(
                ticker.to_string(),
                PriceState {
                    baseline: last_price,
                    pending: Some(price),
                },
            );
            logger::debug(&format!("The price for {} is awaiting delivery confirmation", ticker));
            return (change, percent_change);
        }
    }

    last_prices.insert(
        ticker.to_string(),
        PriceState {
            baseline: last_price,
            // An unconfirmed alert must survive ordinary observations so a
            // failed delivery can still be retried.
            pending: state.pending,
        },
    );
    (PriceChange::NoChange, percent_change)
}

/// Commits a price only when it matches the unconfirmed observation.
///
/// Failed or superseded observations therefore cannot advance the baseline.
pub fn confirm_price_change(ticker: &str, price: f64) {
    if !price.is_finite() || price <= 0.0 {
        return;
    }

    let mut last_prices = LAST_FLOOR_PRICES.lock().unwrap();
    if let Some(state) = last_prices.get_mut(ticker) {
        if state.pending == Some(price) {
            state.baseline = price;
            state.pending = None;
        }
    }
}
