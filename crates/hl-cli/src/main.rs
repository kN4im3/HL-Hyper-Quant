//! `hl`: command-line tool for Hyperliquid.
//!
//! Read-only commands need no key. Signed commands read the agent key from `HL_SECRET_KEY`
//! and default to testnet; mainnet requires `--network mainnet --confirm-mainnet`.

mod fmt;
mod market;
mod trade;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use hl_client::{Address, Network, PrivateKeySigner};

#[derive(Parser)]
#[command(name = "hl", version, about = "Hyperliquid CLI: market scan, books, account and test orders")]
struct Cli {
    /// testnet or mainnet.
    #[arg(long, global = true, env = "HL_NETWORK", default_value = "testnet")]
    network: Network,

    /// Required for every signed action on mainnet.
    #[arg(long, global = true)]
    confirm_mainnet: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List perp DEXs (default + HIP-3 builder DEXs).
    Dexs,
    /// Scan perp markets on one DEX: price, premium, funding, open interest, volume.
    Markets {
        /// HIP-3 DEX name (e.g. xyz); empty for the default DEX.
        #[arg(long, default_value = "")]
        dex: String,
        #[arg(long, value_enum, default_value_t = SortKey::Volume)]
        sort: SortKey,
        /// Show at most this many rows (0 = all).
        #[arg(long, default_value_t = 40)]
        limit: usize,
        /// Print JSON lines instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// L2 order book snapshot.
    Book {
        /// Coin, e.g. BTC or xyz:NVDA.
        coin: String,
        #[arg(long, default_value_t = 10)]
        depth: usize,
    },
    /// Stream a WebSocket channel until Ctrl-C.
    Watch {
        coin: String,
        #[arg(long, value_enum, default_value_t = Channel::Bbo)]
        channel: Channel,
    },
    /// Positions, margin and open orders. Uses HL_ACCOUNT_ADDRESS, else the key's address.
    Account {
        #[arg(long, default_value = "")]
        dex: String,
    },
    /// Place a limit order. Price and size must already be on a valid tick / lot.
    Order {
        coin: String,
        side: OrderSide,
        #[arg(long)]
        sz: String,
        #[arg(long)]
        px: String,
        #[arg(long, value_enum, default_value_t = TifArg::Alo)]
        tif: TifArg,
        #[arg(long)]
        reduce_only: bool,
        /// Client order id (0x + 32 hex). Random if omitted.
        #[arg(long)]
        cloid: Option<String>,
    },
    /// Cancel one order by exchange id or client id.
    Cancel {
        coin: String,
        #[arg(long, conflicts_with = "cloid", required_unless_present = "cloid")]
        oid: Option<u64>,
        #[arg(long)]
        cloid: Option<String>,
    },
    /// Dead-man switch: cancel all orders after N seconds (>= 5), or clear it.
    ScheduleCancel {
        #[arg(conflicts_with = "clear", required_unless_present = "clear")]
        seconds: Option<u64>,
        #[arg(long)]
        clear: bool,
    },
    /// Set leverage for a coin.
    Leverage {
        coin: String,
        leverage: u32,
        /// Isolated margin (HIP-3 markets are usually isolated-only).
        #[arg(long)]
        isolated: bool,
    },
    /// Create a new agent (API) wallet and approve it. HL_SECRET_KEY must be the MAIN wallet key.
    ApproveAgent {
        #[arg(long)]
        name: String,
        /// File to write the new agent key to (created with mode 0600, never overwritten).
        #[arg(long)]
        out: std::path::PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum SortKey {
    Volume,
    Oi,
    Funding,
    Premium,
    Name,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Channel {
    Bbo,
    Book,
    Trades,
    Ctx,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum OrderSide {
    Buy,
    Sell,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum TifArg {
    /// Post-only.
    Alo,
    Gtc,
    Ioc,
}

pub struct Ctx {
    pub network: Network,
    confirm_mainnet: bool,
}

impl Ctx {
    /// Agent key from `HL_SECRET_KEY`, refusing mainnet without `--confirm-mainnet`.
    pub fn signer(&self) -> Result<PrivateKeySigner> {
        if self.network.is_mainnet() && !self.confirm_mainnet {
            bail!("refusing to sign on mainnet without --confirm-mainnet");
        }
        let key = std::env::var("HL_SECRET_KEY").context("HL_SECRET_KEY is not set")?;
        Ok(PrivateKeySigner::from_hex(&key)?)
    }

    /// Sub-account / vault to trade for, from `HL_VAULT_ADDRESS`.
    pub fn vault(&self) -> Result<Option<Address>> {
        match std::env::var("HL_VAULT_ADDRESS") {
            Ok(v) if !v.trim().is_empty() => Ok(Some(v.trim().parse()?)),
            _ => Ok(None),
        }
    }

    /// Account to query: `HL_VAULT_ADDRESS`, else `HL_ACCOUNT_ADDRESS`, else the key's address.
    pub fn account(&self) -> Result<Address> {
        if let Some(v) = self.vault()? {
            return Ok(v);
        }
        if let Ok(a) = std::env::var("HL_ACCOUNT_ADDRESS") {
            if !a.trim().is_empty() {
                return Ok(a.trim().parse()?);
            }
        }
        let key = std::env::var("HL_SECRET_KEY").context("set HL_ACCOUNT_ADDRESS (or HL_SECRET_KEY)")?;
        Ok(PrivateKeySigner::from_hex(&key)?.address())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn,hl_client=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let ctx = Ctx { network: cli.network, confirm_mainnet: cli.confirm_mainnet };

    match cli.command {
        Command::Dexs => market::dexs(&ctx).await,
        Command::Markets { dex, sort, limit, json } => market::markets(&ctx, &dex, sort, limit, json).await,
        Command::Book { coin, depth } => market::book(&ctx, &coin, depth).await,
        Command::Watch { coin, channel } => market::watch(&ctx, &coin, channel).await,
        Command::Account { dex } => trade::account(&ctx, &dex).await,
        Command::Order { coin, side, sz, px, tif, reduce_only, cloid } => {
            trade::order(&ctx, &coin, side, &sz, &px, tif, reduce_only, cloid.as_deref()).await
        }
        Command::Cancel { coin, oid, cloid } => trade::cancel(&ctx, &coin, oid, cloid.as_deref()).await,
        Command::ScheduleCancel { seconds, clear } => {
            trade::schedule_cancel(&ctx, if clear { None } else { seconds }).await
        }
        Command::Leverage { coin, leverage, isolated } => trade::leverage(&ctx, &coin, leverage, isolated).await,
        Command::ApproveAgent { name, out } => trade::approve_agent(&ctx, &name, &out).await,
    }
}
