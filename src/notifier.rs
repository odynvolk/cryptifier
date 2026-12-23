//! Main notification orchestration and price monitoring loop.
use crate::common::PriceChange;
use crate::config::{get_currencies, get_notifier_sleep, is_quiet_hours, is_quiet_mode_enabled};
use crate::get_price_change::{confirm_price_change, get_price_change};
use crate::logger;
use crate::notifiers::telegram;
use crate::shutdown::{sleep_or_shutdown, Shutdown};
use crate::sources::alternative_me;
use crate::sources::bitdis;
use crate::sources::cbbi;
use crate::sources::coin_gecko;
use std::time::Duration;

pub fn to_upper_case(ticker: &str) -> String {
    let mut chars = ticker.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + &chars.collect::<String>(),
    }
}

/// Whether the generic price-move alert is suppressed for a ticker.
/// Bitcoin gets a rich detail alert (24h vol, nodes, F&G index, CBBI) that
/// supersedes the generic alert, so exactly one notification is sent for
/// bitcoin. All other tickers get the generic alert.
pub fn suppress_generic_alert(ticker: &str) -> bool {
    ticker == "bitcoin"
}

pub fn price_change_as_text(change: &PriceChange) -> String {
    match change {
        PriceChange::Up => "🟢 <b>up</b>".to_string(),
        PriceChange::Down => "🔴 <b>down</b>".to_string(),
        PriceChange::NoChange => "🟡 no change".to_string(),
    }
}

/// Builds the price-change notification body (pure, no I/O).
pub fn format_price_notification(ticker: &str, change: &PriceChange, percent_change: f64, price: f64) -> String {
    format!(
        "💰 <b>{}</b> is {} {:.2}%! ${}",
        ticker,
        price_change_as_text(change),
        percent_change.abs(),
        price
    )
}

async fn notify(ticker: &str, percentage_threshold: f64) -> Result<(), String> {
    if is_quiet_mode_enabled() && is_quiet_hours() {
        logger::debug(&format!("Quiet mode: skipping notification for {}", ticker));
        return Ok(());
    }

    let Some(data) = coin_gecko::get_ticker(ticker).await else {
        logger::error(&format!("No valid CoinGecko price data for {}", ticker));
        return Ok(());
    };
    let Some(crypto_currency) = data.get(ticker) else {
        logger::error(&format!("CoinGecko response did not contain {}", ticker));
        return Ok(());
    };
    let Some(price) = crypto_currency.usd.filter(|price| price.is_finite() && *price > 0.0) else {
        logger::error(&format!("Ignoring missing or invalid price for {}", ticker));
        return Ok(());
    };
    let vol_24h = crypto_currency
        .usd_24h_vol
        .filter(|volume| volume.is_finite() && *volume >= 0.0)
        .map(|volume| format!("${:.2}B", volume / 1_000_000_000.0))
        .unwrap_or_else(|| "N/A".to_string());
    let (price_change, percent_change) = get_price_change(ticker, price, percentage_threshold);
    logger::debug(&format!("price_change for {}: {:?}", ticker, price_change));

    if price_change != PriceChange::NoChange {
        // Build one alert per observation so delivery tracking and baseline
        // confirmation have a single, atomic message identity.
        let text = if suppress_generic_alert(ticker) {
            let (cbbi, fgi, bitdis) = tokio::join!(
                cbbi::get_cbbi(),
                alternative_me::get_fear_greed_index(),
                bitdis::get_bitdis()
            );
            let cbbi = if cbbi == "N/A" {
                cbbi
            } else {
                format!("{}%", cbbi)
            };

            format!(
                "🟠 <b>Bitcoin</b> is {} {:.2}%! ${}\n📈 24h vol: {}\n🔗 Reachable nodes: {}\n😈 F&GI: {}\n📊 CBBI: {}",
                price_change_as_text(&price_change),
                percent_change.abs(),
                price,
                vol_24h,
                bitdis,
                fgi,
                cbbi,
            )
        } else {
            let upper_case_ticker = to_upper_case(ticker);
            format_price_notification(&upper_case_ticker, &price_change, percent_change, price)
        };

        let alert_id = format!("{ticker}:{}:{}", price.to_bits(), percent_change.to_bits());
        if !telegram::notify_with_id(ticker, &text, &alert_id).await {
            return Err(format!("Telegram delivery failed for {}", ticker));
        }

        confirm_price_change(ticker, price);
    }

    Ok(())
}

/// Runs a single iteration of price checking for all configured currencies.
async fn run_once() {
    coin_gecko::begin_cycle().await;
    let currencies = get_currencies();
    let mut set = tokio::task::JoinSet::new();

    for currency in currencies.iter() {
        let ticker = currency.ticker.clone();
        let percentage_threshold = currency.percentage_threshold;
        set.spawn(async move { notify(&ticker, percentage_threshold).await });
    }

    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(error)) => logger::error(&format!("Notification failed: {error}")),
            Err(error) => logger::error(&format!("Notification task failed: {error}")),
        }
    }
}

/// Main entry point for the notification service.
///
/// Runs until `shutdown` is requested, and only ever stops between iterations so
/// the work spawned by `run_once()` is never cancelled half-done.
pub async fn run(shutdown: Shutdown) {
    let currencies = get_currencies();
    logger::info(&format!("{} currencies defined.", currencies.len()));

    if is_quiet_mode_enabled() {
        let start = crate::config::get_quiet_mode_start_hour();
        let end = crate::config::get_quiet_mode_end_hour();
        logger::info(&format!("Quiet mode enabled: {} - {}", start, end));
    }

    // Already resolved: never 0 (a zero sleep is no delay at all) and never
    // negative, which would wrap through `as u64` to an unreachable future.
    let sleep_seconds = get_notifier_sleep() as u64;

    loop {
        // `run_once()` awaits every task it spawns, so this is the clean boundary:
        // nothing is in flight here and nothing needs to be drained.
        run_once().await;
        if sleep_or_shutdown(Duration::from_secs(sleep_seconds), &shutdown).await {
            logger::info("Stopping notifier loop: shutdown requested.");
            break;
        }
    }
}
