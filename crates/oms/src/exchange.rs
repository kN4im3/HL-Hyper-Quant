//! The exchange as the engine sees it, and the Hyperliquid implementation.
//!
//! Request/response calls go through [`ExchangeApi`]. Pushed events (fills and order status
//! changes) arrive separately as [`ExchangeEvent`]s on a channel: from the WebSocket for
//! Hyperliquid ([`events_from_ws`]), or straight from the simulator.

use std::collections::HashMap;

use hl_client::types::exchange::{ActionStatus, OrderRequest};
use hl_client::types::info::LedgerDelta;
use hl_client::types::ws::WsMessage;
use hl_client::{Address, Cloid, ExchangeClient, InfoClient, Result};
use rust_decimal::Decimal;

use crate::types::{AccountSnapshot, ExchangeOrder, Fill, OrderIntent, OrderUpdate, Transfer};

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
    /// Deposits, withdrawals and transfers with exchange time in `[start_ms, end_ms]`, oldest
    /// first. Entries at the window edges may be returned again by the next window.
    async fn transfers(&self, start_ms: u64, end_ms: u64) -> Result<Vec<Transfer>>;
}

/// Most entries one ledger request returns.
const LEDGER_PAGE: usize = 2000;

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

    async fn transfers(&self, start_ms: u64, end_ms: u64) -> Result<Vec<Transfer>> {
        let mut out: Vec<Transfer> = Vec::new();
        let mut ids = std::collections::HashSet::new();
        let mut start = start_ms;
        loop {
            let page = self.info.ledger_updates(self.user, start, Some(end_ms)).await?;
            let full = page.len() >= LEDGER_PAGE;
            let last = page.last().map(|u| u.time);
            for u in page {
                let id = format!("{}:{}:{}", u.time, u.hash, serde_json::to_string(&u.delta).unwrap_or_default());
                if !ids.insert(id.clone()) {
                    continue;
                }
                out.push(Transfer {
                    time: u.time,
                    amount: transfer_amount(&u.delta, self.user, &self.dexs),
                    kind: u.delta.kind,
                    id,
                });
            }
            // A full page may have more after it: ask again from its last entry (repeats at that
            // millisecond are skipped above). Stop if a page cannot move the window forward.
            match last {
                Some(t) if full && t > start => start = t,
                _ => break,
            }
        }
        Ok(out)
    }
}

/// How much a ledger entry moved into (+) or out of (−) the equity of `dexs` (the perp DEXs the
/// engine sums), seen from account `me`. `Some(0)` for entries that move no perp money or whose
/// effect is real profit or loss (liquidations); `None` for kinds not known here.
///
/// Transfer fees paid by the sender are counted as moved out; withdrawal fees come out of the
/// amount sent. Vault payouts to leaders and depositors (`vaultDistribution`,
/// `vaultLeaderCommission`) are left unknown: which side of them an account is on cannot be
/// told reliably from the entry.
pub fn transfer_amount(d: &LedgerDelta, me: Address, dexs: &[String]) -> Option<Decimal> {
    let usdc = d.usdc.unwrap_or_default();
    let fee = d.fee.unwrap_or_default();
    let from_me = d.user == Some(me);
    let to_me = d.destination == Some(me);
    let ours = |dex: &Option<String>| dex.as_deref().is_some_and(|x| dexs.iter().any(|d| d == x));
    // Default perp DEX: deposits, withdrawals and USD transfers land here.
    let main = dexs.iter().any(|d| d.is_empty());
    let on_main = |amount: Decimal| if main { amount } else { Decimal::ZERO };
    let amount = match d.kind.as_str() {
        "deposit" => on_main(usdc),
        "withdraw" => on_main(-usdc),
        "accountClassTransfer" => on_main(if d.to_perp? { usdc } else { -usdc }),
        "internalTransfer" | "subAccountTransfer" => {
            let out = if from_me { usdc + fee } else { Decimal::ZERO };
            let inn = if to_me { usdc } else { Decimal::ZERO };
            on_main(inn - out)
        }
        "send" => {
            let v = d.usdc_value?;
            let out = if from_me && ours(&d.source_dex) { v } else { Decimal::ZERO };
            let inn = if to_me && ours(&d.destination_dex) { v } else { Decimal::ZERO };
            inn - out
        }
        // `vault` is our address when the engine trades a vault: others deposit into it.
        "vaultDeposit" => on_main(if d.vault == Some(me) { usdc } else { -usdc }),
        "vaultWithdraw" => on_main(if d.vault == Some(me) { -d.requested_usd? } else { d.net_withdrawn_usd? }),
        "vaultCreate" => on_main(-(usdc + fee)),
        // Losses, not transfers.
        "liquidation" => Decimal::ZERO,
        // Spot balances only.
        "spotTransfer" | "rewardsClaim" | "deployGasAuction" | "cStakingTransfer" | "borrowLend" | "spotGenesis" => {
            Decimal::ZERO
        }
        _ => return None,
    };
    Some(amount)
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

#[cfg(test)]
mod tests {
    use super::*;
    use hl_client::types::info::LedgerUpdate;
    use rust_decimal_macros::dec;

    const ME: &str = "0x00000000000000000000000000000000000000aa";
    const OTHER: &str = "0x00000000000000000000000000000000000000bb";

    fn amount(delta: serde_json::Value, dexs: &[&str]) -> Option<Decimal> {
        let u: LedgerUpdate =
            serde_json::from_value(serde_json::json!({"time": 1, "hash": "0x01", "delta": delta})).unwrap();
        let dexs: Vec<String> = dexs.iter().map(|d| d.to_string()).collect();
        transfer_amount(&u.delta, ME.parse().unwrap(), &dexs)
    }

    #[test]
    fn values_deposits_withdrawals_and_transfers_from_our_side() {
        use serde_json::json;
        let both = &["", "xyz"];
        assert_eq!(amount(json!({"type": "deposit", "usdc": "500"}), both), Some(dec!(500)));
        assert_eq!(amount(json!({"type": "withdraw", "usdc": "200", "nonce": 1, "fee": "1"}), both), Some(dec!(-200)));
        assert_eq!(
            amount(json!({"type": "accountClassTransfer", "usdc": "50", "toPerp": false}), both),
            Some(dec!(-50))
        );
        assert_eq!(amount(json!({"type": "accountClassTransfer", "usdc": "50", "toPerp": true}), both), Some(dec!(50)));
        let usd_send = |from: &str, to: &str| json!({"type": "internalTransfer", "usdc": "30", "user": from, "destination": to, "fee": "1"});
        assert_eq!(amount(usd_send(ME, OTHER), both), Some(dec!(-31)));
        assert_eq!(amount(usd_send(OTHER, ME), both), Some(dec!(30)));
        let send = |from: &str, to: &str, src: &str, dst: &str| {
            json!({"type": "send", "user": from, "destination": to, "sourceDex": src, "destinationDex": dst,
                "token": "USDC", "amount": "40", "usdcValue": "40", "fee": "0", "nativeTokenFee": "0", "nonce": 1,
                "feeToken": ""})
        };
        // Between two DEXs we both read: nothing moved in or out.
        assert_eq!(amount(send(ME, ME, "", "xyz"), both), Some(dec!(0)));
        // To a DEX we do not read, or to spot: moved out.
        assert_eq!(amount(send(ME, ME, "", "xyz"), &[""]), Some(dec!(-40)));
        assert_eq!(amount(send(ME, ME, "", "spot"), both), Some(dec!(-40)));
        assert_eq!(amount(send(ME, ME, "spot", "xyz"), both), Some(dec!(40)));
        assert_eq!(amount(send(OTHER, ME, "", ""), both), Some(dec!(40)));
        // Vaults: we deposit into someone's, or someone deposits into ours.
        assert_eq!(amount(json!({"type": "vaultDeposit", "vault": OTHER, "usdc": "100"}), both), Some(dec!(-100)));
        assert_eq!(amount(json!({"type": "vaultDeposit", "vault": ME, "usdc": "100"}), both), Some(dec!(100)));
        // A liquidation is a loss, not a transfer; spot-only entries do not touch perp equity.
        let liq = json!({"type": "liquidation", "liquidatedNtlPos": "1000", "accountValue": "10",
            "leverageType": "Cross", "liquidatedPositions": []});
        assert_eq!(amount(liq, both), Some(dec!(0)));
        assert_eq!(
            amount(
                json!({"type": "spotTransfer", "token": "HYPE", "amount": "1", "usdcValue": "30",
            "user": ME, "destination": OTHER, "fee": "0", "nativeTokenFee": "0", "nonce": null, "feeToken": ""}),
                both
            ),
            Some(dec!(0))
        );
        assert_eq!(amount(json!({"type": "brandNew", "usdc": "5"}), both), None);
        assert_eq!(amount(json!({"type": "vaultLeaderCommission", "user": ME, "usdc": "5"}), both), None);
    }
}
