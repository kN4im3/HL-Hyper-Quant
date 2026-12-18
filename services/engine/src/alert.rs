//! Alerts to a person: kill switch, failures, transfers, start and stop.
//!
//! [`Alerts`] is a cheap handle the engine calls without waiting: it throttles repeats of the
//! same alert and queues the text for a background task that sends it to Telegram. Without
//! Telegram configured the handle does nothing (the same events are in the log either way).
//!
//! The bot token is a secret: it comes from the environment, and it is part of every request
//! URL, so errors are logged without their URL.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

/// Telegram rejects longer messages.
const MAX_LEN: usize = 4000;
const SEND_ATTEMPTS: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    /// Never throttled.
    Critical,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AlertConfig {
    /// Send alerts to Telegram. Needs `HL_TELEGRAM_BOT_TOKEN` and `HL_TELEGRAM_CHAT_ID` in the
    /// environment (or `.env`); the engine refuses to start without them.
    pub telegram: bool,
    /// The same alert (same kind, same coin) at most this often; repeats in between are counted.
    pub min_interval_secs: u64,
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self { telegram: false, min_interval_secs: 300 }
    }
}

#[derive(Clone, Default)]
pub struct Alerts {
    inner: Option<Arc<Inner>>,
}

struct Inner {
    tx: mpsc::UnboundedSender<String>,
    prefix: String,
    min_interval_ms: u64,
    last: Mutex<HashMap<String, Throttle>>,
}

struct Throttle {
    sent_ms: u64,
    suppressed: u32,
}

impl Alerts {
    /// Drops every alert.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Alerts tagged with `prefix` (engine name, network, mode), delivered on the receiver.
    pub fn new(prefix: impl Into<String>, min_interval_ms: u64) -> (Self, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = Inner { tx, prefix: prefix.into(), min_interval_ms, last: Mutex::new(HashMap::new()) };
        (Self { inner: Some(Arc::new(inner)) }, rx)
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Queue an alert. `key` groups repeats for throttling, e.g. `reject:BTC:StaleQuote`.
    pub fn send(&self, now: u64, level: Level, key: &str, text: &str) {
        let Some(inner) = &self.inner else { return };
        let mut last = inner.last.lock().unwrap_or_else(|e| e.into_inner());
        let mut note = String::new();
        if let Some(t) = last.get_mut(key) {
            if level != Level::Critical && now.saturating_sub(t.sent_ms) < inner.min_interval_ms {
                t.suppressed += 1;
                return;
            }
            if t.suppressed > 0 {
                note = format!("\n(+{} more like this since the last one)", t.suppressed);
            }
        }
        last.insert(key.to_owned(), Throttle { sent_ms: now, suppressed: 0 });
        let icon = match level {
            Level::Info => "ℹ️",
            Level::Warn => "⚠️",
            Level::Critical => "🚨",
        };
        let mut msg = format!("{icon} [{}] {text}{note}", inner.prefix);
        if msg.len() > MAX_LEN {
            let mut cut = MAX_LEN;
            while !msg.is_char_boundary(cut) {
                cut -= 1;
            }
            msg.truncate(cut);
            msg.push('…');
        }
        let _ = inner.tx.send(msg);
    }
}

/// A Telegram bot and the chat it posts to.
#[derive(Clone)]
pub struct Telegram {
    token: String,
    chat_id: String,
    api_url: String,
}

impl std::fmt::Debug for Telegram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Telegram").field("chat_id", &self.chat_id).field("token", &"<redacted>").finish()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SendError {
    /// Telegram asked to wait this many seconds.
    RetryAfter(u64),
    /// Worth trying again (network, server error).
    Transient(String),
    /// Will not work by retrying (bad token, unknown chat, malformed message).
    Permanent(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::RetryAfter(s) => write!(f, "rate limited, retry after {s} s"),
            SendError::Transient(e) | SendError::Permanent(e) => f.write_str(e),
        }
    }
}

impl Telegram {
    pub fn new(token: impl Into<String>, chat_id: impl Into<String>, api_url: impl Into<String>) -> Self {
        Self { token: token.into(), chat_id: chat_id.into(), api_url: api_url.into() }
    }

    /// From `HL_TELEGRAM_BOT_TOKEN` and `HL_TELEGRAM_CHAT_ID`.
    pub fn from_env() -> Result<Self> {
        let var = |name: &str| {
            std::env::var(name).ok().filter(|v| !v.trim().is_empty()).with_context(|| format!("{name} is not set"))
        };
        Ok(Self::new(
            var("HL_TELEGRAM_BOT_TOKEN")?.trim(),
            var("HL_TELEGRAM_CHAT_ID")?.trim(),
            "https://api.telegram.org",
        ))
    }

    pub async fn send(&self, http: &reqwest::Client, text: &str) -> Result<(), SendError> {
        let url = format!("{}/bot{}/sendMessage", self.api_url, self.token);
        let body = json!({"chat_id": self.chat_id, "text": text, "disable_web_page_preview": true});
        // `without_url`: the URL holds the token.
        let resp =
            http.post(&url).json(&body).send().await.map_err(|e| SendError::Transient(e.without_url().to_string()))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        let answer: serde_json::Value = resp.json().await.unwrap_or_default();
        let description = answer["description"].as_str().unwrap_or("no description").to_owned();
        if status.as_u16() == 429 {
            return Err(SendError::RetryAfter(answer["parameters"]["retry_after"].as_u64().unwrap_or(5)));
        }
        let e = format!("HTTP {}: {description}", status.as_u16());
        Err(if status.is_server_error() { SendError::Transient(e) } else { SendError::Permanent(e) })
    }
}

/// Deliver queued alerts until every [`Alerts`] handle is dropped and the queue is empty.
pub fn spawn_sender(tg: Telegram, http: reqwest::Client, mut rx: mpsc::UnboundedReceiver<String>) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            for attempt in 1..=SEND_ATTEMPTS {
                let wait = match tg.send(&http, &text).await {
                    Ok(()) => break,
                    Err(SendError::Permanent(e)) => {
                        error!(error = %e, "Telegram rejected an alert; check HL_TELEGRAM_BOT_TOKEN / HL_TELEGRAM_CHAT_ID");
                        break;
                    }
                    Err(SendError::RetryAfter(s)) => Duration::from_secs(s.min(60)),
                    Err(SendError::Transient(e)) => {
                        warn!(error = %e, attempt, "sending alert failed");
                        Duration::from_secs(1 << attempt)
                    }
                };
                if attempt == SEND_ATTEMPTS {
                    error!(alert = %text, "alert not delivered");
                } else {
                    tokio::time::sleep(wait).await;
                }
            }
        }
    })
}

/// The alert handle for a config, plus the task delivering its alerts (if any).
pub fn from_config(cfg: &AlertConfig, prefix: String) -> Result<(Alerts, Option<JoinHandle<()>>)> {
    if !cfg.telegram {
        return Ok((Alerts::disabled(), None));
    }
    let tg = Telegram::from_env().context("alerts.telegram is on")?;
    let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build()?;
    let (alerts, rx) = Alerts::new(prefix, cfg.min_interval_secs * 1000);
    info!("alerts go to Telegram");
    Ok((alerts, Some(spawn_sender(tg, http, rx))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_are_throttled_and_counted_but_critical_always_goes_out() {
        let (a, mut rx) = Alerts::new("test", 60_000);
        a.send(0, Level::Warn, "reject:BTC", "first");
        a.send(1_000, Level::Warn, "reject:BTC", "again");
        a.send(2_000, Level::Warn, "reject:ETH", "other coin");
        a.send(3_000, Level::Warn, "reject:BTC", "again");
        a.send(61_000, Level::Warn, "reject:BTC", "later");
        a.send(62_000, Level::Critical, "kill", "kill");
        a.send(62_001, Level::Critical, "kill", "kill again");
        let got: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(
            got,
            [
                "⚠️ [test] first",
                "⚠️ [test] other coin",
                "⚠️ [test] later\n(+2 more like this since the last one)",
                "🚨 [test] kill",
                "🚨 [test] kill again",
            ]
        );
    }

    #[test]
    fn long_alerts_are_cut_to_what_telegram_takes() {
        let (a, mut rx) = Alerts::new("test", 0);
        a.send(0, Level::Info, "k", &"é".repeat(5000));
        let msg = rx.try_recv().unwrap();
        assert!(msg.len() <= MAX_LEN + '…'.len_utf8() && msg.ends_with('…'));
    }

    #[test]
    fn disabled_alerts_do_nothing_and_the_token_never_prints() {
        Alerts::disabled().send(0, Level::Critical, "k", "dropped");
        let tg = Telegram::new("123:SECRET", "42", "http://x");
        assert!(!format!("{tg:?}").contains("SECRET"));
    }
}
