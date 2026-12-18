//! `hl-engine`: run a strategy (paper or live) or backtest it on Hyperliquid history.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};
use hl_client::nonce::now_ms;
use hl_client::{InfoClient, Network};
use hl_engine::alert::Telegram;
use hl_engine::config::Config;
use hl_engine::data::{fetch_bars, fetch_funding};
use hl_engine::runner::{RunOptions, run};
use hl_strategy::backtest::{self, BacktestConfig};
use hl_strategy::{Donchian, DonchianConfig};
use rust_decimal::Decimal;

#[derive(Parser)]
#[command(name = "hl-engine", version, about = "Hyperliquid strategy engine")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the engine from a config file (mode = paper | live).
    Run {
        #[arg(long, short, default_value = "engine.toml")]
        config: PathBuf,
        /// Required for live mode on mainnet.
        #[arg(long)]
        confirm_mainnet: bool,
        /// Stop after this many seconds.
        #[arg(long)]
        duration_secs: Option<u64>,
    },
    /// Send a test message to the Telegram chat in HL_TELEGRAM_BOT_TOKEN / HL_TELEGRAM_CHAT_ID.
    AlertTest,
    /// Check a config file and print what it resolves to.
    Check {
        #[arg(long, short, default_value = "engine.toml")]
        config: PathBuf,
    },
    /// Backtest the Donchian strategy on candle and funding history.
    Backtest {
        #[arg(long, default_value = "mainnet")]
        network: Network,
        #[arg(long)]
        coin: String,
        #[arg(long, default_value = "1h")]
        interval: String,
        #[arg(long, default_value_t = 180)]
        days: u64,
        #[arg(long, default_value_t = 20)]
        entry: usize,
        #[arg(long, default_value_t = 10)]
        exit: usize,
        #[arg(long)]
        long_only: bool,
        /// USD position at full exposure.
        #[arg(long, default_value = "1000")]
        notional: Decimal,
        #[arg(long, default_value = "10000")]
        equity: Decimal,
        /// Per-trade fee as a fraction (default: taker 4.5 bps).
        #[arg(long, default_value = "0.00045")]
        fee: Decimal,
        #[arg(long, default_value = "2")]
        slippage_bps: Decimal,
        /// Print every trade.
        #[arg(long)]
        trades: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,hl_client=info,hl_engine=info".into()),
        )
        .init();

    match Cli::parse().cmd {
        Cmd::Run { config, confirm_mainnet, duration_secs } => {
            let cfg = Config::load(&config)?;
            run(cfg, RunOptions { confirm_mainnet, duration: duration_secs.map(Duration::from_secs) }).await
        }
        Cmd::AlertTest => {
            let tg = Telegram::from_env()?;
            let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build()?;
            tg.send(&http, "✅ hl-engine test alert: alerts reach this chat.")
                .await
                .map_err(|e| anyhow::anyhow!("sending the test alert failed: {e}"))?;
            println!("test alert sent");
            Ok(())
        }
        Cmd::Check { config } => {
            let cfg = Config::load(&config)?;
            println!("{cfg:#?}");
            Ok(())
        }
        Cmd::Backtest {
            network,
            coin,
            interval,
            days,
            entry,
            exit,
            long_only,
            notional,
            equity,
            fee,
            slippage_bps,
            trades,
        } => {
            let info = InfoClient::new(network)?;
            let end = now_ms();
            let start = end.saturating_sub(days * 86_400_000);
            let bars = fetch_bars(&info, &coin, &interval, start, end).await?;
            let bars: Vec<_> = bars.into_iter().filter(|b| b.is_closed(end)).collect();
            let funding = fetch_funding(&info, &coin, start, end).await?;
            eprintln!("{coin} {interval}: {} bars, {} funding points", bars.len(), funding.len());
            if let Some(first) = bars.first() {
                if first.open_time > start + 86_400_000 {
                    let got = (end - first.open_time) / 86_400_000;
                    eprintln!(
                        "note: the API serves only the latest 5000 candles: got {got} of {days} days; use a longer interval for more history"
                    );
                }
            }
            let mut strat = Donchian::new(
                "backtest",
                DonchianConfig { entry_period: entry, exit_period: exit, allow_short: !long_only },
            );
            let report = backtest::run(
                &mut strat,
                &bars,
                &funding,
                &BacktestConfig { initial_equity: equity, notional, fee_rate: fee, slippage_bps },
            );
            if trades {
                for t in &report.trades {
                    println!("{}", serde_json::to_string(t)?);
                }
            }
            let mut summary = serde_json::to_value(&report)?;
            if let Some(o) = summary.as_object_mut() {
                o.remove("trades");
                o.insert("trade_count".into(), report.trades.len().into());
            }
            println!("{}", serde_json::to_string_pretty(&summary)?);
            Ok(())
        }
    }
}
