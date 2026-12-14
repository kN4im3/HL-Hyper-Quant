//! Coin name → asset id resolution across the default DEX, HIP-3 DEXs and spot.
//!
//! Asset ids:
//! - default perp DEX: index in `meta.universe`
//! - spot: `10000 + spot pair index`
//! - HIP-3 perp DEX at position `i` (≥ 1) of `perpDexs`: `100000 + i * 10000 + index in that DEX's meta`

use std::collections::HashMap;

use crate::error::{Error, Result};
use crate::info::InfoClient;
use crate::types::info::{Meta, PerpDex, SpotMeta};
use crate::wire;

const SPOT_OFFSET: u32 = 10_000;
const HIP3_BASE: u32 = 100_000;
const HIP3_DEX_STRIDE: u32 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssetKind {
    /// `dex` is `""` for the default DEX.
    Perp {
        dex: String,
    },
    Spot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetInfo {
    /// Name used on the wire and in subscriptions (`BTC`, `xyz:NVDA`, `@107`, `PURR/USDC`).
    pub coin: String,
    pub asset: u32,
    pub sz_decimals: u32,
    pub max_leverage: u32,
    pub only_isolated: bool,
    pub is_delisted: bool,
    pub kind: AssetKind,
}

impl AssetInfo {
    pub fn is_spot(&self) -> bool {
        matches!(self.kind, AssetKind::Spot)
    }

    pub fn dex(&self) -> &str {
        match &self.kind {
            AssetKind::Perp { dex } => dex,
            AssetKind::Spot => "",
        }
    }

    pub fn round_px(&self, px: rust_decimal::Decimal) -> rust_decimal::Decimal {
        wire::round_px(px, self.sz_decimals, self.is_spot())
    }

    pub fn round_px_with(
        &self,
        px: rust_decimal::Decimal,
        strategy: rust_decimal::RoundingStrategy,
    ) -> rust_decimal::Decimal {
        wire::round_px_with(px, self.sz_decimals, self.is_spot(), strategy)
    }

    pub fn round_sz(&self, sz: rust_decimal::Decimal) -> rust_decimal::Decimal {
        wire::round_sz(sz, self.sz_decimals)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Universe {
    by_coin: HashMap<String, AssetInfo>,
    by_asset: HashMap<u32, String>,
}

impl Universe {
    /// Fetch metadata for the default DEX, the named HIP-3 DEXs, and (optionally) spot.
    pub async fn load(info: &InfoClient, hip3_dexs: &[&str], include_spot: bool) -> Result<Self> {
        let perp_dexs = if hip3_dexs.is_empty() { vec![None] } else { info.perp_dexs().await? };
        let mut metas = vec![(String::new(), info.meta("").await?)];
        for dex in hip3_dexs {
            metas.push(((*dex).to_owned(), info.meta(dex).await?));
        }
        let spot = if include_spot { Some(info.spot_meta().await?) } else { None };
        Self::from_parts(&perp_dexs, &metas, spot.as_ref())
    }

    /// Build from already-fetched responses (useful for tests and cached metadata).
    pub fn from_parts(
        perp_dexs: &[Option<PerpDex>],
        metas: &[(String, Meta)],
        spot: Option<&SpotMeta>,
    ) -> Result<Self> {
        let mut u = Universe::default();
        for (dex, meta) in metas {
            let offset = if dex.is_empty() {
                0
            } else {
                let idx = perp_dexs
                    .iter()
                    .position(|d| d.as_ref().is_some_and(|d| &d.name == dex))
                    .ok_or_else(|| Error::UnknownAsset(format!("perp dex {dex:?} not in perpDexs")))?;
                HIP3_BASE + idx as u32 * HIP3_DEX_STRIDE
            };
            for (i, a) in meta.universe.iter().enumerate() {
                u.insert(AssetInfo {
                    coin: a.name.clone(),
                    asset: offset + i as u32,
                    sz_decimals: a.sz_decimals,
                    max_leverage: a.max_leverage,
                    only_isolated: a.only_isolated,
                    is_delisted: a.is_delisted,
                    kind: AssetKind::Perp { dex: dex.clone() },
                });
            }
        }
        if let Some(spot) = spot {
            let tokens: HashMap<u32, _> = spot.tokens.iter().map(|t| (t.index, t)).collect();
            for pair in &spot.universe {
                let base = tokens
                    .get(&pair.tokens[0])
                    .ok_or_else(|| Error::UnknownAsset(format!("spot token {}", pair.tokens[0])))?;
                let info = AssetInfo {
                    coin: pair.name.clone(),
                    asset: SPOT_OFFSET + pair.index,
                    sz_decimals: base.sz_decimals,
                    max_leverage: 1,
                    only_isolated: false,
                    is_delisted: false,
                    kind: AssetKind::Spot,
                };
                // Also reachable as "BASE/QUOTE" for non-canonical names like "@107".
                if let Some(quote) = tokens.get(&pair.tokens[1]) {
                    let alias = format!("{}/{}", base.name, quote.name);
                    if alias != pair.name && !u.by_coin.contains_key(&alias) {
                        u.by_coin.insert(alias, info.clone());
                    }
                }
                u.insert(info);
            }
        }
        Ok(u)
    }

    fn insert(&mut self, info: AssetInfo) {
        self.by_asset.insert(info.asset, info.coin.clone());
        self.by_coin.insert(info.coin.clone(), info);
    }

    pub fn get(&self, coin: &str) -> Result<&AssetInfo> {
        self.by_coin.get(coin).ok_or_else(|| Error::UnknownAsset(coin.to_owned()))
    }

    pub fn by_asset(&self, asset: u32) -> Option<&AssetInfo> {
        self.by_asset.get(&asset).and_then(|c| self.by_coin.get(c))
    }

    pub fn iter(&self) -> impl Iterator<Item = &AssetInfo> {
        self.by_asset.values().filter_map(|c| self.by_coin.get(c))
    }

    pub fn len(&self) -> usize {
        self.by_asset.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_asset.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_default_hip3_and_spot_ids() {
        let perp_dexs: Vec<Option<PerpDex>> = serde_json::from_value(json!([
            null,
            {"name": "xyz", "fullName": "XYZ"},
            {"name": "abc", "fullName": "ABC"}
        ]))
        .unwrap();
        let main: Meta = serde_json::from_value(json!({"universe": [
            {"name": "BTC", "szDecimals": 5, "maxLeverage": 40},
            {"name": "ETH", "szDecimals": 4, "maxLeverage": 25}
        ]}))
        .unwrap();
        let abc: Meta = serde_json::from_value(json!({"universe": [
            {"name": "abc:AAPL", "szDecimals": 3, "maxLeverage": 10, "onlyIsolated": true},
            {"name": "abc:TSLA", "szDecimals": 3, "maxLeverage": 10, "onlyIsolated": true}
        ]}))
        .unwrap();
        let spot: SpotMeta = serde_json::from_value(json!({
            "universe": [{"name": "PURR/USDC", "tokens": [1, 0], "index": 0, "isCanonical": true},
                         {"name": "@107", "tokens": [150, 0], "index": 107}],
            "tokens": [{"name": "USDC", "szDecimals": 8, "weiDecimals": 8, "index": 0},
                       {"name": "PURR", "szDecimals": 0, "weiDecimals": 5, "index": 1},
                       {"name": "HYPE", "szDecimals": 2, "weiDecimals": 8, "index": 150}]
        }))
        .unwrap();

        let u = Universe::from_parts(&perp_dexs, &[(String::new(), main), ("abc".into(), abc)], Some(&spot)).unwrap();
        assert_eq!(u.get("ETH").unwrap().asset, 1);
        // "abc" is position 2 in perpDexs → 100000 + 2 * 10000 + 1.
        let tsla = u.get("abc:TSLA").unwrap();
        assert_eq!(tsla.asset, 120_001);
        assert_eq!(tsla.dex(), "abc");
        assert!(tsla.only_isolated);
        assert_eq!(u.get("@107").unwrap().asset, 10_107);
        assert_eq!(u.get("HYPE/USDC").unwrap().asset, 10_107);
        assert_eq!(u.get("HYPE/USDC").unwrap().sz_decimals, 2);
        assert_eq!(u.by_asset(120_000).unwrap().coin, "abc:AAPL");
        assert!(u.get("xyz:NVDA").is_err());
    }
}
