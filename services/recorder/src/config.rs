//! Recorder configuration (TOML). See `recorder.example.toml`.

use std::path::Path;

use anyhow::{Context, Result, bail};
use hl_client::Network;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_network")]
    pub network: String,
    pub clickhouse: ClickHouseConfig,
    pub markets: Vec<MarketSelection>,
    #[serde(default)]
    pub poll: PollConfig,
    #[serde(default)]
    pub ws: WsSettings,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClickHouseConfig {
    pub url: String,
    #[serde(default = "default_database")]
    pub database: String,
    #[serde(default = "default_user")]
    pub user: String,
    /// Prefer the `CLICKHOUSE_PASSWORD` environment variable, which overrides this.
    #[serde(default)]
    pub password: Option<String>,
    /// Insert when this many rows are buffered for a table…
    #[serde(default = "default_batch_rows")]
    pub batch_rows: usize,
    /// …or when the oldest buffered row is this old.
    #[serde(default = "default_flush_interval_ms")]
    pub flush_interval_ms: u64,
    /// While ClickHouse is unreachable rows are kept in memory up to this many per table;
    /// beyond that the oldest rows are dropped (and counted).
    #[serde(default = "default_max_buffer_rows")]
    pub max_buffer_rows: usize,
}

/// Which markets of one DEX to record, and which channels.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketSelection {
    /// `""` = default DEX, otherwise a HIP-3 DEX name such as `xyz`.
    #[serde(default)]
    pub dex: String,
    /// Explicit coins. For HIP-3 the `dex:` prefix is optional (`NVDA` = `xyz:NVDA`).
    #[serde(default)]
    pub coins: Vec<String>,
    /// Add the N most traded markets (24h notional) at start-up.
    #[serde(default)]
    pub top_by_volume: Option<usize>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default = "default_channels")]
    pub channels: Vec<ChannelKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelKind {
    Trades,
    Book,
    Bbo,
    Ctx,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PollConfig {
    /// Snapshot every market's context (all coins, not only recorded ones) this often; 0 disables.
    #[serde(default = "default_poll_secs")]
    pub interval_secs: u64,
    /// DEXs to poll; defaults to the DEXs listed in `markets`.
    #[serde(default)]
    pub dexs: Option<Vec<String>>,
}

impl Default for PollConfig {
    fn default() -> Self {
        Self { interval_secs: default_poll_secs(), dexs: None }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WsSettings {
    /// Subscriptions per WebSocket connection; more subscriptions open more connections.
    #[serde(default = "default_subs_per_conn")]
    pub subscriptions_per_connection: usize,
    /// Levels per side kept from each book snapshot.
    #[serde(default = "default_book_depth")]
    pub book_depth: usize,
}

impl Default for WsSettings {
    fn default() -> Self {
        Self { subscriptions_per_connection: default_subs_per_conn(), book_depth: default_book_depth() }
    }
}

fn default_network() -> String {
    "mainnet".into()
}
fn default_database() -> String {
    "hl".into()
}
fn default_user() -> String {
    "default".into()
}
fn default_batch_rows() -> usize {
    5_000
}
fn default_flush_interval_ms() -> u64 {
    1_000
}
fn default_max_buffer_rows() -> usize {
    2_000_000
}
fn default_channels() -> Vec<ChannelKind> {
    vec![ChannelKind::Trades, ChannelKind::Book, ChannelKind::Bbo, ChannelKind::Ctx]
}
fn default_poll_secs() -> u64 {
    10
}
fn default_subs_per_conn() -> usize {
    100
}
fn default_book_depth() -> usize {
    20
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut cfg: Config = toml::from_str(text)?;
        if let Ok(pw) = std::env::var("CLICKHOUSE_PASSWORD") {
            cfg.clickhouse.password = Some(pw);
        }
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        self.network()?;
        if !self.clickhouse.database.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!("clickhouse.database may only contain letters, digits and '_'");
        }
        if self.clickhouse.batch_rows == 0 || self.clickhouse.max_buffer_rows < self.clickhouse.batch_rows {
            bail!("need 0 < clickhouse.batch_rows <= clickhouse.max_buffer_rows");
        }
        if self.markets.is_empty() {
            bail!("no [[markets]] configured");
        }
        for m in &self.markets {
            if m.coins.is_empty() && m.top_by_volume.is_none() {
                bail!("markets for dex {:?}: set `coins` and/or `top_by_volume`", m.dex);
            }
            if m.channels.is_empty() {
                bail!("markets for dex {:?}: `channels` is empty", m.dex);
            }
        }
        if self.ws.subscriptions_per_connection == 0 {
            bail!("ws.subscriptions_per_connection must be > 0");
        }
        Ok(())
    }

    pub fn network(&self) -> Result<Network> {
        Ok(self.network.parse()?)
    }

    /// DEXs to poll: `poll.dexs`, else every DEX in `markets` (deduplicated, in order).
    pub fn poll_dexs(&self) -> Vec<String> {
        if let Some(d) = &self.poll.dexs {
            return d.clone();
        }
        let mut out: Vec<String> = Vec::new();
        for m in &self.markets {
            if !out.contains(&m.dex) {
                out.push(m.dex.clone());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses() {
        let cfg = Config::parse(include_str!("../recorder.example.toml")).unwrap();
        assert_eq!(cfg.network().unwrap(), Network::Mainnet);
        assert_eq!(cfg.poll_dexs(), vec!["".to_string(), "xyz".to_string()]);
        assert!(cfg.markets.iter().any(|m| m.dex == "xyz" && m.top_by_volume.is_some()));
    }

    #[test]
    fn rejects_bad_configs() {
        let base = "[clickhouse]\nurl = \"http://localhost:8123\"\n";
        assert!(Config::parse(base).is_err(), "markets missing");
        assert!(Config::parse(&format!("{base}[[markets]]\ndex = \"xyz\"\n")).is_err(), "no coins");
        assert!(Config::parse(&format!("{base}[[markets]]\ncoins = [\"BTC\"]\nchannels = [\"nope\"]\n")).is_err());
        let ok = Config::parse(&format!("{base}[[markets]]\ncoins = [\"BTC\"]\n")).unwrap();
        assert_eq!(ok.markets[0].channels, default_channels());
        assert_eq!(ok.clickhouse.database, "hl");
    }
}
