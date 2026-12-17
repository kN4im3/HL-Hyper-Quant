//! `/info` response types. Unknown fields are ignored so new exchange fields do not break parsing.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::primitives::{Address, Cloid};

/// One entry of `perpDexs`. Index 0 of that list is `null` (the default DEX).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerpDex {
    pub name: String,
    #[serde(default)]
    pub full_name: Option<String>,
    #[serde(default)]
    pub deployer: Option<Address>,
    #[serde(default)]
    pub oracle_updater: Option<Address>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Meta {
    pub universe: Vec<PerpAssetMeta>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerpAssetMeta {
    /// Coin name; HIP-3 assets carry the DEX prefix, e.g. `xyz:NVDA`.
    pub name: String,
    pub sz_decimals: u32,
    #[serde(default)]
    pub max_leverage: u32,
    #[serde(default)]
    pub only_isolated: bool,
    #[serde(default)]
    pub is_delisted: bool,
    /// e.g. `strictIsolated` / `noCross` on some markets.
    #[serde(default)]
    pub margin_mode: Option<String>,
}

/// Live per-asset context from `metaAndAssetCtxs` / `activeAssetCtx`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerpAssetCtx {
    /// Current hourly funding rate (e.g. 0.0000125 = 0.00125% per hour).
    pub funding: Decimal,
    pub open_interest: Decimal,
    pub prev_day_px: Decimal,
    pub day_ntl_vlm: Decimal,
    #[serde(default)]
    pub premium: Option<Decimal>,
    pub oracle_px: Decimal,
    pub mark_px: Decimal,
    #[serde(default)]
    pub mid_px: Option<Decimal>,
    #[serde(default)]
    pub impact_pxs: Option<Vec<Decimal>>,
    #[serde(default)]
    pub day_base_vlm: Option<Decimal>,
}

/// `metaAndAssetCtxs` returns `[meta, [ctx, …]]`, contexts aligned with `meta.universe`.
pub type MetaAndAssetCtxs = (Meta, Vec<PerpAssetCtx>);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotMeta {
    pub universe: Vec<SpotPairMeta>,
    pub tokens: Vec<SpotTokenMeta>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotPairMeta {
    /// Pair name, e.g. `PURR/USDC` or `@107`.
    pub name: String,
    /// `[base_token_index, quote_token_index]`.
    pub tokens: [u32; 2],
    pub index: u32,
    #[serde(default)]
    pub is_canonical: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpotTokenMeta {
    pub name: String,
    pub sz_decimals: u32,
    pub wei_decimals: u32,
    pub index: u32,
    #[serde(default)]
    pub is_canonical: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookLevel {
    pub px: Decimal,
    pub sz: Decimal,
    /// Number of orders at this level.
    pub n: u32,
}

/// L2 book: `levels[0]` = bids (best first), `levels[1]` = asks (best first).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct L2Book {
    pub coin: String,
    pub time: u64,
    pub levels: [Vec<BookLevel>; 2],
}

impl L2Book {
    pub fn bids(&self) -> &[BookLevel] {
        &self.levels[0]
    }

    pub fn asks(&self) -> &[BookLevel] {
        &self.levels[1]
    }

    pub fn best_bid(&self) -> Option<&BookLevel> {
        self.levels[0].first()
    }

    pub fn best_ask(&self) -> Option<&BookLevel> {
        self.levels[1].first()
    }

    pub fn mid(&self) -> Option<Decimal> {
        Some(((self.best_bid()?.px + self.best_ask()?.px) / Decimal::TWO).normalize())
    }
}

/// `"B"` = bid / buy, `"A"` = ask / sell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    #[serde(rename = "B")]
    Bid,
    #[serde(rename = "A")]
    Ask,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenOrder {
    pub coin: String,
    pub side: Side,
    pub limit_px: Decimal,
    pub sz: Decimal,
    pub oid: u64,
    pub timestamp: u64,
    #[serde(default)]
    pub orig_sz: Option<Decimal>,
    #[serde(default)]
    pub cloid: Option<Cloid>,
    #[serde(default)]
    pub reduce_only: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fill {
    pub coin: String,
    pub px: Decimal,
    pub sz: Decimal,
    pub side: Side,
    pub time: u64,
    #[serde(default)]
    pub start_position: Option<Decimal>,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub closed_pnl: Option<Decimal>,
    #[serde(default)]
    pub hash: Option<String>,
    pub oid: u64,
    /// True if this fill took liquidity.
    #[serde(default)]
    pub crossed: bool,
    pub fee: Decimal,
    #[serde(default)]
    pub tid: Option<u64>,
    #[serde(default)]
    pub fee_token: Option<String>,
    #[serde(default)]
    pub cloid: Option<Cloid>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClearinghouseState {
    pub asset_positions: Vec<AssetPosition>,
    pub margin_summary: MarginSummary,
    pub cross_margin_summary: MarginSummary,
    pub withdrawable: Decimal,
    #[serde(default)]
    pub time: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarginSummary {
    pub account_value: Decimal,
    pub total_ntl_pos: Decimal,
    pub total_raw_usd: Decimal,
    pub total_margin_used: Decimal,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssetPosition {
    pub position: Position,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Position {
    pub coin: String,
    /// Signed size: positive long, negative short.
    pub szi: Decimal,
    #[serde(default)]
    pub entry_px: Option<Decimal>,
    pub leverage: Leverage,
    #[serde(default)]
    pub liquidation_px: Option<Decimal>,
    pub margin_used: Decimal,
    pub position_value: Decimal,
    pub unrealized_pnl: Decimal,
    #[serde(default)]
    pub return_on_equity: Option<Decimal>,
    #[serde(default)]
    pub max_leverage: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Leverage {
    Cross {
        value: u32,
    },
    Isolated {
        value: u32,
        #[serde(rename = "rawUsd")]
        raw_usd: Decimal,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FundingRecord {
    pub coin: String,
    /// Hourly funding rate.
    pub funding_rate: Decimal,
    pub premium: Decimal,
    pub time: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candle {
    /// Open time (ms).
    #[serde(rename = "t")]
    pub open_time: u64,
    /// Close time (ms).
    #[serde(rename = "T")]
    pub close_time: u64,
    #[serde(rename = "s")]
    pub coin: String,
    #[serde(rename = "i")]
    pub interval: String,
    #[serde(rename = "o")]
    pub open: Decimal,
    #[serde(rename = "c")]
    pub close: Decimal,
    #[serde(rename = "h")]
    pub high: Decimal,
    #[serde(rename = "l")]
    pub low: Decimal,
    #[serde(rename = "v")]
    pub volume: Decimal,
    #[serde(rename = "n")]
    pub trades: u64,
}

/// One entry of `userNonFundingLedgerUpdates`: money moving in or out of the account other
/// than trading and funding (deposits, withdrawals, transfers, vaults, liquidations, …).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerUpdate {
    pub time: u64,
    pub hash: String,
    pub delta: LedgerDelta,
}

/// The fields of every delta type in one struct: which ones are set depends on `kind`. Types
/// this crate does not know still parse, with `kind` naming them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerDelta {
    /// `deposit`, `withdraw`, `internalTransfer`, `subAccountTransfer`, `accountClassTransfer`,
    /// `send`, `spotTransfer`, `vaultDeposit`, `vaultWithdraw`, `liquidation`, …
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub usdc: Option<Decimal>,
    #[serde(default)]
    pub fee: Option<Decimal>,
    /// `accountClassTransfer`: true for spot → perp.
    #[serde(default)]
    pub to_perp: Option<bool>,
    /// Sender (transfers) or withdrawing user (`vaultWithdraw`).
    #[serde(default)]
    pub user: Option<Address>,
    #[serde(default)]
    pub destination: Option<Address>,
    /// `send`: `""` is the default perp DEX, `"spot"` the spot balance, else a HIP-3 DEX.
    #[serde(default)]
    pub source_dex: Option<String>,
    #[serde(default)]
    pub destination_dex: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    /// `send`, `spotTransfer`: USD value of `amount`.
    #[serde(default)]
    pub usdc_value: Option<Decimal>,
    #[serde(default)]
    pub vault: Option<Address>,
    #[serde(default)]
    pub requested_usd: Option<Decimal>,
    #[serde(default)]
    pub net_withdrawn_usd: Option<Decimal>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_ledger_updates_including_unknown_types() {
        let raw = json!([
            {"time": 1, "hash": "0x01", "delta": {"type": "deposit", "usdc": "500.5"}},
            {"time": 2, "hash": "0x02", "delta": {"type": "send", "user": "0x00000000000000000000000000000000000000aa",
                "destination": "0x00000000000000000000000000000000000000bb", "sourceDex": "", "destinationDex": "xyz",
                "token": "USDC", "amount": "10", "usdcValue": "10.0", "fee": "0.0", "nativeTokenFee": "0.0", "nonce": 7,
                "feeToken": ""}},
            {"time": 3, "hash": "0x03", "delta": {"type": "somethingNew", "amount": "1"}}
        ]);
        let u: Vec<LedgerUpdate> = serde_json::from_value(raw).unwrap();
        assert_eq!(u[0].delta.usdc, Some(Decimal::new(5005, 1)));
        assert_eq!(u[1].delta.destination_dex.as_deref(), Some("xyz"));
        assert_eq!(u[1].delta.usdc_value, Some(Decimal::from(10)));
        assert_eq!(u[2].delta.kind, "somethingNew");
    }

    #[test]
    fn parses_meta_and_ctx() {
        let raw = json!([
            {"universe": [
                {"name": "xyz:NVDA", "szDecimals": 3, "maxLeverage": 10, "onlyIsolated": true, "marginMode": "strictIsolated"},
                {"name": "xyz:OLD", "szDecimals": 2, "maxLeverage": 5, "isDelisted": true}
            ], "marginTables": []},
            [
                {"funding": "0.0000125", "openInterest": "1000.5", "prevDayPx": "180.1", "dayNtlVlm": "1234567.8",
                 "premium": "0.0001", "oraclePx": "181.2", "markPx": "181.25", "midPx": "181.24",
                 "impactPxs": ["181.2", "181.3"], "dayBaseVlm": "6800"},
                {"funding": "0", "openInterest": "0", "prevDayPx": "1", "dayNtlVlm": "0",
                 "premium": null, "oraclePx": "1", "markPx": "1", "midPx": null, "impactPxs": null}
            ]
        ]);
        let (meta, ctxs): MetaAndAssetCtxs = serde_json::from_value(raw).unwrap();
        assert_eq!(meta.universe[0].name, "xyz:NVDA");
        assert!(meta.universe[0].only_isolated);
        assert!(meta.universe[1].is_delisted);
        assert_eq!(ctxs[0].funding.to_string(), "0.0000125");
        assert!(ctxs[1].mid_px.is_none());
    }

    #[test]
    fn parses_clearinghouse_state() {
        let raw = json!({
            "assetPositions": [{"position": {
                "coin": "ETH", "szi": "-0.5", "entryPx": "3000.0",
                "leverage": {"type": "isolated", "value": 5, "rawUsd": "1800.0"},
                "liquidationPx": "3500.0", "marginUsed": "300.0", "positionValue": "1500.0",
                "unrealizedPnl": "0.0", "returnOnEquity": "0.0", "maxLeverage": 25,
                "cumFunding": {"allTime": "1.0", "sinceOpen": "0.1", "sinceChange": "0.1"}
            }, "type": "oneWay"}],
            "crossMarginSummary": {"accountValue": "1000", "totalNtlPos": "0", "totalRawUsd": "1000", "totalMarginUsed": "0"},
            "marginSummary": {"accountValue": "1300", "totalNtlPos": "1500", "totalRawUsd": "2800", "totalMarginUsed": "300"},
            "crossMaintenanceMarginUsed": "0",
            "withdrawable": "1000",
            "time": 1700000000000u64
        });
        let st: ClearinghouseState = serde_json::from_value(raw).unwrap();
        let p = &st.asset_positions[0].position;
        assert_eq!(p.szi.to_string(), "-0.5");
        assert!(matches!(p.leverage, Leverage::Isolated { value: 5, .. }));
    }
}
