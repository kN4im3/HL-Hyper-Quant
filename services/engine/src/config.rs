//! Engine configuration (TOML). See `engine.example.toml`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hl_client::Network;
use hl_oms::executor::ExecConfig;
use hl_oms::risk::RiskConfig;
use hl_strategy::{Donchian, DonchianConfig, Strategy};

pub use crate::alert::AlertConfig;
use rust_decimal::Decimal;
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Real market data, simulated fills. No key needed.
    Paper,
    /// Real orders with the agent key in `HL_SECRET_KEY`.
    Live,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KillPolicy {
    /// Cancel orders and place nothing more: positions stay as they are, including any fill
    /// that raced the cancel.
    CancelOnly,
    /// Cancel orders and close all positions (reduce-only).
    Flatten,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Engine name: tags client order ids, so keep it stable across restarts and unique per account.
    pub name: String,
    pub network: String,
    pub mode: Mode,
    /// Audit log and kill file live here.
    #[serde(default = "d_state_dir")]
    pub state_dir: PathBuf,
    #[serde(default = "d_kill_policy")]
    pub kill_policy: KillPolicy,
    /// At startup the strategy is replayed over history and may already be in a trend. `false`
    /// (default): a market where the account does not already hold that direction waits for
    /// the strategy's next signal instead of entering mid-trend; a position that matches is
    /// kept (a restart). `true`: follow the replayed direction at once, as a backtest would.
    #[serde(default)]
    pub enter_mid_trend: bool,
    pub markets: Vec<MarketConfig>,
    pub strategy: StrategyConfig,
    pub risk: RiskConfig,
    #[serde(default)]
    pub exec: ExecConfig,
    #[serde(default)]
    pub paper: PaperConfig,
    #[serde(default)]
    pub timing: Timing,
    #[serde(default)]
    pub alerts: AlertConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketConfig {
    /// `BTC`, or a HIP-3 market such as `xyz:NVDA`.
    pub coin: String,
    /// Bar interval: `1m`, `15m`, `1h`, `4h`, `1d`, …
    pub interval: String,
    /// Position size in USD at full exposure (exposure 1 or −1).
    pub notional: Decimal,
    /// Live mode: set this leverage at startup (cross unless the market is isolated-only).
    #[serde(default)]
    pub leverage: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StrategyConfig {
    Donchian {
        #[serde(default = "d_entry")]
        entry_period: usize,
        #[serde(default = "d_exit")]
        exit_period: usize,
        #[serde(default = "d_true")]
        allow_short: bool,
    },
}

impl StrategyConfig {
    pub fn build(&self, name: &str) -> Box<dyn Strategy> {
        match *self {
            StrategyConfig::Donchian { entry_period, exit_period, allow_short } => {
                Box::new(Donchian::new(name, DonchianConfig { entry_period, exit_period, allow_short }))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaperConfig {
    pub initial_equity: Decimal,
    /// Fractions: 0.00015 = 1.5 bps (Hyperliquid base tier maker), 0.00045 = 4.5 bps taker.
    pub maker_fee: Decimal,
    pub taker_fee: Decimal,
}

impl Default for PaperConfig {
    fn default() -> Self {
        Self { initial_equity: Decimal::from(10_000), maker_fee: Decimal::new(15, 5), taker_fee: Decimal::new(45, 5) }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Timing {
    pub tick_ms: u64,
    pub reconcile_secs: u64,
    /// Push the dead-man switch this often…
    pub heartbeat_secs: u64,
    /// …to this far ahead. If the engine dies, all orders are cancelled after at most this long.
    pub dead_man_secs: u64,
    pub status_secs: u64,
    /// A just-sent order missing from a snapshot is given this long before it is written off.
    pub reconcile_grace_ms: u64,
    /// Wait this long after a bar closes before fetching it.
    pub bar_delay_ms: u64,
    /// After a risk rejection, leave the coin alone this long.
    pub reject_backoff_ms: u64,
    /// A tick stops starting exchange requests once it has run this long; the markets it did
    /// not reach go first next tick. Each request can take up to the client's 10 s timeout, so
    /// a tick lasts at most about this plus 10 s, however many markets there are: heartbeats,
    /// fills and shutdown are never held up for long.
    pub tick_budget_ms: u64,
    /// Closed bars replayed through each strategy at startup (at least its warmup). A strategy's
    /// direction depends on its last entry or exit, which can lie far back: a long entered weeks
    /// ago and still open must come back as long after a restart, not flat (which would close
    /// it). At most 5000, the most the exchange serves.
    pub history_bars: u64,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            tick_ms: 1_000,
            reconcile_secs: 30,
            heartbeat_secs: 20,
            dead_man_secs: 90,
            status_secs: 60,
            reconcile_grace_ms: 15_000,
            bar_delay_ms: 3_000,
            reject_backoff_ms: 30_000,
            tick_budget_ms: 3_000,
            history_bars: 1_000,
        }
    }
}

fn d_state_dir() -> PathBuf {
    PathBuf::from("var/engine")
}
fn d_kill_policy() -> KillPolicy {
    KillPolicy::Flatten
}
fn d_entry() -> usize {
    20
}
fn d_exit() -> usize {
    10
}
fn d_true() -> bool {
    true
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            bail!("name must not be empty");
        }
        if self.markets.is_empty() {
            bail!("no markets configured");
        }
        for m in &self.markets {
            if hl_strategy::bar::interval_ms(&m.interval).is_none() {
                bail!("{}: bad interval {:?}", m.coin, m.interval);
            }
            if m.notional <= Decimal::ZERO {
                bail!("{}: notional must be positive", m.coin);
            }
            if m.notional > self.risk.max_position_notional {
                bail!("{}: notional {} exceeds risk.max_position_notional", m.coin, m.notional);
            }
            // Entries and the opening half of a reversal are single orders of up to `notional`,
            // plus a closing remainder below `exec.min_order_notional` folded into the opening.
            if m.notional + self.exec.min_order_notional > self.risk.max_order_notional {
                bail!(
                    "{}: notional {} + exec.min_order_notional {} exceeds risk.max_order_notional {}",
                    m.coin,
                    m.notional,
                    self.exec.min_order_notional,
                    self.risk.max_order_notional
                );
            }
        }
        let mut coins: Vec<&str> = self.markets.iter().map(|m| m.coin.as_str()).collect();
        coins.sort_unstable();
        if coins.windows(2).any(|w| w[0] == w[1]) {
            bail!("a coin is listed twice in markets");
        }
        if self.timing.dead_man_secs < 10 || self.timing.heartbeat_secs * 2 > self.timing.dead_man_secs {
            bail!("timing: dead_man_secs must be ≥ 10 and at least twice heartbeat_secs");
        }
        if self.timing.tick_budget_ms > self.timing.heartbeat_secs * 1000 {
            bail!("timing: tick_budget_ms must not exceed heartbeat_secs");
        }
        if self.timing.history_bars > 5_000 {
            bail!("timing: history_bars must be ≤ 5000 (the exchange serves only the latest 5000 candles)");
        }
        Ok(())
    }

    pub fn network(&self) -> Result<Network> {
        self.network.parse().map_err(|e| anyhow::anyhow!("network: {e}"))
    }

    /// HIP-3 DEXs referenced by the markets (`xyz` for `xyz:NVDA`).
    pub fn hip3_dexs(&self) -> Vec<String> {
        let mut v: Vec<String> =
            self.markets.iter().filter_map(|m| m.coin.split_once(':').map(|(d, _)| d.to_owned())).collect();
        v.sort();
        v.dedup();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("engine.example.toml");
        let cfg = Config::load(&path).unwrap();
        assert_eq!(cfg.mode, Mode::Paper);
        assert_eq!(cfg.hip3_dexs(), ["xyz"]);
        assert!(cfg.network().is_ok());
    }
}
