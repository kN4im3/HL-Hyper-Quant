//! ClickHouse rows and their conversion from exchange messages.
//!
//! Decimals are rounded to each column's scale here, so ClickHouse never rejects a value
//! for having too many digits. Timestamps are UTC milliseconds.

use hl_client::Decimal;
use hl_client::types::info::{BookLevel, L2Book, PerpAssetCtx, Side};
use hl_client::ws::{Bbo, Trade};
use serde::Serialize;

pub const TRADES: &str = "trades";
pub const BOOK: &str = "book_snapshots";
pub const BBO: &str = "bbo";
pub const ASSET_CTX: &str = "asset_ctx";
pub const EVENTS: &str = "recorder_events";

/// DEX of a coin: `xyz:NVDA` → `xyz`, `BTC` → ``.
pub fn dex_of(coin: &str) -> &str {
    coin.split_once(':').map(|(d, _)| d).unwrap_or("")
}

fn d8(x: Decimal) -> Decimal {
    x.round_dp(8).normalize()
}

fn d12(x: Decimal) -> Decimal {
    x.round_dp(12).normalize()
}

fn side(s: Side) -> &'static str {
    match s {
        Side::Bid => "B",
        Side::Ask => "A",
    }
}

#[derive(Debug, Serialize)]
pub struct TradeRow<'a> {
    pub coin: &'a str,
    pub dex: &'a str,
    pub time: u64,
    pub px: Decimal,
    pub sz: Decimal,
    pub side: &'static str,
    pub tid: u64,
    pub hash: &'a str,
    pub recv_time: u64,
}

impl<'a> TradeRow<'a> {
    pub fn new(t: &'a Trade, recv_time: u64) -> Self {
        Self {
            coin: &t.coin,
            dex: dex_of(&t.coin),
            time: t.time,
            px: d8(t.px),
            sz: d8(t.sz),
            side: side(t.side),
            tid: t.tid.unwrap_or_default(),
            hash: t.hash.as_deref().unwrap_or_default(),
            recv_time,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct BookRow<'a> {
    pub coin: &'a str,
    pub dex: &'a str,
    pub time: u64,
    pub recv_time: u64,
    pub bid_px: Vec<Decimal>,
    pub bid_sz: Vec<Decimal>,
    pub bid_n: Vec<u32>,
    pub ask_px: Vec<Decimal>,
    pub ask_sz: Vec<Decimal>,
    pub ask_n: Vec<u32>,
}

impl<'a> BookRow<'a> {
    pub fn new(b: &'a L2Book, depth: usize, recv_time: u64) -> Self {
        let side = |levels: &[BookLevel]| {
            let l = &levels[..levels.len().min(depth)];
            (
                l.iter().map(|x| d8(x.px)).collect(),
                l.iter().map(|x| d8(x.sz)).collect(),
                l.iter().map(|x| x.n).collect(),
            )
        };
        let (bid_px, bid_sz, bid_n) = side(b.bids());
        let (ask_px, ask_sz, ask_n) = side(b.asks());
        Self {
            coin: &b.coin,
            dex: dex_of(&b.coin),
            time: b.time,
            recv_time,
            bid_px,
            bid_sz,
            bid_n,
            ask_px,
            ask_sz,
            ask_n,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct BboRow<'a> {
    pub coin: &'a str,
    pub dex: &'a str,
    pub time: u64,
    pub recv_time: u64,
    pub bid_px: Option<Decimal>,
    pub bid_sz: Option<Decimal>,
    pub ask_px: Option<Decimal>,
    pub ask_sz: Option<Decimal>,
}

impl<'a> BboRow<'a> {
    pub fn new(b: &'a Bbo, recv_time: u64) -> Self {
        let [bid, ask] = &b.bbo;
        Self {
            coin: &b.coin,
            dex: dex_of(&b.coin),
            time: b.time,
            recv_time,
            bid_px: bid.as_ref().map(|l| d8(l.px)),
            bid_sz: bid.as_ref().map(|l| d8(l.sz)),
            ask_px: ask.as_ref().map(|l| d8(l.px)),
            ask_sz: ask.as_ref().map(|l| d8(l.sz)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CtxSource {
    Ws,
    Poll,
}

#[derive(Debug, Serialize)]
pub struct AssetCtxRow<'a> {
    pub coin: &'a str,
    pub dex: &'a str,
    pub time: u64,
    pub source: CtxSource,
    pub mark_px: Decimal,
    pub oracle_px: Decimal,
    pub mid_px: Option<Decimal>,
    pub funding: Decimal,
    pub premium: Option<Decimal>,
    pub open_interest: Decimal,
    pub day_ntl_vlm: Decimal,
    pub prev_day_px: Decimal,
    pub impact_bid_px: Option<Decimal>,
    pub impact_ask_px: Option<Decimal>,
}

impl<'a> AssetCtxRow<'a> {
    pub fn new(coin: &'a str, c: &PerpAssetCtx, source: CtxSource, time: u64) -> Self {
        let impact = |i: usize| c.impact_pxs.as_ref().and_then(|v| v.get(i)).copied().map(d8);
        Self {
            coin,
            dex: dex_of(coin),
            time,
            source,
            mark_px: d8(c.mark_px),
            oracle_px: d8(c.oracle_px),
            mid_px: c.mid_px.map(d8),
            funding: d12(c.funding),
            premium: c.premium.map(d12),
            open_interest: d8(c.open_interest),
            day_ntl_vlm: d8(c.day_ntl_vlm),
            prev_day_px: d8(c.prev_day_px),
            impact_bid_px: impact(0),
            impact_ask_px: impact(1),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct EventRow<'a> {
    pub time: u64,
    pub seq: u64,
    pub kind: &'a str,
    pub conn: &'a str,
    pub detail: &'a str,
}

/// Serialize a row to one JSONEachRow line.
pub fn to_line<T: Serialize>(row: &T) -> String {
    // Row types contain only strings, numbers, decimals and arrays: serialization cannot fail.
    serde_json::to_string(row).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hl_client::ws::WsMessage;
    use serde_json::{Value, json};

    fn parse(line: &str) -> Value {
        serde_json::from_str(line).unwrap()
    }

    #[test]
    fn trade_row() {
        let WsMessage::Trades(t) = WsMessage::parse(
            r#"{"channel":"trades","data":[{"coin":"xyz:NVDA","side":"A","px":"127.95","sz":"3.5","time":5,"hash":"0xab","tid":9}]}"#,
        )
        .unwrap() else {
            panic!()
        };
        let row = parse(&to_line(&TradeRow::new(&t[0], 7)));
        assert_eq!(
            row,
            json!({"coin":"xyz:NVDA","dex":"xyz","time":5,"px":"127.95","sz":"3.5","side":"A","tid":9,"hash":"0xab","recv_time":7})
        );
    }

    #[test]
    fn book_row_truncates_depth() {
        let WsMessage::L2Book(b) = WsMessage::parse(
            r#"{"channel":"l2Book","data":{"coin":"BTC","time":1,"levels":[
                [{"px":"100","sz":"1","n":2},{"px":"99","sz":"3","n":1}],
                [{"px":"101","sz":"0.5","n":1}]]}}"#,
        )
        .unwrap() else {
            panic!()
        };
        let row = parse(&to_line(&BookRow::new(&b, 1, 2)));
        assert_eq!(row["dex"], "");
        assert_eq!(row["bid_px"], json!(["100"]));
        assert_eq!(row["bid_n"], json!([2]));
        assert_eq!(row["ask_sz"], json!(["0.5"]));
    }

    #[test]
    fn ctx_row_rounds_to_column_scale() {
        let ctx: PerpAssetCtx = serde_json::from_value(json!({
            "funding": "0.00001234567890123", "openInterest": "10", "prevDayPx": "1", "dayNtlVlm": "5",
            "premium": null, "oraclePx": "1.000000001", "markPx": "1", "midPx": null, "impactPxs": ["0.99", "1.01"]
        }))
        .unwrap();
        let row = parse(&to_line(&AssetCtxRow::new("ETH", &ctx, CtxSource::Poll, 3)));
        assert_eq!(row["funding"], "0.000012345679");
        assert_eq!(row["oracle_px"], "1");
        assert_eq!(row["premium"], Value::Null);
        assert_eq!(row["impact_ask_px"], "1.01");
        assert_eq!(row["source"], "poll");
    }

    #[test]
    fn bbo_row_with_empty_side() {
        let WsMessage::Bbo(b) = WsMessage::parse(
            r#"{"channel":"bbo","data":{"coin":"ETH","time":1,"bbo":[null,{"px":"2","sz":"3","n":1}]}}"#,
        )
        .unwrap() else {
            panic!()
        };
        let row = parse(&to_line(&BboRow::new(&b, 2)));
        assert_eq!(row["bid_px"], Value::Null);
        assert_eq!(row["ask_px"], "2");
    }
}
