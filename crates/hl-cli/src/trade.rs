//! Account and signed commands.

use std::io::Write;
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use hl_client::nonce::now_ms;
use hl_client::types::exchange::{ActionStatus, OrderRequest, Tif};
use hl_client::{AssetInfo, Cloid, Decimal, ExchangeClient, InfoClient, PrivateKeySigner, Universe};

use crate::fmt::compact;
use crate::{Ctx, OrderSide, TifArg};

/// Exchange minimum order value in USD.
const MIN_ORDER_NOTIONAL: u32 = 10;

async fn resolve(info: &InfoClient, coin: &str) -> Result<AssetInfo> {
    let hip3: Vec<&str> = coin.split_once(':').map(|(dex, _)| vec![dex]).unwrap_or_default();
    let spot = coin.contains('/') || coin.starts_with('@');
    let universe = Universe::load(info, &hip3, spot).await?;
    Ok(universe.get(coin)?.clone())
}

fn exchange(ctx: &Ctx) -> Result<ExchangeClient> {
    let signer = ctx.signer()?;
    let vault = ctx.vault()?;
    eprintln!(
        "signer {}{} on {}",
        signer.address(),
        vault.map(|v| format!(" for vault/sub-account {v}")).unwrap_or_default(),
        ctx.network
    );
    Ok(ExchangeClient::new(ctx.network, signer, vault)?)
}

fn print_statuses(statuses: &[ActionStatus]) {
    for s in statuses {
        match s {
            ActionStatus::Resting { oid, cloid } => println!("resting oid={oid} cloid={}", opt(cloid)),
            ActionStatus::Filled { oid, total_sz, avg_px, cloid } => {
                println!("filled oid={oid} sz={total_sz} avg_px={avg_px} cloid={}", opt(cloid))
            }
            ActionStatus::Error(e) => println!("ERROR: {e}"),
            other => println!("{other:?}"),
        }
    }
}

fn opt(c: &Option<Cloid>) -> String {
    c.map(|c| c.to_string()).unwrap_or_else(|| "-".into())
}

pub async fn account(ctx: &Ctx, dex: &str) -> Result<()> {
    let info = InfoClient::new(ctx.network)?;
    let user = ctx.account()?;
    let state = info.clearinghouse_state(user, dex).await?;
    let orders = info.open_orders(user, dex).await?;

    let m = &state.margin_summary;
    println!("account {user} on {} (dex {dex:?})", ctx.network);
    println!(
        "value {}  margin used {}  notional {}  withdrawable {}",
        m.account_value, m.total_margin_used, m.total_ntl_pos, state.withdrawable
    );
    if state.asset_positions.is_empty() {
        println!("\nno positions");
    } else {
        println!(
            "\n{:<16} {:>12} {:>12} {:>12} {:>12} {:>12} {:>10}",
            "COIN", "SIZE", "ENTRY", "LIQ", "VALUE", "UPNL", "LEVERAGE"
        );
        for p in state.asset_positions.iter().map(|a| &a.position) {
            let lev = match &p.leverage {
                hl_client::types::info::Leverage::Cross { value } => format!("{value}x cross"),
                hl_client::types::info::Leverage::Isolated { value, .. } => format!("{value}x iso"),
            };
            println!(
                "{:<16} {:>12} {:>12} {:>12} {:>12} {:>12} {:>10}",
                p.coin,
                p.szi,
                p.entry_px.map(|x| x.to_string()).unwrap_or_default(),
                p.liquidation_px.map(|x| x.to_string()).unwrap_or_default(),
                compact(p.position_value),
                p.unrealized_pnl.round_dp(2),
                lev
            );
        }
    }
    if orders.is_empty() {
        println!("\nno open orders");
    } else {
        println!("\n{:<16} {:>5} {:>12} {:>12} {:>14} CLOID", "COIN", "SIDE", "PRICE", "SIZE", "OID");
        for o in &orders {
            println!("{:<16} {:>5?} {:>12} {:>12} {:>14} {}", o.coin, o.side, o.limit_px, o.sz, o.oid, opt(&o.cloid));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn order(
    ctx: &Ctx,
    coin: &str,
    side: OrderSide,
    sz: &str,
    px: &str,
    tif: TifArg,
    reduce_only: bool,
    cloid: Option<&str>,
) -> Result<()> {
    let exchange = exchange(ctx)?;
    let info = InfoClient::new(ctx.network)?;
    let asset = resolve(&info, coin).await?;

    let px = Decimal::from_str(px).context("invalid --px")?;
    let sz = Decimal::from_str(sz).context("invalid --sz")?;
    // Refuse rather than silently round: a rounded price can be a different trade.
    if asset.round_px(px) != px.normalize() {
        bail!(
            "price {px} is not a valid tick for {coin} (szDecimals {}); nearest valid: {}",
            asset.sz_decimals,
            asset.round_px(px)
        );
    }
    if asset.round_sz(sz) != sz.normalize() {
        bail!("size {sz} has more than {} decimals for {coin}; use {}", asset.sz_decimals, asset.round_sz(sz));
    }
    if !reduce_only && px * sz < Decimal::from(MIN_ORDER_NOTIONAL) {
        bail!("order value {} is below the ${MIN_ORDER_NOTIONAL} minimum", px * sz);
    }

    let cloid = match cloid {
        Some(c) => c.parse()?,
        None => Cloid::random(),
    };
    let tif = match tif {
        TifArg::Alo => Tif::Alo,
        TifArg::Gtc => Tif::Gtc,
        TifArg::Ioc => Tif::Ioc,
    };
    let req = OrderRequest::limit(asset.asset, matches!(side, OrderSide::Buy), px, sz, tif)
        .reduce_only(reduce_only)
        .with_cloid(cloid);
    eprintln!("placing {coin} (asset {}) {:?} {sz} @ {px} cloid {cloid}", asset.asset, tif);
    let status = exchange.place_order(&req).await?;
    print_statuses(std::slice::from_ref(&status));
    Ok(())
}

pub async fn cancel(ctx: &Ctx, coin: &str, oid: Option<u64>, cloid: Option<&str>) -> Result<()> {
    let exchange = exchange(ctx)?;
    let info = InfoClient::new(ctx.network)?;
    let asset = resolve(&info, coin).await?.asset;
    let statuses = match (oid, cloid) {
        (Some(oid), _) => exchange.cancel(&[(asset, oid)]).await?,
        (None, Some(c)) => exchange.cancel_by_cloid(&[(asset, c.parse()?)]).await?,
        (None, None) => bail!("give --oid or --cloid"),
    };
    print_statuses(&statuses);
    Ok(())
}

pub async fn schedule_cancel(ctx: &Ctx, seconds: Option<u64>) -> Result<()> {
    let exchange = exchange(ctx)?;
    match seconds {
        Some(s) if s < 5 => bail!("schedule-cancel needs at least 5 seconds"),
        Some(s) => {
            let at = now_ms() + s * 1000;
            exchange.schedule_cancel(Some(at)).await?;
            println!("all open orders will be cancelled at {at} ms unless pushed back");
        }
        None => {
            exchange.schedule_cancel(None).await?;
            println!("scheduled cancel cleared");
        }
    }
    Ok(())
}

pub async fn leverage(ctx: &Ctx, coin: &str, leverage: u32, isolated: bool) -> Result<()> {
    let exchange = exchange(ctx)?;
    let info = InfoClient::new(ctx.network)?;
    let asset = resolve(&info, coin).await?;
    if leverage == 0 || (asset.max_leverage > 0 && leverage > asset.max_leverage) {
        bail!("leverage must be 1..={} for {coin}", asset.max_leverage);
    }
    if asset.only_isolated && !isolated {
        bail!("{coin} is isolated-only; pass --isolated");
    }
    exchange.update_leverage(asset.asset, !isolated, leverage).await?;
    println!("{coin} leverage set to {leverage}x {}", if isolated { "isolated" } else { "cross" });
    Ok(())
}

pub async fn approve_agent(ctx: &Ctx, name: &str, out: &Path) -> Result<()> {
    let main = ctx.signer()?;
    let agent = PrivateKeySigner::random();

    // Save the key before approving it, so an approved agent is never lost.
    write_secret(out, &agent.secret_hex())?;
    let exchange = ExchangeClient::new(ctx.network, main, None)?;
    if let Err(e) = exchange.approve_agent(agent.address(), Some(name)).await {
        if approval_surely_failed(&e) {
            let _ = std::fs::remove_file(out);
            return Err(e).context("approveAgent failed (HL_SECRET_KEY must be the main wallet, not an agent)");
        }
        // The request may have reached the exchange and been applied (a lost response, a
        // timeout, a 5xx): keep the key, or an approved agent (one that may have replaced the
        // previous agent of this name) would be left without its key.
        return Err(e).context(format!(
            "approveAgent outcome unknown: agent {} may be approved. Its key is kept in {}. Check the \
             API page of the Hyperliquid app before using it or retrying; if it is not listed, delete the file",
            agent.address(),
            out.display()
        ));
    }
    println!("approved agent {name:?} = {} on {}", agent.address(), ctx.network);
    println!("agent key written to {} — set HL_SECRET_KEY to it for trading", out.display());
    Ok(())
}

/// Whether an `approveAgent` error proves the approval was not applied: the exchange answered
/// with an error, the request was refused before processing (4xx), or it was never sent.
fn approval_surely_failed(e: &hl_client::Error) -> bool {
    use hl_client::Error;
    match e {
        Error::Rejected(_) | Error::Signing(_) | Error::InvalidInput(_) | Error::Msgpack(_) => true,
        Error::Api { status, .. } => (400..500).contains(status),
        // Transport errors, timeouts, 5xx and unreadable answers: it may have been applied.
        _ => false,
    }
}

fn write_secret(path: &Path, secret: &str) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f =
        opts.open(path).with_context(|| format!("cannot create {} (it must not already exist)", path.display()))?;
    writeln!(f, "{secret}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hl_client::Error;

    #[test]
    fn agent_key_is_dropped_only_when_approval_surely_failed() {
        assert!(approval_surely_failed(&Error::Rejected("User or API Wallet does not exist".into())));
        assert!(approval_surely_failed(&Error::Api { status: 422, body: String::new() }));
        assert!(!approval_surely_failed(&Error::Api { status: 502, body: String::new() }));
        assert!(!approval_surely_failed(&Error::Json(serde_json::from_str::<u8>("x").unwrap_err())));
    }
}
