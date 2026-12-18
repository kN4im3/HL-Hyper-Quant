use std::collections::HashMap;

use hl_client::Cloid;
use hl_client::types::exchange::Tif;
use rust_decimal::Decimal;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn sign(self) -> Decimal {
        match self {
            Side::Buy => Decimal::ONE,
            Side::Sell => Decimal::NEGATIVE_ONE,
        }
    }

    pub fn is_buy(self) -> bool {
        self == Side::Buy
    }

    pub fn of(qty: Decimal) -> Self {
        if qty >= Decimal::ZERO { Side::Buy } else { Side::Sell }
    }
}

impl From<hl_client::types::info::Side> for Side {
    fn from(s: hl_client::types::info::Side) -> Self {
        match s {
            hl_client::types::info::Side::Bid => Side::Buy,
            hl_client::types::info::Side::Ask => Side::Sell,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum OrderStatus {
    /// Sent, no answer yet.
    PendingNew,
    /// Resting on the book.
    Open,
    /// Cancel sent, not confirmed.
    PendingCancel,
    Filled,
    Canceled,
    Rejected,
}

impl OrderStatus {
    /// Still able to trade (or not yet known not to be).
    pub fn is_working(self) -> bool {
        matches!(self, OrderStatus::PendingNew | OrderStatus::Open | OrderStatus::PendingCancel)
    }
}

/// What the executor wants to send. Price and size must already be on tick / lot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrderIntent {
    pub coin: String,
    pub asset: u32,
    pub side: Side,
    pub px: Decimal,
    pub sz: Decimal,
    #[serde(serialize_with = "ser_tif")]
    pub tif: Tif,
    pub reduce_only: bool,
}

fn ser_tif<S: serde::Serializer>(t: &Tif, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(match t {
        Tif::Alo => "Alo",
        Tif::Ioc => "Ioc",
        Tif::Gtc => "Gtc",
    })
}

impl OrderIntent {
    pub fn notional(&self) -> Decimal {
        self.px * self.sz
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Order {
    pub cloid: Cloid,
    pub intent: OrderIntent,
    pub status: OrderStatus,
    pub oid: Option<u64>,
    /// Filled quantity known to be in our positions: from fill messages, or from executions a
    /// position adopted from the exchange already contained.
    pub filled: Decimal,
    /// Total of the fill messages seen for this order, whatever their time. Lets a replayed fill
    /// that an adopted position already contained bring `filled` up to date without counting
    /// the same execution twice.
    pub fill_msgs: Decimal,
    /// Filled quantity the exchange has reported in responses / order updates, which can run
    /// ahead of fill messages. The difference is "unconfirmed" and counted by the executor.
    pub reported_filled: Decimal,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub note: Option<String>,
    /// Cancelled by a cancel answer, which does not say how much filled first. Until an order
    /// update or a reconcile tells, its remaining size stays reserved as if still working.
    pub cancel_unsettled: bool,
}

impl Order {
    pub fn remaining(&self) -> Decimal {
        (self.intent.sz - self.filled.max(self.reported_filled)).max(Decimal::ZERO)
    }

    /// Working, or cancelled with a possible fill not yet accounted for: may still add exposure.
    pub fn reserves(&self) -> bool {
        self.status.is_working() || self.cancel_unsettled
    }

    /// Remaining quantity with sign (+ buy, − sell) while working, else zero.
    pub fn signed_working(&self) -> Decimal {
        if self.status.is_working() { self.intent.side.sign() * self.remaining() } else { Decimal::ZERO }
    }

    /// Signed fills reported by the exchange but not yet seen as fill messages.
    pub fn signed_unconfirmed(&self) -> Decimal {
        self.intent.side.sign() * (self.reported_filled - self.filled).max(Decimal::ZERO)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Fill {
    pub coin: String,
    pub side: Side,
    pub px: Decimal,
    pub sz: Decimal,
    pub fee: Decimal,
    pub time: u64,
    pub oid: u64,
    pub cloid: Option<Cloid>,
    /// Trade id: unique per fill, used to drop duplicates.
    pub tid: u64,
    /// True if the fill took liquidity.
    pub crossed: bool,
}

impl Fill {
    pub fn from_hl(f: &hl_client::types::info::Fill) -> Self {
        Self {
            coin: f.coin.clone(),
            side: f.side.into(),
            px: f.px,
            sz: f.sz,
            fee: f.fee,
            time: f.time,
            oid: f.oid,
            cloid: f.cloid,
            // Older fill records may lack a tid; fall back to a value derived from oid and time.
            tid: f.tid.unwrap_or(f.oid ^ f.time.rotate_left(32)),
            crossed: f.crossed,
        }
    }
}

/// Order status pushed by the exchange (`orderUpdates`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrderUpdate {
    pub coin: String,
    pub oid: u64,
    pub cloid: Option<Cloid>,
    /// `open`, `filled`, `canceled`, `rejected`, `marginCanceled`, …
    pub status: String,
    pub orig_sz: Decimal,
    pub remaining_sz: Decimal,
    pub time: u64,
}

impl OrderUpdate {
    pub fn from_hl(u: &hl_client::ws::OrderUpdate) -> Self {
        Self {
            coin: u.order.coin.clone(),
            oid: u.order.oid,
            cloid: u.order.cloid,
            status: u.status.clone(),
            orig_sz: u.order.orig_sz.unwrap_or(u.order.sz),
            remaining_sz: u.order.sz,
            time: u.status_timestamp,
        }
    }
}

/// An order resting on the exchange, as reported by a snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExchangeOrder {
    pub coin: String,
    pub side: Side,
    pub px: Decimal,
    pub remaining_sz: Decimal,
    pub orig_sz: Decimal,
    pub oid: u64,
    pub cloid: Option<Cloid>,
}

/// Account state straight from the exchange: the source of truth for reconciliation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AccountSnapshot {
    pub time: u64,
    pub equity: Decimal,
    /// Signed size per coin; flat coins may be absent.
    pub positions: HashMap<String, Decimal>,
    pub open_orders: Vec<ExchangeOrder>,
    /// Exchange time each perp DEX's state was read at (`""` = default DEX). Fills at or before
    /// it are already included in `positions`. DEXs missing here fall back to `time`.
    pub as_of: HashMap<String, u64>,
    /// Mark price of each coin with a position, as the exchange values it (position value ÷
    /// size). Prices positions in coins the engine has no market data for, such as manual
    /// trades or markets removed from the config.
    pub marks: HashMap<String, Decimal>,
}

/// Money moved into (positive) or out of (negative) the perp DEXs whose equity the engine
/// tracks, other than by trading or funding: deposits, withdrawals, transfers. The kill switch
/// must not read these as profit or loss.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Transfer {
    /// Exchange time.
    pub time: u64,
    /// Unique per entry (hash plus details): the same entry can be read twice across windows.
    pub id: String,
    /// The exchange's name for it: `deposit`, `withdraw`, `send`, …
    pub kind: String,
    /// `None`: a kind the engine does not know how to value. It may still move the equity.
    pub amount: Option<Decimal>,
}

/// Best bid / ask with the local time it was received.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Quote {
    pub bid: Decimal,
    pub ask: Decimal,
    pub recv_ms: u64,
}

impl Quote {
    pub fn mid(&self) -> Decimal {
        (self.bid + self.ask) / Decimal::TWO
    }

    pub fn age_ms(&self, now: u64) -> u64 {
        now.saturating_sub(self.recv_ms)
    }
}
