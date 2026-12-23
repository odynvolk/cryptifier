//! Telegram notification service implementation.
use crate::cache::SHORT_CACHE;
use crate::config::CONFIG;
use crate::http::{json_response, shared_client};
use crate::logger;
use chrono::{DateTime, Utc};
use reqwest::{header::RETRY_AFTER, StatusCode};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;

/// Retrieves chat IDs from the application configuration.
async fn get_chat_ids_from_config() -> Vec<String> {
    let configured = CONFIG
        .telegram_chat_ids
        .as_ref()
        .map(|ids| {
            ids.split(',')
                .map(|id| id.trim())
                .filter(|id| !id.is_empty())
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let mut seen = HashSet::new();
    configured.into_iter().filter(|id| seen.insert(id.clone())).collect()
}

/// Extracts chat IDs only from a valid `getUpdates` envelope.
fn parse_get_updates_chat_ids(json: &serde_json::Value) -> Option<Vec<String>> {
    if json.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        return None;
    }
    let updates = json.get("result")?.as_array()?;

    Some(
        updates
            .iter()
            .filter_map(|update| {
                update
                    .get("message")
                    .and_then(|message| message.get("chat"))
                    .and_then(|chat| chat.get("id"))
                    .and_then(serde_json::Value::as_i64)
                    .map(|id| id.to_string())
            })
            .collect(),
    )
}

/// Retrieves chat IDs from configuration or auto-discovers them from Telegram.
async fn get_chat_ids() -> Vec<String> {
    if CONFIG.telegram_get_updates.unwrap_or(false) {
        if let Some(value) = SHORT_CACHE.get("getUpdates") {
            match serde_json::from_str::<Vec<String>>(&value) {
                Ok(chat_ids) => return chat_ids,
                Err(error) => logger::error(&format!("Ignoring invalid cached Telegram chat IDs: {error}")),
            }
        }

        let client = shared_client();
        let api_key = CONFIG.telegram_api_key.clone().unwrap_or_default();
        let url = format!("https://api.telegram.org/bot{}/getUpdates", api_key);
        let response =
            json_response::<serde_json::Value>(client.get(&url).timeout(std::time::Duration::from_secs(5))).await;

        match response {
            Ok(json) => {
                let Some(discovered) = parse_get_updates_chat_ids(&json) else {
                    logger::error("Ignoring invalid Telegram getUpdates response");
                    return get_chat_ids_from_config().await;
                };
                let mut chat_ids = get_chat_ids_from_config().await;
                chat_ids.extend(discovered);

                let mut seen = HashSet::new();
                chat_ids.retain(|id| seen.insert(id.clone()));
                logger::debug(
                    format!(
                        "Got chatIds from Telegram: {}",
                        serde_json::to_string(&chat_ids).unwrap_or_default()
                    )
                    .as_str(),
                );

                if let Ok(value) = serde_json::to_string(&chat_ids) {
                    SHORT_CACHE.set("getUpdates", value);
                }
                return chat_ids;
            }
            Err(error) => {
                logger::error(
                    format!(
                        "Failed to get chat IDs from Telegram: {}",
                        describe_request_failure(&error)
                    )
                    .as_str(),
                );
            }
        }
    }

    get_chat_ids_from_config().await
}

/// Renders a request failure without including the URL.
///
/// `reqwest::Error`'s `Display` appends `" for url ({url})"` — see reqwest's
/// error display implementation — and both Telegram URLs are
/// `https://api.telegram.org/bot<api_key>/...`. So formatting one of these
/// errors into a log line writes the bot token to the log. Every Telegram error
/// path has to come through here rather than interpolating the error.
pub fn describe_request_failure(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".to_string()
    } else if let Some(status) = e.status() {
        format!("HTTP {status}")
    } else if e.is_connect() {
        "could not connect".to_string()
    } else {
        "request failed".to_string()
    }
}

const MAX_SEND_ATTEMPTS: usize = 3;
const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(5);
const GLOBAL_SEND_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / MAX_CONCURRENT_SENDS as u64);
const CHAT_SEND_INTERVAL: Duration = Duration::from_secs(1);

/// Upper bound on concurrently in-flight sends. Recipients are never dropped.
pub const MAX_CONCURRENT_SENDS: usize = 30;

static SEND_SEMAPHORE: once_cell::sync::Lazy<Semaphore> =
    once_cell::sync::Lazy::new(|| Semaphore::new(MAX_CONCURRENT_SENDS));

struct RateLimiter {
    state: Mutex<RateLimitState>,
}

struct RateLimitState {
    global_next: Instant,
    chats: HashMap<String, Instant>,
}

impl RateLimiter {
    fn new() -> Self {
        Self {
            state: Mutex::new(RateLimitState {
                global_next: Instant::now(),
                chats: HashMap::new(),
            }),
        }
    }

    async fn wait(&self, chat_id: &str) {
        let delay = {
            let mut state = self.state.lock().await;
            let now = Instant::now();
            let chat_next = state.chats.get(chat_id).copied().unwrap_or(now);
            let slot = now.max(state.global_next).max(chat_next);
            let delay = slot.saturating_duration_since(now);

            // Reserve this slot before releasing the lock. Other tasks can then
            // reserve later slots while this task sleeps without the lock.
            state.global_next = slot + GLOBAL_SEND_INTERVAL;
            state.chats.insert(chat_id.to_string(), slot + CHAT_SEND_INTERVAL);
            delay
        };

        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }
}

static RATE_LIMITER: once_cell::sync::Lazy<RateLimiter> = once_cell::sync::Lazy::new(RateLimiter::new);

#[derive(Debug)]
enum SendError {
    Request(reqwest::Error),
    Status {
        status: StatusCode,
        error_code: Option<u64>,
        retry_after: Option<Duration>,
    },
    Api {
        error_code: Option<u64>,
        retry_after: Option<Duration>,
        message: String,
    },
    InvalidResponse(String),
    Task(String),
}

fn is_retryable_error_code(error_code: u64) -> bool {
    error_code == 429 || (500..=599).contains(&error_code)
}

impl SendError {
    fn retryable(&self) -> bool {
        match self {
            Self::Request(error) => error.is_timeout() || error.is_connect(),
            Self::Status {
                status, error_code, ..
            } => {
                *status == StatusCode::TOO_MANY_REQUESTS
                    || *status == StatusCode::REQUEST_TIMEOUT
                    || status.is_server_error()
                    || error_code.is_some_and(is_retryable_error_code)
            }
            Self::Api { error_code, .. } => error_code.is_some_and(is_retryable_error_code),
            Self::InvalidResponse(_) | Self::Task(_) => false,
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Status { retry_after, .. } | Self::Api { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    fn description(&self) -> String {
        match self {
            Self::Request(error) => describe_request_failure(error),
            Self::Status {
                status,
                error_code: Some(error_code),
                ..
            } => format!("HTTP {status} (Telegram error {error_code})"),
            Self::Status { status, .. } => format!("HTTP {status}"),
            Self::Api {
                error_code: Some(error_code),
                ..
            } => format!("Telegram error {error_code}"),
            Self::Api { message, .. } | Self::InvalidResponse(message) | Self::Task(message) => message.clone(),
        }
    }
}

fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<Duration> {
    let value = value.trim();
    let delay = if let Ok(seconds) = value.parse::<u64>() {
        Duration::from_secs(seconds)
    } else {
        let retry_at = DateTime::parse_from_rfc2822(value).ok()?.with_timezone(&Utc);
        let delay = retry_at.signed_duration_since(now);
        if delay.num_milliseconds() <= 0 {
            Duration::ZERO
        } else {
            Duration::from_millis(delay.num_milliseconds() as u64)
        }
    };
    Some(delay.min(MAX_RETRY_AFTER))
}

fn response_retry_after(response: &reqwest::Response) -> Option<Duration> {
    let value = response.headers().get(RETRY_AFTER)?.to_str().ok()?;
    parse_retry_after(value, Utc::now())
}

fn retry_after_duration(seconds: f64) -> Option<Duration> {
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    if seconds >= MAX_RETRY_AFTER.as_secs_f64() {
        return Some(MAX_RETRY_AFTER);
    }
    Duration::try_from_secs_f64(seconds)
        .ok()
        .map(|delay| delay.min(MAX_RETRY_AFTER))
}

fn telegram_retry_after(json: &serde_json::Value) -> Option<Duration> {
    let seconds = json.get("parameters")?.get("retry_after")?.as_f64()?;
    retry_after_duration(seconds)
}

fn backoff(attempt: usize) -> Duration {
    let shift = attempt.min(3) as u32;
    INITIAL_BACKOFF.saturating_mul(1_u32 << shift).min(MAX_BACKOFF)
}

fn retry_delay(error: &SendError, attempt: usize) -> Duration {
    error
        .retry_after()
        .filter(|delay| !delay.is_zero())
        .unwrap_or_else(|| backoff(attempt))
}

async fn send_text_once(client: &reqwest::Client, url: &str, chat_id: &str, text: &str) -> Result<(), SendError> {
    let body = serde_json::json!({
        "chat_id": chat_id,
        "parse_mode": "html",
        "text": text,
    });
    let response = client
        .post(url)
        .json(&body)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(SendError::Request)?;

    let status = response.status();
    if status == StatusCode::NO_CONTENT {
        return Err(SendError::InvalidResponse(
            "Telegram returned 204 No Content".to_string(),
        ));
    }

    let retry_after = response_retry_after(&response);
    let response_body = response.bytes().await.map_err(SendError::Request)?;
    let json = serde_json::from_slice::<serde_json::Value>(&response_body).ok();
    let error_code = json
        .as_ref()
        .and_then(|value| value.get("error_code"))
        .and_then(serde_json::Value::as_u64);
    let retry_after = json.as_ref().and_then(telegram_retry_after).or(retry_after);

    if !status.is_success() {
        return Err(SendError::Status {
            status,
            error_code,
            retry_after,
        });
    }

    let Some(json) = json else {
        return Err(SendError::InvalidResponse(
            "Telegram returned malformed JSON".to_string(),
        ));
    };

    if json.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
        let message = json
            .get("description")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Telegram rejected sendMessage")
            .to_string();
        return Err(SendError::Api {
            error_code,
            retry_after,
            message,
        });
    }

    if json.get("ok").and_then(serde_json::Value::as_bool) != Some(true)
        || !json.get("result").is_some_and(serde_json::Value::is_object)
    {
        return Err(SendError::InvalidResponse(
            "Telegram returned an invalid sendMessage envelope".to_string(),
        ));
    }

    Ok(())
}

async fn send_text_with_retries(
    client: &reqwest::Client,
    url: &str,
    chat_id: &str,
    text: &str,
    rate_limiter: &RateLimiter,
    semaphore: &Semaphore,
) -> Result<(), SendError> {
    for attempt in 0..MAX_SEND_ATTEMPTS {
        let result = {
            let _permit = match semaphore.acquire().await {
                Ok(permit) => permit,
                Err(error) => return Err(SendError::Task(error.to_string())),
            };
            // A queued sender must not consume a slot before it can send. The
            // permit is released before retry backoff, but pacing still applies.
            rate_limiter.wait(chat_id).await;
            send_text_once(client, url, chat_id, text).await
        };
        match result {
            Ok(()) => return Ok(()),
            Err(error) if attempt + 1 < MAX_SEND_ATTEMPTS && error.retryable() => {
                let delay = retry_delay(&error, attempt);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
            }
            Err(error) => return Err(error),
        }
    }

    // The loop always returns on its final attempt.
    unreachable!("Telegram send retry loop exited without a result")
}

async fn send_text(chat_id: &str, text: &str) -> Result<(), SendError> {
    let client = shared_client();
    let api_key = CONFIG.telegram_api_key.clone().unwrap_or_default();
    let url = format!("https://api.telegram.org/bot{}/sendMessage", api_key);
    send_text_with_retries(client, &url, chat_id, text, &RATE_LIMITER, &SEND_SEMAPHORE).await
}

/// Returns every recipient. The tuple shape is retained for compatibility with
/// earlier callers; pacing, rather than truncation, handles a large list.
pub fn select_recipients(chat_ids: Vec<String>) -> (Vec<String>, usize) {
    (chat_ids, 0)
}

#[derive(Default)]
struct RecipientProgress {
    alert_id: String,
    pending: HashSet<String>,
    delivered: HashSet<String>,
}

#[derive(Default)]
struct DeliveryTracker {
    batches: Mutex<HashMap<String, Arc<Mutex<RecipientProgress>>>>,
}

static DELIVERY_TRACKER: once_cell::sync::Lazy<DeliveryTracker> = once_cell::sync::Lazy::new(DeliveryTracker::default);

impl DeliveryTracker {
    async fn progress(&self, ticker: &str) -> Arc<Mutex<RecipientProgress>> {
        let mut batches = self.batches.lock().await;
        batches.entry(ticker.to_string()).or_default().clone()
    }
}

async fn notify_with<F, Fut>(
    tracker: &DeliveryTracker,
    ticker: &str,
    alert_id: &str,
    chat_ids: Vec<String>,
    send: Arc<F>,
) -> bool
where
    F: Fn(String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), SendError>> + Send + 'static,
{
    if chat_ids.is_empty() {
        logger::error("No Telegram chat IDs available; notification was not sent!");
        return false;
    }

    let mut seen = HashSet::new();
    let all_chat_ids: Vec<String> = chat_ids
        .into_iter()
        .filter(|chat_id| seen.insert(chat_id.clone()))
        .collect();
    let progress = tracker.progress(ticker).await;
    let mut progress = progress.lock().await;
    if progress.alert_id != alert_id {
        progress.alert_id = alert_id.to_string();
        progress.pending = all_chat_ids.iter().cloned().collect();
        progress.delivered.clear();
    } else {
        for chat_id in &all_chat_ids {
            if !progress.delivered.contains(chat_id) {
                progress.pending.insert(chat_id.clone());
            }
        }
    }

    let recipients: Vec<String> = progress.pending.iter().cloned().collect();
    if recipients.is_empty() {
        return true;
    }

    let mut set = tokio::task::JoinSet::new();
    let mut recipient_ids = HashMap::new();
    for chat_id in recipients.iter().cloned() {
        let task_chat_id = chat_id.clone();
        let send = send.clone();
        let task = set.spawn(async move {
            let result = send(task_chat_id.clone()).await;
            (task_chat_id, result)
        });
        recipient_ids.insert(task.id(), chat_id);
    }

    let mut succeeded = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((chat_id, Ok(()))) => succeeded.push(chat_id),
            Ok((chat_id, Err(error))) => {
                failures.push(format!("{chat_id}: {}", error.description()));
            }
            Err(error) => {
                if let Some(chat_id) = recipient_ids.get(&error.id()) {
                    failures.push(format!("{chat_id}: task failed: {error}"));
                } else {
                    failures.push(format!("unknown recipient: task failed: {error}"));
                }
            }
        }
    }

    for failure in &failures {
        logger::error(format!("Telegram send failed: {failure}").as_str());
    }

    let succeeded_set: HashSet<String> = succeeded.iter().cloned().collect();
    for chat_id in succeeded {
        progress.delivered.insert(chat_id.clone());
        progress.pending.remove(&chat_id);
    }
    for chat_id in recipients {
        if !succeeded_set.contains(&chat_id) {
            progress.pending.insert(chat_id.clone());
            progress.delivered.remove(&chat_id);
        }
    }

    let success_count = succeeded_set.len();
    let complete = progress.pending.is_empty();
    if failures.is_empty() && complete {
        logger::info(format!("Notified {} users about {}", success_count, ticker).as_str());
        true
    } else {
        logger::error(
            format!(
                "Failed to notify users of price change for {}: {} succeeded, {} failed",
                ticker,
                success_count,
                failures.len()
            )
            .as_str(),
        );
        false
    }
}

/// Sends a notification using a stable observation identity for retries.
pub async fn notify_with_id(ticker: &str, text: &str, alert_id: &str) -> bool {
    let (chat_ids, _) = select_recipients(get_chat_ids().await);
    let text_for_send = text.to_string();
    let send = Arc::new(move |chat_id: String| {
        let text = text_for_send.clone();
        async move { send_text(&chat_id, &text).await }
    });
    notify_with(&DELIVERY_TRACKER, ticker, alert_id, chat_ids, send).await
}

/// Sends a notification to all configured Telegram chat IDs.
pub async fn notify(ticker: &str, text: &str) -> bool {
    notify_with_id(ticker, text, text).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let now = DateTime::parse_from_rfc2822("Sun, 06 Nov 1994 08:49:37 GMT")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(parse_retry_after("2", now), Some(Duration::from_secs(2)));
        let http_date = (now + chrono::Duration::seconds(3)).to_rfc2822();
        assert_eq!(parse_retry_after(&http_date, now), Some(Duration::from_secs(3)));
    }

    #[test]
    fn zero_retry_after_uses_backoff() {
        let error = SendError::Status {
            status: StatusCode::TOO_MANY_REQUESTS,
            error_code: Some(429),
            retry_after: Some(Duration::ZERO),
        };
        assert_eq!(retry_delay(&error, 0), INITIAL_BACKOFF);
    }

    #[test]
    fn telegram_retry_after_accepts_fractional_seconds() {
        let response = serde_json::json!({"parameters": {"retry_after": 1.25}});
        assert_eq!(telegram_retry_after(&response), Some(Duration::from_millis(1250)));

        let response = serde_json::json!({"parameters": {"retry_after": 2}});
        assert_eq!(telegram_retry_after(&response), Some(Duration::from_secs(2)));
    }

    #[test]
    fn telegram_retry_after_rejects_invalid_values() {
        for value in [
            serde_json::json!(-0.5),
            serde_json::json!("NaN"),
            serde_json::json!("Infinity"),
            serde_json::json!(null),
        ] {
            let response = serde_json::json!({"parameters": {"retry_after": value}});
            assert_eq!(telegram_retry_after(&response), None);
        }

        assert_eq!(telegram_retry_after(&serde_json::json!({})), None);
        for seconds in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            assert_eq!(retry_after_duration(seconds), None);
        }
    }

    #[tokio::test]
    async fn telegram_retry_after_precedes_header_for_status_and_api_errors() {
        let body = r#"{"ok":false,"error_code":429,"parameters":{"retry_after":1.5},"description":"slow down"}"#;
        for status in [StatusCode::TOO_MANY_REQUESTS, StatusCode::OK] {
            let mut server = mockito::Server::new_async().await;
            let rate_limited = server
                .mock("POST", "/send")
                .with_status(usize::from(status.as_u16()))
                .with_header("retry-after", "1")
                .with_body(body)
                .expect(1)
                .create_async()
                .await;
            let success = server
                .mock("POST", "/send")
                .with_status(200)
                .with_body(r#"{"ok":true,"result":{"message_id":1}}"#)
                .expect(1)
                .create_async()
                .await;
            let url = format!("{}/send", server.url());
            let limiter = RateLimiter::new();
            let semaphore = Semaphore::new(1);
            let start = Instant::now();

            let result =
                send_text_with_retries(&reqwest::Client::new(), &url, "chat", "hello", &limiter, &semaphore).await;

            assert!(result.is_ok(), "send failed for {status}: {result:?}");
            assert!(
                start.elapsed() >= Duration::from_millis(1500),
                "JSON retry-after was not used for {status}"
            );
            rate_limited.assert_async().await;
            success.assert_async().await;
        }
    }

    #[tokio::test]
    async fn retry_backoff_releases_send_permit() {
        let mut server = mockito::Server::new_async().await;
        let rate_limited = server
            .mock("POST", "/send")
            .with_status(429)
            .with_header("retry-after", "60")
            .with_body(r#"{"ok":false,"error_code":429,"description":"slow down"}"#)
            .expect(1)
            .create_async()
            .await;
        let url = format!("{}/send", server.url());
        let semaphore = std::sync::Arc::new(Semaphore::new(1));
        let task_semaphore = semaphore.clone();
        let task_url = url.clone();
        let sender = tokio::spawn(async move {
            let limiter = RateLimiter::new();
            send_text_with_retries(
                &reqwest::Client::new(),
                &task_url,
                "chat",
                "hello",
                &limiter,
                &task_semaphore,
            )
            .await
        });

        let permit_during_backoff = async {
            while !rate_limited.matched_async().await {
                tokio::task::yield_now().await;
            }
            while semaphore.available_permits() == 0 {
                tokio::task::yield_now().await;
            }
            let permit = semaphore.acquire().await.expect("semaphore was closed");
            drop(permit);
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(5), permit_during_backoff)
                .await
                .is_ok(),
            "send permit remained held during retry backoff"
        );
        sender.abort();
        let _ = sender.await;
        rate_limited.assert_async().await;
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limiter_spaces_global_sends() {
        let limiter = RateLimiter::new();
        let start = Instant::now();
        limiter.wait("first").await;
        limiter.wait("second").await;
        assert!(start.elapsed() >= GLOBAL_SEND_INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limiter_releases_state_lock_while_waiting() {
        let limiter = std::sync::Arc::new(RateLimiter::new());
        limiter.state.lock().await.global_next = Instant::now() + Duration::from_secs(60);
        let task_limiter = limiter.clone();
        let waiter = tokio::spawn(async move { task_limiter.wait("chat").await });

        tokio::task::yield_now().await;
        assert!(
            limiter.state.try_lock().is_ok(),
            "rate limiter held its state lock across sleep"
        );

        waiter.abort();
        let _ = waiter.await;
    }

    #[tokio::test(start_paused = true)]
    async fn queued_send_does_not_reserve_a_slot_before_acquiring_its_permit() {
        let limiter = std::sync::Arc::new(RateLimiter::new());
        let semaphore = std::sync::Arc::new(Semaphore::new(0));
        let task_limiter = limiter.clone();
        let task_semaphore = semaphore.clone();
        let sender = tokio::spawn(async move {
            let client = reqwest::Client::new();
            send_text_with_retries(
                &client,
                "http://127.0.0.1:1/send",
                "chat",
                "hello",
                &task_limiter,
                &task_semaphore,
            )
            .await
        });

        tokio::task::yield_now().await;
        sender.abort();
        let _ = sender.await;
        assert!(
            limiter.state.lock().await.chats.is_empty(),
            "a task queued on the semaphore reserved a rate-limit slot"
        );
    }

    #[test]
    fn very_large_retry_after_delays_are_capped() {
        let now = Utc::now();
        assert_eq!(parse_retry_after("3600", now), Some(Duration::from_secs(5)));

        let response = serde_json::json!({"parameters": {"retry_after": 3600.0}});
        assert_eq!(telegram_retry_after(&response), Some(Duration::from_secs(5)));
        assert_eq!(retry_after_duration(f64::MAX), Some(Duration::from_secs(5)));
    }

    #[tokio::test]
    async fn partial_delivery_retries_only_failed_recipients() {
        let tracker = DeliveryTracker::default();
        let attempts = std::sync::Arc::new(std::sync::Mutex::new(HashMap::<String, usize>::new()));
        let sender = {
            let attempts = attempts.clone();
            std::sync::Arc::new(move |chat_id: String| {
                let attempts = attempts.clone();
                async move {
                    let attempt = {
                        let mut attempts = attempts.lock().unwrap();
                        let attempt = attempts.get(&chat_id).copied().unwrap_or(0);
                        attempts.insert(chat_id.clone(), attempt + 1);
                        attempt
                    };
                    if chat_id == "failed" && attempt == 0 {
                        Err(SendError::Task("injected failure".to_string()))
                    } else {
                        Ok(())
                    }
                }
            })
        };
        let recipients = || vec!["successful".to_string(), "failed".to_string()];

        assert!(!notify_with(&tracker, "bitcoin", "first alert", recipients(), sender.clone()).await);
        assert!(notify_with(&tracker, "bitcoin", "first alert", recipients(), sender.clone()).await);
        assert!(notify_with(&tracker, "bitcoin", "first alert", recipients(), sender).await);

        let attempts = attempts.lock().unwrap();
        assert_eq!(attempts.get("successful"), Some(&1));
        assert_eq!(attempts.get("failed"), Some(&2));
    }

    #[tokio::test]
    async fn different_alert_text_does_not_inherit_recipient_progress() {
        let tracker = DeliveryTracker::default();
        let attempts = std::sync::Arc::new(std::sync::Mutex::new(HashMap::<String, usize>::new()));
        let sender = {
            let attempts = attempts.clone();
            std::sync::Arc::new(move |chat_id: String| {
                let attempts = attempts.clone();
                async move {
                    let attempt = {
                        let mut attempts = attempts.lock().unwrap();
                        let attempt = attempts.get(&chat_id).copied().unwrap_or(0);
                        attempts.insert(chat_id.clone(), attempt + 1);
                        attempt
                    };
                    if chat_id == "failed" && attempt == 0 {
                        Err(SendError::Task("injected failure".to_string()))
                    } else {
                        Ok(())
                    }
                }
            })
        };
        let recipients = || vec!["successful".to_string(), "failed".to_string()];

        assert!(!notify_with(&tracker, "bitcoin", "first alert", recipients(), sender.clone()).await);
        assert!(notify_with(&tracker, "bitcoin", "second alert", recipients(), sender).await);

        let attempts = attempts.lock().unwrap();
        assert_eq!(attempts.get("successful"), Some(&2));
        assert_eq!(attempts.get("failed"), Some(&2));
    }

    #[test]
    fn get_updates_parser_requires_an_ok_array_envelope() {
        let valid = serde_json::json!({
            "ok": true,
            "result": [{"message": {"chat": {"id": 42}}}]
        });
        assert_eq!(parse_get_updates_chat_ids(&valid), Some(vec!["42".to_string()]));

        let invalid = [
            serde_json::json!({"ok": true}),
            serde_json::json!({"ok": true, "result": {}}),
            serde_json::json!({"ok": false, "result": []}),
            serde_json::json!({"result": []}),
        ];
        for response in invalid {
            assert_eq!(parse_get_updates_chat_ids(&response), None);
        }
    }

    #[tokio::test]
    async fn send_retries_transient_status_and_429_with_retry_after() {
        let mut server = mockito::Server::new_async().await;
        let transient = server
            .mock("POST", "/send")
            .with_status(500)
            .expect(1)
            .create_async()
            .await;
        let rate_limited = server
            .mock("POST", "/send")
            .with_status(429)
            .with_header("retry-after", "0")
            .expect(1)
            .create_async()
            .await;
        let success = server
            .mock("POST", "/send")
            .with_status(200)
            .with_body(r#"{"ok":true,"result":{"message_id":1}}"#)
            .expect(1)
            .create_async()
            .await;
        let url = format!("{}/send", server.url());
        let limiter = RateLimiter::new();
        let semaphore = Semaphore::new(1);

        let result = send_text_with_retries(&reqwest::Client::new(), &url, "chat", "hello", &limiter, &semaphore).await;

        assert!(result.is_ok(), "send failed: {result:?}");
        transient.assert_async().await;
        rate_limited.assert_async().await;
        success.assert_async().await;
    }

    #[tokio::test]
    async fn send_message_rejects_invalid_success_responses() {
        let cases = [
            (200, r#"{"ok":false,"error_code":400,"description":"bad chat"}"#),
            (200, "not json"),
            (204, ""),
            (200, r#"{"ok":true,"result":[]}"#),
        ];

        for (status, body) in cases {
            let mut server = mockito::Server::new_async().await;
            let mock = server
                .mock("POST", "/send")
                .with_status(status)
                .with_body(body)
                .expect(1)
                .create_async()
                .await;
            let url = format!("{}/send", server.url());

            let result = send_text_once(&reqwest::Client::new(), &url, "chat", "hello").await;

            assert!(result.is_err(), "status {status} body {body:?} was accepted");
            mock.assert_async().await;
        }
    }

    #[tokio::test]
    async fn send_message_retries_telegram_error_codes() {
        let mut server = mockito::Server::new_async().await;
        let rate_limited = server
            .mock("POST", "/send")
            .with_status(200)
            .with_body(r#"{"ok":false,"error_code":429,"description":"slow down"}"#)
            .expect(1)
            .create_async()
            .await;
        let success = server
            .mock("POST", "/send")
            .with_status(200)
            .with_body(r#"{"ok":true,"result":{"message_id":1}}"#)
            .expect(1)
            .create_async()
            .await;
        let url = format!("{}/send", server.url());
        let limiter = RateLimiter::new();
        let semaphore = Semaphore::new(1);

        let result = send_text_with_retries(&reqwest::Client::new(), &url, "chat", "hello", &limiter, &semaphore).await;

        assert!(result.is_ok(), "send failed: {result:?}");
        rate_limited.assert_async().await;
        success.assert_async().await;
    }
}
