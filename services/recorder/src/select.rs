//! Resolve configured market selections into coins and subscriptions.

use std::collections::{HashMap, HashSet};

use anyhow::{Result, bail};
use hl_client::types::info::{Meta, PerpAssetCtx};
use hl_client::ws::Subscription;

use crate::config::{ChannelKind, MarketSelection};

/// Prefix a bare HIP-3 coin with its DEX (`NVDA` on `xyz` → `xyz:NVDA`).
pub fn qualify(dex: &str, coin: &str) -> String {
    if dex.is_empty() || coin.contains(':') { coin.to_owned() } else { format!("{dex}:{coin}") }
}

/// Coins for one selection: explicit coins first, then the most traded markets.
pub fn select_coins(sel: &MarketSelection, meta: &Meta, ctxs: &[PerpAssetCtx]) -> Result<Vec<String>> {
    let live: HashMap<&str, &PerpAssetCtx> =
        meta.universe.iter().zip(ctxs).filter(|(m, _)| !m.is_delisted).map(|(m, c)| (m.name.as_str(), c)).collect();
    let exclude: HashSet<String> = sel.exclude.iter().map(|c| qualify(&sel.dex, c)).collect();

    let mut out: Vec<String> = Vec::new();
    for c in &sel.coins {
        let coin = qualify(&sel.dex, c);
        if !live.contains_key(coin.as_str()) {
            bail!("coin {coin} is not a live market on dex {:?}", sel.dex);
        }
        if !exclude.contains(&coin) && !out.contains(&coin) {
            out.push(coin);
        }
    }
    if let Some(n) = sel.top_by_volume {
        let mut ranked: Vec<(&str, &PerpAssetCtx)> =
            live.iter().map(|(k, v)| (*k, *v)).filter(|(k, _)| !exclude.contains(*k)).collect();
        // Volume descending, name as tie-break so the selection is deterministic.
        ranked.sort_by(|a, b| b.1.day_ntl_vlm.cmp(&a.1.day_ntl_vlm).then(a.0.cmp(b.0)));
        for (coin, _) in ranked.into_iter().take(n) {
            if !out.iter().any(|c| c == coin) {
                out.push(coin.to_owned());
            }
        }
    }
    Ok(out)
}

pub fn subscriptions(coin: &str, channels: &[ChannelKind]) -> Vec<Subscription> {
    channels
        .iter()
        .map(|ch| match ch {
            ChannelKind::Trades => Subscription::trades(coin),
            ChannelKind::Book => Subscription::l2_book(coin),
            ChannelKind::Bbo => Subscription::bbo(coin),
            ChannelKind::Ctx => Subscription::active_asset_ctx(coin),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn market() -> (Meta, Vec<PerpAssetCtx>) {
        let ctx = |vol: &str| json!({"funding": "0", "openInterest": "0", "prevDayPx": "1", "dayNtlVlm": vol, "oraclePx": "1", "markPx": "1"});
        serde_json::from_value(json!([
            {"universe": [
                {"name": "xyz:AAPL", "szDecimals": 3},
                {"name": "xyz:NVDA", "szDecimals": 3},
                {"name": "xyz:OLD", "szDecimals": 3, "isDelisted": true},
                {"name": "xyz:TSLA", "szDecimals": 3}
            ]},
            [ctx("100"), ctx("900"), ctx("99999"), ctx("500")]
        ]))
        .unwrap()
    }

    fn sel(coins: &[&str], top: Option<usize>, exclude: &[&str]) -> MarketSelection {
        MarketSelection {
            dex: "xyz".into(),
            coins: coins.iter().map(|s| s.to_string()).collect(),
            top_by_volume: top,
            exclude: exclude.iter().map(|s| s.to_string()).collect(),
            channels: vec![ChannelKind::Trades],
        }
    }

    #[test]
    fn explicit_then_top_by_volume_without_delisted() {
        let (meta, ctxs) = market();
        let coins = select_coins(&sel(&["AAPL"], Some(2), &[]), &meta, &ctxs).unwrap();
        assert_eq!(coins, vec!["xyz:AAPL", "xyz:NVDA", "xyz:TSLA"]);
        let coins = select_coins(&sel(&[], Some(10), &["NVDA"]), &meta, &ctxs).unwrap();
        assert_eq!(coins, vec!["xyz:TSLA", "xyz:AAPL"]);
    }

    #[test]
    fn unknown_or_delisted_coin_is_an_error() {
        let (meta, ctxs) = market();
        assert!(select_coins(&sel(&["MSFT"], None, &[]), &meta, &ctxs).is_err());
        assert!(select_coins(&sel(&["OLD"], None, &[]), &meta, &ctxs).is_err());
    }

    #[test]
    fn qualify_names() {
        assert_eq!(qualify("xyz", "NVDA"), "xyz:NVDA");
        assert_eq!(qualify("xyz", "xyz:NVDA"), "xyz:NVDA");
        assert_eq!(qualify("", "BTC"), "BTC");
    }
}
