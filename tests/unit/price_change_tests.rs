use cryptifier::common::PriceChange;
use cryptifier::get_price_change::{confirm_price_change, get_price_change};

#[test]
fn test_price_change_up_above_threshold() {
    let new_price = 110.0; // 10% increase from 100
    let threshold = 5.0; // 5% threshold

    let _ = get_price_change("test_up1", new_price, threshold);

    // Second call triggers price change
    let (result, _) = get_price_change("test_up1", 120.0, threshold); // 9.09% increase
    assert_eq!(result, PriceChange::Up);
}

#[test]
fn test_price_change_down_above_threshold() {
    let new_price = 90.0; // 10% decrease from 100
    let threshold = 5.0; // 5% threshold

    let _ = get_price_change("test_down1", 100.0, threshold);

    let (result, _) = get_price_change("test_down1", new_price, threshold);
    assert_eq!(result, PriceChange::Down);
}

#[test]
fn test_price_change_up_below_threshold() {
    let new_price = 103.0; // 3% increase
    let threshold = 5.0; // 5% threshold

    let _ = get_price_change("test_up2", 100.0, threshold);

    let (result, _) = get_price_change("test_up2", new_price, threshold);
    assert_eq!(result, PriceChange::NoChange);
}

#[test]
fn test_price_change_down_below_threshold() {
    let new_price = 97.0; // 3% decrease
    let threshold = 5.0; // 5% threshold

    let _ = get_price_change("test_down2", 100.0, threshold);

    let (result, _) = get_price_change("test_down2", new_price, threshold);
    assert_eq!(result, PriceChange::NoChange);
}

#[test]
fn test_price_change_exact_threshold() {
    let new_price = 105.0; // Exactly 5% increase
    let threshold = 5.0; // 5% threshold

    let _ = get_price_change("test_exact", 100.0, threshold);

    let (result, _) = get_price_change("test_exact", new_price, threshold);
    // Using > comparison, so exact threshold should return NoChange
    assert_eq!(result, PriceChange::NoChange);
}

#[test]
fn test_first_price_update() {
    let first_price = 100.0;
    let threshold = 5.0;

    let (result, _) = get_price_change("test_first", first_price, threshold);
    assert_eq!(result, PriceChange::NoChange);
}

#[test]
fn test_price_change_zero_threshold() {
    // Test with zero threshold (any change should trigger)
    let new_price = 100.01; // Very small increase
    let threshold = 0.0; // Zero threshold

    // First call sets initial price
    let _ = get_price_change("test_zero", 100.0, threshold);

    // Second call triggers price change
    let (result, _) = get_price_change("test_zero", new_price, threshold);
    // Should trigger Up since 0.01% > 0%
    assert_eq!(result, PriceChange::Up);
}

#[test]
fn significant_price_change_is_retried_before_confirmation() {
    let ticker = "test_deferred_price_change";
    let _ = get_price_change(ticker, 100.0, 5.0);

    let (first_result, _) = get_price_change(ticker, 120.0, 5.0);
    assert_eq!(first_result, PriceChange::Up);

    // Without a confirmation, the same observation must still be an alert.
    let (retry_result, _) = get_price_change(ticker, 120.0, 5.0);
    assert_eq!(retry_result, PriceChange::Up);
}

#[test]
fn confirmed_price_change_commits_the_new_baseline() {
    let ticker = "test_confirmed_price_change";
    let _ = get_price_change(ticker, 100.0, 5.0);
    assert_eq!(get_price_change(ticker, 120.0, 5.0).0, PriceChange::Up);

    confirm_price_change(ticker, 120.0);

    assert_eq!(get_price_change(ticker, 120.0, 5.0).0, PriceChange::NoChange);
}

#[test]
fn no_change_observations_keep_the_cumulative_baseline() {
    let ticker = "test_cumulative_price_change";
    let _ = get_price_change(ticker, 100.0, 5.0);
    assert_eq!(get_price_change(ticker, 103.0, 5.0).0, PriceChange::NoChange);

    // The move is measured from 100, not from the unconfirmed 103 observation.
    assert_eq!(get_price_change(ticker, 106.0, 5.0).0, PriceChange::Up);
}

#[test]
fn invalid_price_does_not_replace_the_last_valid_baseline() {
    let ticker = "test_invalid_price_baseline";
    let _ = get_price_change(ticker, 100.0, 5.0);

    let (invalid_result, invalid_change) = get_price_change(ticker, 0.0, 5.0);
    assert_eq!(invalid_result, PriceChange::NoChange);
    assert_eq!(invalid_change, 0.0);

    let (result, percent_change) = get_price_change(ticker, 90.0, 5.0);
    assert_eq!(result, PriceChange::Down);
    assert!((percent_change + 10.0).abs() < f64::EPSILON);
}

#[test]
fn unconfirmed_alert_survives_a_subthreshold_observation() {
    let ticker = "test_pending_survives_subthreshold";
    assert_eq!(get_price_change(ticker, 100.0, 5.0).0, PriceChange::NoChange);
    assert_eq!(get_price_change(ticker, 120.0, 5.0).0, PriceChange::Up);
    assert_eq!(get_price_change(ticker, 103.0, 5.0).0, PriceChange::NoChange);

    confirm_price_change(ticker, 120.0);
    assert_eq!(get_price_change(ticker, 120.0, 5.0).0, PriceChange::NoChange);
}
