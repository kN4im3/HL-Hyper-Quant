//! `hl-recorder`: record Hyperliquid market data into ClickHouse.

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;
use hl_client::InfoClient;
use hl_recorder::config::Config;

#[derive(Parser)]
#[command(name = "hl-recorder", version, about = "Record Hyperliquid market data into ClickHouse")]
struct Args {
    /// Path to the TOML config (see recorder.example.toml).
    #[arg(long, short, default_value = "recorder.toml")]
    config: PathBuf,
    /// Print the selected subscriptions and exit, without touching ClickHouse.
    #[arg(long)]
    plan: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,hl_client=info,hl_recorder=info".into()),
        )
        .init();

    let args = Args::parse();
    let cfg = Config::load(&args.config)?;
    let network = cfg.network()?;

    if args.plan {
        let subs = hl_recorder::app::plan(&InfoClient::new(network)?, &cfg).await?;
        for s in &subs {
            println!("{}", serde_json::to_string(s)?);
        }
        eprintln!("{} subscriptions on {network}", subs.len());
        return Ok(());
    }
    hl_recorder::app::run(cfg, network).await
}
