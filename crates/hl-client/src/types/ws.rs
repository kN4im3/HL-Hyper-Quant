//! WebSocket subscription requests and parsed messages.

use std::collections::HashMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::info::{BookLevel, Candle, Fill, L2Book, OpenOrder, PerpAssetCtx, Side};
use crate::primitives::Address;

/// A subscription as sent in `{"method":"subscribe","subscription":{…}}`.
/// For HIP-3 markets use the prefixed coin, e.g. `xyz:NVDA`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Subscription {
    AllMids {
        /// HIP-3 DEX name; `None` for the default DEX.
        #[serde(skip_serializing_if = "Option::is_none")]
        dex: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    L2Book {
        coin: String,
        /// Aggregate levels to this many significant figures (2–5); `None` = full precision.
        #[serde(skip_serializing_if = "Option::is_none")]
        n_sig_figs: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mantissa: Option<u32>,
    },
    Trades {
        coin: String,
    },
    Bbo {
        coin: String,
    },
    Candle {
        coin: String,
        interval: String,
    },
    ActiveAssetCtx {
        coin: String,
    },
    OrderUpdates {
        user: Address,
    },
    UserFills {
        user: Address,
    },
    UserFundings {
        user: Address,
    },
    UserEvents {
        user: Address,
    },
}

impl Subscription {
    pub fn l2_book(coin: impl Into<String>) -> Self {
        Self::L2Book { coin: coin.into(), n_sig_figs: None, mantissa: None }
    }

    pub fn trades(coin: impl Into<String>) -> Self {
        Self::Trades { coin: coin.into() }
    }

    pub fn bbo(coin: impl Into<String>) -> Self {
        Self::Bbo { coin: coin.into() }
    }

    pub fn active_asset_ctx(coin: impl Into<String>) -> Self {
        Self::ActiveAssetCtx { coin: coin.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trade {
    pub coin: String,
    pub side: Side,
    pub px: Decimal,
    pub sz: Decimal,
    pub time: u64,
    #[serde(default)]
    pub hash: Option<String>,
    #[serde(default)]
    pub tid: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bbo {
    pub coin: String,
    pub time: u64,
    /// `[best bid, best ask]`; either side can be empty.
    pub bbo: [Option<BookLevel>; 2],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllMids {
    pub mids: HashMap<String, Decimal>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveAssetCtx {
    pub coin: String,
    pub ctx: PerpAssetCtx,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderUpdate {
    pub order: OpenOrder,
    /// `open`, `filled`, `canceled`, `triggered`, `rejected`, `marginCanceled`, …
    pub status: String,
    pub status_timestamp: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserFills {
    pub user: Address,
    /// The first message after subscribing is a snapshot of recent fills; don't double count it.
    #[serde(default)]
    pub is_snapshot: bool,
    pub fills: Vec<Fill>,
}

/// A parsed server message.
#[derive(Debug, Clone, PartialEq)]
pub enum WsMessage {
    L2Book(L2Book),
    Trades(Vec<Trade>),
    Bbo(Bbo),
    AllMids(AllMids),
    ActiveAssetCtx(ActiveAssetCtx),
    Candle(Candle),
    OrderUpdates(Vec<OrderUpdate>),
    UserFills(UserFills),
    SubscriptionResponse(Value),
    Pong,
    Error(String),
    /// Channels this client does not model yet, or payloads that failed to parse.
    Other {
        channel: String,
        data: Value,
    },
}

impl WsMessage {
    pub fn parse(text: &str) -> Result<Self, serde_json::Error> {
        #[derive(Deserialize)]
        struct Raw {
            channel: String,
            #[serde(default)]
            data: Value,
        }
        let raw: Raw = serde_json::from_str(text)?;
        let Raw { channel, data } = raw;

        fn typed<T: for<'de> Deserialize<'de>>(
            channel: String,
            data: Value,
            wrap: impl FnOnce(T) -> WsMessage,
        ) -> WsMessage {
            match T::deserialize(&data) {
                Ok(v) => wrap(v),
                Err(e) => {
                    tracing::warn!(%channel, error = %e, "failed to parse ws payload");
                    WsMessage::Other { channel, data }
                }
            }
        }

        Ok(match channel.as_str() {
            "l2Book" => typed(channel, data, WsMessage::L2Book),
            "trades" => typed(channel, data, WsMessage::Trades),
            "bbo" => typed(channel, data, WsMessage::Bbo),
            "allMids" => typed(channel, data, WsMessage::AllMids),
            "activeAssetCtx" => typed(channel, data, WsMessage::ActiveAssetCtx),
            "candle" => typed(channel, data, WsMessage::Candle),
            "orderUpdates" => typed(channel, data, WsMessage::OrderUpdates),
            "userFills" => typed(channel, data, WsMessage::UserFills),
            "subscriptionResponse" => WsMessage::SubscriptionResponse(data),
            "pong" => WsMessage::Pong,
            "error" => WsMessage::Error(data.as_str().map(str::to_owned).unwrap_or_else(|| data.to_string())),
            _ => WsMessage::Other { channel, data },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subscription_wire_format() {
        let s = serde_json::to_value(Subscription::l2_book("xyz:NVDA")).unwrap();
        assert_eq!(s, json!({"type": "l2Book", "coin": "xyz:NVDA"}));
        let s = serde_json::to_value(Subscription::L2Book { coin: "BTC".into(), n_sig_figs: Some(5), mantissa: None })
            .unwrap();
        assert_eq!(s, json!({"type": "l2Book", "coin": "BTC", "nSigFigs": 5}));
        let s = serde_json::to_value(Subscription::AllMids { dex: None }).unwrap();
        assert_eq!(s, json!({"type": "allMids"}));
        let user: Address = "0x0000000000000000000000000000000000000001".parse().unwrap();
        let s = serde_json::to_value(Subscription::OrderUpdates { user }).unwrap();
        assert_eq!(s, json!({"type": "orderUpdates", "user": "0x0000000000000000000000000000000000000001"}));
    }

    #[test]
    fn parses_messages() {
        let m = WsMessage::parse(r#"{"channel":"l2Book","data":{"coin":"BTC","time":1,"levels":[[{"px":"100","sz":"1","n":2}],[{"px":"101","sz":"0.5","n":1}]]}}"#).unwrap();
        let WsMessage::L2Book(book) = m else { panic!("expected book") };
        assert_eq!(book.mid().unwrap().to_string(), "100.5");

        let m = WsMessage::parse(r#"{"channel":"trades","data":[{"coin":"xyz:NVDA","side":"A","px":"181.2","sz":"3","time":5,"hash":"0x00","tid":9}]}"#).unwrap();
        assert!(matches!(m, WsMessage::Trades(ref t) if t[0].side == Side::Ask));

        let m = WsMessage::parse(
            r#"{"channel":"bbo","data":{"coin":"ETH","time":1,"bbo":[null,{"px":"1","sz":"2","n":1}]}}"#,
        )
        .unwrap();
        assert!(matches!(m, WsMessage::Bbo(ref b) if b.bbo[0].is_none()));

        assert_eq!(WsMessage::parse(r#"{"channel":"pong"}"#).unwrap(), WsMessage::Pong);
        assert!(matches!(
            WsMessage::parse(r#"{"channel":"somethingNew","data":{}}"#).unwrap(),
            WsMessage::Other { .. }
        ));
    }
}
