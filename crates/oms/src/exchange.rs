//! The exchange as the engine sees it, and the Hyperliquid implementation.
//!
//! Request/response calls go through [`ExchangeApi`]. Pushed events (fills and order status
//! changes) arrive separately as [`ExchangeEvent`]s on a channel: from the WebSocket for
//! Hyperliquid ([`events_from_ws`]), or straight from the simulator.

use std::collections::HashMap;

use hl_client::types::exchange::{ActionStatus, OrderRequest};
use hl_client::types::ws::WsMessage;
use hl_client::{Address, Cloid, ExchangeClient, InfoClient, Result};
use rust_decimal::Decimal;

use crate::types::{AccountSnapshot, ExchangeOrder, Fill, OrderIntent, OrderUpdate};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExchangeEvent {
    Fill(Fill),
    OrderUpdate(OrderUpdate),
}

#[allow(async_fn_in_trait)]
pub trait ExchangeApi {
    /// Place orders; one status per order, in order.
    async fn place(&self, orders: &[(Cloid, OrderIntent)]) -> Result<Vec<ActionStatus>>;
    /// Cancel by client order id: `(asset, cloid)`.
    async fn cancel(&self, cancels: &[(u32, Cloid)]) -> Result<Vec<ActionStatus>>;
    /// Dead-man switch: cancel everything at `at_ms` unless pushed back. `None` clears it.
    async fn schedule_cancel(&self, at_ms: Option<u64>) -> Result<()>;
    /// Positions, open orders and equity: the source of truth for reconciliation.
    async fn snapshot(&self) -> Result<AccountSnapshot>;
}

/// Hyperliquid over REST. Reads are made for `user` (the trading account, not the agent key).
pub struct HlExchange {
    pub exchange: ExchangeClient,
    pub info: InfoClient,
    pub user: Address,
    /// Perp DEXs whose positions and orders to read: `""` (default) plus any HIP-3 DEXs traded.
    pub dexs: Vec<String>,
}

impl ExchangeApi for HlExchange {
    async fn place(&self, orders: &[(Cloid, OrderIntent)]) -> Result<Vec<ActionStatus>> {
        let reqs: Vec<OrderRequest> = orders
            .iter()
            .map(|(cloid, o)| {
                OrderRequest::limit(o.asset, o.side.is_buy(), o.px, o.sz, o.tif)
                    .reduce_only(o.reduce_only)
                    .with_cloid(*cloid)
            })
            .collect();
        self.exchange.place_orders(&reqs, Default::default()).await
    }

    async fn cancel(&self, cancels: &[(u32, Cloid)]) -> Result<Vec<ActionStatus>> {
        self.exchange.cancel_by_cloid(cancels).await
    }

    async fn schedule_cancel(&self, at_ms: Option<u64>) -> Result<()> {
        self.exchange.schedule_cancel(at_ms).await
    }

    /// Open orders are read **before** positions (two requests, not one consistent read). An
    /// order that fills in between then shows both as resting and in the position: counted
    /// twice, which errs on the safe side (its reservation is kept and the position mismatch
    /// holds new orders until explained). The other order would show it in neither, and
    /// reconcile would release its reservation as if it had never filled.
    async fn snapshot(&self) -> Result<AccountSnapshot> {
        let mut snap = AccountSnapshot { time: hl_client::nonce::now_ms(), ..Default::default() };
        for dex in &self.dexs {
            let open_orders = self.info.open_orders(self.user, dex).await?;
            let state = self.info.clearinghouse_state(self.user, dex).await?;
            snap.as_of.insert(dex.clone(), state.time.unwrap_or(snap.time));
            snap.equity += state.margin_summary.account_value;
            for p in state.asset_positions {
                let p = p.position;
                if !p.szi.is_zero() {
                    if p.position_value > Decimal::ZERO {
                        snap.marks.insert(p.coin.clone(), p.position_value / p.szi.abs());
                    }
                    snap.positions.insert(p.coin, p.szi);
                }
            }
            for o in open_orders {
                snap.open_orders.push(ExchangeOrder {
                    side: o.side.into(),
                    px: o.limit_px,
                    remaining_sz: o.sz,
                    orig_sz: o.orig_sz.unwrap_or(o.sz),
                    oid: o.oid,
                    cloid: o.cloid,
                    coin: o.coin,
                });
            }
        }
        Ok(snap)
    }
}

/// Turn a WebSocket message into exchange events.
///
/// The `userFills` snapshot sent after every (re)subscribe repeats recent history; only fills
/// at or after `since_ms` are passed on (the OMS drops duplicates by trade id), so fills missed
/// during a disconnect are recovered without replaying older ones.
pub fn events_from_ws(msg: &WsMessage, since_ms: u64) -> Vec<ExchangeEvent> {
    match msg {
        WsMessage::UserFills(u) => u
            .fills
            .iter()
            .filter(|f| !u.is_snapshot || f.time >= since_ms)
            .map(|f| ExchangeEvent::Fill(Fill::from_hl(f)))
            .collect(),
        WsMessage::OrderUpdates(v) => v.iter().map(|u| ExchangeEvent::OrderUpdate(OrderUpdate::from_hl(u))).collect(),
        _ => Vec::new(),
    }
}

/// Sum of absolute position notional, given marks per coin.
pub fn gross_notional(positions: &HashMap<String, Decimal>, marks: &HashMap<String, Decimal>) -> Decimal {
    positions.iter().map(|(c, q)| q.abs() * marks.get(c).copied().unwrap_or_default()).sum()
}
