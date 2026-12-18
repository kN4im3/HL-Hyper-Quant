//! `/exchange` action payloads and responses.
//!
//! Field order in these structs is part of the protocol: actions are msgpack-encoded with
//! named fields before hashing, so reordering a field changes the hash and the exchange
//! rejects the signature. The order mirrors the official Python SDK and is pinned by the
//! test vectors in `tests/signing_vectors.rs`.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};
use crate::primitives::{Address, Cloid};
use crate::signing::Signature;
use crate::wire::decimal_to_wire;

/// L1 actions (signed via the phantom-agent scheme).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Action {
    Order(BulkOrder),
    Cancel(BulkCancel),
    CancelByCloid(BulkCancelByCloid),
    BatchModify(BatchModify),
    ScheduleCancel(ScheduleCancel),
    UpdateLeverage(UpdateLeverage),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BulkOrder {
    pub orders: Vec<OrderWire>,
    pub grouping: Grouping,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builder: Option<BuilderInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum Grouping {
    /// Independent orders.
    #[default]
    Na,
    /// Entry order plus TP/SL children sized to the entry.
    NormalTpsl,
    /// TP/SL attached to the whole position.
    PositionTpsl,
}

/// Builder fee: `b` = builder address (lowercase), `f` = fee in tenths of a basis point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuilderInfo {
    pub b: String,
    pub f: u64,
}

/// One order as sent on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrderWire {
    /// Asset id (see [`crate::Universe`]).
    pub a: u32,
    /// Is buy.
    pub b: bool,
    /// Limit price.
    pub p: String,
    /// Size.
    pub s: String,
    /// Reduce only.
    pub r: bool,
    /// Order type.
    pub t: OrderTypeWire,
    /// Client order id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub c: Option<Cloid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum OrderTypeWire {
    Limit(LimitWire),
    Trigger(TriggerWire),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LimitWire {
    pub tif: Tif,
}

/// Field order (`isMarket`, `triggerPx`, `tpsl`) is significant for hashing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TriggerWire {
    pub is_market: bool,
    pub trigger_px: String,
    pub tpsl: Tpsl,
}

/// Time in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tif {
    /// Add liquidity only (post-only): rejected instead of crossing.
    Alo,
    /// Immediate or cancel.
    Ioc,
    /// Good till cancel.
    Gtc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tpsl {
    Tp,
    Sl,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BulkCancel {
    pub cancels: Vec<CancelWire>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CancelWire {
    pub a: u32,
    pub o: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BulkCancelByCloid {
    pub cancels: Vec<CancelByCloidWire>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CancelByCloidWire {
    pub asset: u32,
    pub cloid: Cloid,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BatchModify {
    pub modifies: Vec<ModifyWire>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ModifyWire {
    pub oid: OidOrCloid,
    pub order: OrderWire,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum OidOrCloid {
    Oid(u64),
    Cloid(Cloid),
}

/// Dead-man switch: cancel all open orders at `time` (ms). `None` clears it.
/// The time must be at least 5 s ahead; the exchange allows at most 10 triggers per day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ScheduleCancel {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateLeverage {
    pub asset: u32,
    pub is_cross: bool,
    pub leverage: u32,
}

// ---------------------------------------------------------------------------
// High-level order request (Decimal based) → wire
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderType {
    Limit { tif: Tif },
    Trigger { trigger_px: Decimal, is_market: bool, tpsl: Tpsl },
}

/// An order with an already-resolved asset id. Prices and sizes must already be rounded
/// (see [`crate::wire::round_px`] / [`crate::wire::round_sz`]); the conversion refuses
/// values it would have to round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderRequest {
    pub asset: u32,
    pub is_buy: bool,
    pub limit_px: Decimal,
    pub sz: Decimal,
    pub reduce_only: bool,
    pub order_type: OrderType,
    pub cloid: Option<Cloid>,
}

impl OrderRequest {
    pub fn limit(asset: u32, is_buy: bool, limit_px: Decimal, sz: Decimal, tif: Tif) -> Self {
        Self { asset, is_buy, limit_px, sz, reduce_only: false, order_type: OrderType::Limit { tif }, cloid: None }
    }

    pub fn with_cloid(mut self, cloid: Cloid) -> Self {
        self.cloid = Some(cloid);
        self
    }

    pub fn reduce_only(mut self, reduce_only: bool) -> Self {
        self.reduce_only = reduce_only;
        self
    }

    pub fn to_wire(&self) -> Result<OrderWire> {
        if self.sz <= Decimal::ZERO {
            return Err(Error::InvalidInput(format!("order size must be positive, got {}", self.sz)));
        }
        if self.limit_px <= Decimal::ZERO {
            return Err(Error::InvalidInput(format!("limit price must be positive, got {}", self.limit_px)));
        }
        let t = match self.order_type {
            OrderType::Limit { tif } => OrderTypeWire::Limit(LimitWire { tif }),
            OrderType::Trigger { trigger_px, is_market, tpsl } => {
                OrderTypeWire::Trigger(TriggerWire { is_market, trigger_px: decimal_to_wire(trigger_px)?, tpsl })
            }
        };
        Ok(OrderWire {
            a: self.asset,
            b: self.is_buy,
            p: decimal_to_wire(self.limit_px)?,
            s: decimal_to_wire(self.sz)?,
            r: self.reduce_only,
            t,
            c: self.cloid,
        })
    }
}

// ---------------------------------------------------------------------------
// Request envelope and responses
// ---------------------------------------------------------------------------

/// Body POSTed to `/exchange`. `action` is kept generic so user-signed actions
/// (built as JSON) and L1 actions share one envelope.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExchangeRequest<A: Serialize> {
    pub action: A,
    pub nonce: u64,
    pub signature: Signature,
    pub vault_address: Option<Address>,
    pub expires_after: Option<u64>,
}

/// Successful `/exchange` response body (`{"status":"ok","response":{…}}`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ExchangeOk {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub data: Option<ExchangeData>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ExchangeData {
    #[serde(default)]
    pub statuses: Vec<Value>,
}

impl ExchangeOk {
    /// Per-order / per-cancel results, in request order.
    pub fn statuses(&self) -> Vec<ActionStatus> {
        self.data.as_ref().map(|d| d.statuses.iter().map(ActionStatus::from_value).collect()).unwrap_or_default()
    }
}

/// Outcome of one element of a batch. Note that `/exchange` answers `"status":"ok"` for a
/// batch even when individual orders fail; always check each status.
#[derive(Debug, Clone, PartialEq)]
pub enum ActionStatus {
    Resting { oid: u64, cloid: Option<Cloid> },
    Filled { oid: u64, total_sz: Decimal, avg_px: Decimal, cloid: Option<Cloid> },
    Success,
    WaitingForFill,
    WaitingForTrigger,
    Error(String),
    Unknown(Value),
}

impl ActionStatus {
    pub fn from_value(v: &Value) -> Self {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Resting {
            oid: u64,
            #[serde(default)]
            cloid: Option<Cloid>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Filled {
            oid: u64,
            total_sz: Decimal,
            avg_px: Decimal,
            #[serde(default)]
            cloid: Option<Cloid>,
        }

        match v {
            Value::String(s) => match s.as_str() {
                "success" => Self::Success,
                "waitingForFill" => Self::WaitingForFill,
                "waitingForTrigger" => Self::WaitingForTrigger,
                _ => Self::Unknown(v.clone()),
            },
            Value::Object(m) => {
                if let Some(e) = m.get("error").and_then(Value::as_str) {
                    return Self::Error(e.to_owned());
                }
                if let Some(r) = m.get("resting").and_then(|r| Resting::deserialize(r).ok()) {
                    return Self::Resting { oid: r.oid, cloid: r.cloid };
                }
                if let Some(f) = m.get("filled").and_then(|f| Filled::deserialize(f).ok()) {
                    return Self::Filled { oid: f.oid, total_sz: f.total_sz, avg_px: f.avg_px, cloid: f.cloid };
                }
                Self::Unknown(v.clone())
            }
            _ => Self::Unknown(v.clone()),
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Self::Error(_))
    }
}

/// Parse a raw `/exchange` body: `{"status":"ok",...}` or `{"status":"err","response":"msg"}`.
pub fn parse_exchange_response(body: &Value) -> Result<ExchangeOk> {
    match body.get("status").and_then(Value::as_str) {
        Some("ok") => {
            let resp =
                body.get("response").ok_or_else(|| Error::Rejected(format!("ok status without response: {body}")))?;
            Ok(ExchangeOk::deserialize(resp)?)
        }
        Some("err") => Err(Error::Rejected(
            body.get("response")
                .map(|r| r.as_str().map(str::to_owned).unwrap_or_else(|| r.to_string()))
                .unwrap_or_else(|| body.to_string()),
        )),
        _ => Err(Error::Rejected(format!("unexpected response: {body}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_mixed_order_statuses() {
        let body = json!({
            "status": "ok",
            "response": {"type": "order", "data": {"statuses": [
                {"resting": {"oid": 77738308}},
                {"filled": {"totalSz": "0.02", "avgPx": "1891.4", "oid": 77747314}},
                {"error": "Order must have minimum value of $10."},
                "success"
            ]}}
        });
        let ok = parse_exchange_response(&body).unwrap();
        let st = ok.statuses();
        assert_eq!(st[0], ActionStatus::Resting { oid: 77738308, cloid: None });
        assert!(matches!(st[1], ActionStatus::Filled { oid: 77747314, .. }));
        assert!(st[2].is_error());
        assert_eq!(st[3], ActionStatus::Success);
    }

    #[test]
    fn parses_err_and_default() {
        let err = parse_exchange_response(&json!({"status": "err", "response": "User or API Wallet does not exist."}));
        assert!(matches!(err, Err(Error::Rejected(m)) if m.contains("does not exist")));
        let ok = parse_exchange_response(&json!({"status": "ok", "response": {"type": "default"}})).unwrap();
        assert!(ok.statuses().is_empty());
    }
}
