//! ColinTalksCrypto Bitcoin Bull/Bear Index (CBBI) API integration.
use crate::cache::LONG_CACHE;
use crate::cached_api::{get_or_fetch_cached, LogMessages};

/// Available metrics used to calculate the CBBI.
use crate::http::{json_response, shared_client};
const METRICS: &[&str] = &[
    "PiCycle",
    "RUPL",
    "RHODL",
    "Puell",
    "2YMA",
    "Trolololo",
    "MVRV",
    "ReserveRisk",
    "Woobull",
    "Confidence",
];

/// Struct to hold parsed CBBI data
#[derive(Debug, Clone)]
pub struct CbbiData {
    pub index_value: i64,
}

/// Calculates the average of all available metrics from the CBBI data.
/// Returns `None` when the payload contains no valid metrics.
pub fn calculate_average(data: &serde_json::Value) -> Option<i64> {
    let mut result: f64 = 0.0;
    let mut count = 0;
    for metric in METRICS.iter() {
        if let Some(serde_json::Value::Object(metric_obj)) = data.get(metric) {
            let latest = metric_obj
                .iter()
                .filter_map(|(timestamp, value)| {
                    let timestamp = timestamp.parse::<u64>().ok()?;
                    let value = value.as_f64().filter(|value| value.is_finite())?;
                    Some((timestamp, value))
                })
                .max_by_key(|(timestamp, _)| *timestamp);
            if let Some((_, value)) = latest {
                result += value;
                count += 1;
            }
        }
    }

    if count == 0 {
        return None;
    }
    let average = result / count as f64;
    let scaled = average * 100.0;
    if !scaled.is_finite() || scaled < 0.0 {
        return None;
    }
    Some(scaled as i64)
}

/// Fetches the current Bitcoin Bull/Bear Index (CBBI) from ColinTalksCrypto.
pub async fn get_cbbi() -> String {
    get_or_fetch_cached(
        &LONG_CACHE,
        "cbbi",
        fetch_cbbi,
        parse_response,
        |data: CbbiData| data.index_value.to_string(),
        LogMessages {
            success_log_msg: "Got CBBI from colintalkscrypto.com {}%",
            parse_error_msg: "Failed to parse CBBI response",
            fetch_error_msg: "Failed to get CBBI from colintalkscrypto.com: {}",
        },
    )
    .await
}

/// Fetches raw JSON response from the CBBI API.
pub async fn fetch_cbbi() -> Result<serde_json::Value, reqwest::Error> {
    let client = shared_client();

    json_response(
        client
            .get("https://colintalkscrypto.com/cbbi/data/latest.json")
            .header("User-Agent", "Cryptifier/1.0")
            .header("content-type", "application/json")
            .timeout(std::time::Duration::from_secs(10)),
    )
    .await
}

/// Parses the raw JSON response into structured CBBI data.
pub fn parse_response(data: serde_json::Value) -> Option<CbbiData> {
    Some(CbbiData {
        index_value: calculate_average(&data)?,
    })
}
