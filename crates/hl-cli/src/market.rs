//! Read-only market commands.

use anyhow::{Result, bail};
use hl_client::types::info::{PerpAssetCtx, PerpAssetMeta};
use hl_client::ws::{Subscription, WsMessage};
use hl_client::{Decimal, InfoClient, Universe, WsClient, WsEvent};
use serde_json::json;

use crate::fmt::{annualize_hourly, bps, compact, pct};
use crate::{Channel, Ctx, SortKey};

pub async fn dexs(ctx: &Ctx) -> Result<()> {
    let info = InfoClient::new(ctx.network)?;
    let dexs = info.perp_dexs().await?;
    println!("{:<5} {:<12} {:<32} DEPLOYER", "IDX", "NAME", "FULL NAME");
    for (i, d) in dexs.iter().enumerate() {
        match d {
            None => println!("{i:<5} {:<12} {:<32} -", "(default)", "Hyperliquid"),
            Some(d) => println!(
                "{i:<5} {:<12} {:<32} {}",
                d.name,
                d.full_name.as_deref().unwrap_or("-"),
                d.deployer.map(|a| a.to_string()).unwrap_or_else(|| "-".into())
            ),
        }
    }
    Ok(())
}

struct Row<'a> {
    meta: &'a PerpAssetMeta,
    ctx: &'a PerpAssetCtx,
    asset: u32,
    /// (mid − oracle) / oracle.
    basis: Decimal,
    oi_usd: Decimal,
}

pub async fn markets(ctx: &Ctx, dex: &str, sort: SortKey, limit: usize, as_json: bool) -> Result<()> {
    let info = InfoClient::new(ctx.network)?;
    let perp_dexs = if dex.is_empty() { vec![None] } else { info.perp_dexs().await? };
    let (meta, ctxs) = info.meta_and_asset_ctxs(dex).await?;
    if meta.universe.len() != ctxs.len() {
        bail!("meta has {} assets but {} contexts", meta.universe.len(), ctxs.len());
    }
    let universe = Universe::from_parts(&perp_dexs, &[(dex.to_owned(), meta.clone())], None)?;

    let mut rows: Vec<Row> = meta
        .universe
        .iter()
        .zip(&ctxs)
        .filter(|(m, _)| !m.is_delisted)
        .map(|(m, c)| {
            let px = c.mid_px.unwrap_or(c.mark_px);
            let basis = if c.oracle_px.is_zero() { Decimal::ZERO } else { (px - c.oracle_px) / c.oracle_px };
            Ok(Row { meta: m, ctx: c, asset: universe.get(&m.name)?.asset, basis, oi_usd: c.open_interest * c.mark_px })
        })
        .collect::<Result<_>>()?;

    match sort {
        SortKey::Volume => rows.sort_by_key(|r| std::cmp::Reverse(r.ctx.day_ntl_vlm)),
        SortKey::Oi => rows.sort_by_key(|r| std::cmp::Reverse(r.oi_usd)),
        SortKey::Funding => rows.sort_by_key(|r| std::cmp::Reverse(r.ctx.funding.abs())),
        SortKey::Premium => rows.sort_by_key(|r| std::cmp::Reverse(r.basis.abs())),
        SortKey::Name => rows.sort_by(|a, b| a.meta.name.cmp(&b.meta.name)),
    }
    if limit > 0 {
        rows.truncate(limit);
    }

    if as_json {
        for r in &rows {
            println!(
                "{}",
                json!({
                    "coin": r.meta.name, "asset": r.asset, "szDecimals": r.meta.sz_decimals,
                    "maxLeverage": r.meta.max_leverage, "onlyIsolated": r.meta.only_isolated,
                    "markPx": r.ctx.mark_px, "midPx": r.ctx.mid_px, "oraclePx": r.ctx.oracle_px,
                    "basis": r.basis.round_dp(8), "fundingHourly": r.ctx.funding,
                    "fundingApr": annualize_hourly(r.ctx.funding), "openInterestUsd": r.oi_usd.round_dp(2),
                    "dayNtlVlm": r.ctx.day_ntl_vlm,
                })
            );
        }
        return Ok(());
    }

    println!(
        "{:<16} {:>7} {:>12} {:>12} {:>9} {:>10} {:>9} {:>9} {:>9} {:>4} {:>3}",
        "COIN", "ID", "MARK", "ORACLE", "BASISbps", "FUND/h", "APR", "OI$", "VOL24h$", "LEV", "ISO"
    );
    for r in &rows {
        println!(
            "{:<16} {:>7} {:>12} {:>12} {:>9} {:>10} {:>9} {:>9} {:>9} {:>4} {:>3}",
            r.meta.name,
            r.asset,
            r.ctx.mark_px.normalize(),
            r.ctx.oracle_px.normalize(),
            bps(r.basis),
            pct(r.ctx.funding, 4),
            pct(annualize_hourly(r.ctx.funding), 1),
            compact(r.oi_usd),
            compact(r.ctx.day_ntl_vlm),
            r.meta.max_leverage,
            if r.meta.only_isolated { "Y" } else { "" },
        );
    }
    let total_vol: Decimal = rows.iter().map(|r| r.ctx.day_ntl_vlm).sum();
    println!("\n{} markets shown on {} (dex {:?}), 24h volume {}", rows.len(), ctx.network, dex, compact(total_vol));
    Ok(())
}

pub async fn book(ctx: &Ctx, coin: &str, depth: usize) -> Result<()> {
    let info = InfoClient::new(ctx.network)?;
    let book = info.l2_book(coin).await?;
    println!("{coin}  time={}", book.time);
    println!("{:>14} {:>14} {:>4} | {:<14} {:<14} {:<4}", "BID SZ", "BID", "N", "ASK", "ASK SZ", "N");
    for i in 0..depth {
        let b = book.bids().get(i);
        let a = book.asks().get(i);
        if b.is_none() && a.is_none() {
            break;
        }
        let (bsz, bpx, bn) = b.map_or((String::new(), String::new(), String::new()), |l| {
            (l.sz.to_string(), l.px.to_string(), l.n.to_string())
        });
        let (apx, asz, an) = a.map_or((String::new(), String::new(), String::new()), |l| {
            (l.px.to_string(), l.sz.to_string(), l.n.to_string())
        });
        println!("{bsz:>14} {bpx:>14} {bn:>4} | {apx:<14} {asz:<14} {an:<4}");
    }
    if let (Some(b), Some(a), Some(mid)) = (book.best_bid(), book.best_ask(), book.mid()) {
        println!("mid {mid}  spread {} bps", bps((a.px - b.px) / mid));
    }
    Ok(())
}

pub async fn watch(ctx: &Ctx, coin: &str, channel: Channel) -> Result<()> {
    let (ws, mut events) = WsClient::connect(ctx.network);
    let sub = match channel {
        Channel::Bbo => Subscription::bbo(coin),
        Channel::Book => Subscription::l2_book(coin),
        Channel::Trades => Subscription::trades(coin),
        Channel::Ctx => Subscription::active_asset_ctx(coin),
    };
    ws.subscribe(sub)?;
    eprintln!("streaming {coin} on {} (Ctrl-C to stop)", ctx.network);

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            ev = events.recv() => {
                let Some(ev) = ev else { break };
                match ev {
                    WsEvent::Connected => eprintln!("[connected]"),
                    WsEvent::Disconnected { reason } => eprintln!("[disconnected: {reason}]"),
                    WsEvent::Message { msg, .. } => print_msg(&msg),
                }
            }
        }
    }
    ws.shutdown();
    Ok(())
}

fn print_msg(m: &WsMessage) {
    match m {
        WsMessage::Bbo(b) => {
            let bid = b.bbo[0].as_ref().map(|l| format!("{} x {}", l.sz, l.px)).unwrap_or_default();
            let ask = b.bbo[1].as_ref().map(|l| format!("{} x {}", l.px, l.sz)).unwrap_or_default();
            println!("{} {:>28} | {:<28}", b.time, bid, ask);
        }
        WsMessage::L2Book(book) => {
            let spread = match (book.best_bid(), book.best_ask(), book.mid()) {
                (Some(b), Some(a), Some(mid)) => format!("{} bps", bps((a.px - b.px) / mid)),
                _ => "-".into(),
            };
            println!(
                "{} mid {} spread {}  levels {}/{}",
                book.time,
                book.mid().map(|m| m.to_string()).unwrap_or_default(),
                spread,
                book.bids().len(),
                book.asks().len()
            );
        }
        WsMessage::Trades(trades) => {
            for t in trades {
                println!("{} {:?} {} @ {}", t.time, t.side, t.sz, t.px);
            }
        }
        WsMessage::ActiveAssetCtx(c) => println!(
            "{} mark {} oracle {} funding/h {} OI {}",
            c.coin,
            c.ctx.mark_px,
            c.ctx.oracle_px,
            pct(c.ctx.funding, 4),
            c.ctx.open_interest
        ),
        WsMessage::Error(e) => eprintln!("[server error] {e}"),
        WsMessage::SubscriptionResponse(_) | WsMessage::Pong => {}
        other => println!("{other:?}"),
    }
}
