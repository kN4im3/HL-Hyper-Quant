//! Target-position executor.
//!
//! Each tick it compares the target with the effective position and working orders, and
//! returns at most one action per coin:
//! 1. Rest a post-only (ALO) order at the best bid (to buy) or best ask (to sell): maker fee.
//! 2. If the book moves away, cancel and re-quote (at most every `requote_interval_ms`).
//! 3. If the target is still not reached after `passive_timeout_ms`, cross the spread with an
//!    IOC limited to `max_cross_slippage_bps` beyond the touch.
//!
//! It waits while an order is pending (sent but not acknowledged) so it never stacks orders.
//! A reversal (long → short or back) is done in two steps: first close the position with a
//! reduce-only order, then open the other side. No single order is larger than one side's
//! target, so each fits the same order-size limit as an ordinary entry.

use std::collections::HashMap;

use hl_client::AssetInfo;
use hl_client::Cloid;
use hl_client::types::exchange::Tif;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

use crate::types::{Order, OrderIntent, OrderStatus, Quote, Side};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExecConfig {
    /// Differences smaller than this (USD) are left alone; the exchange minimum is $10.
    #[serde(default = "d_min_notional")]
    pub min_order_notional: Decimal,
    /// Rest passively this long before crossing the spread.
    #[serde(default = "d_passive_timeout")]
    pub passive_timeout_ms: u64,
    /// Minimum time between re-quotes of a resting order.
    #[serde(default = "d_requote")]
    pub requote_interval_ms: u64,
    /// Minimum time between any two actions on one coin.
    #[serde(default = "d_min_action")]
    pub min_action_interval_ms: u64,
    /// IOC limit beyond the touch when crossing, in basis points.
    #[serde(default = "d_slippage")]
    pub max_cross_slippage_bps: Decimal,
}

fn d_min_notional() -> Decimal {
    Decimal::from(11)
}
fn d_passive_timeout() -> u64 {
    60_000
}
fn d_requote() -> u64 {
    5_000
}
fn d_min_action() -> u64 {
    1_000
}
fn d_slippage() -> Decimal {
    Decimal::from(30)
}

impl Default for ExecConfig {
    fn default() -> Self {
        Self {
            min_order_notional: d_min_notional(),
            passive_timeout_ms: d_passive_timeout(),
            requote_interval_ms: d_requote(),
            min_action_interval_ms: d_min_action(),
            max_cross_slippage_bps: d_slippage(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ExecAction {
    Place { intent: OrderIntent, reason: &'static str },
    Cancel { cloid: Cloid, coin: String, asset: u32, reason: &'static str },
}

#[derive(Debug, Clone, Copy)]
struct CoinState {
    target: Decimal,
    since_ms: u64,
    last_action_ms: Option<u64>,
}

#[derive(Debug, Default)]
pub struct Executor {
    cfg: ExecConfig,
    coins: HashMap<String, CoinState>,
}

impl Executor {
    pub fn new(cfg: ExecConfig) -> Self {
        Self { cfg, coins: HashMap::new() }
    }

    pub fn config(&self) -> &ExecConfig {
        &self.cfg
    }

    pub fn target(&self, coin: &str) -> Option<Decimal> {
        self.coins.get(coin).map(|s| s.target)
    }

    /// Set the target position (signed base units). Changing it restarts the passive phase.
    pub fn set_target(&mut self, coin: &str, target: Decimal, now: u64) {
        let s = self.coins.entry(coin.to_owned()).or_insert(CoinState { target, since_ms: now, last_action_ms: None });
        if s.target != target {
            s.target = target;
            s.since_ms = now;
        }
    }

    pub fn plan(
        &mut self,
        asset: &AssetInfo,
        position: Decimal,
        working: &[&Order],
        quote: Option<Quote>,
        now: u64,
    ) -> Option<ExecAction> {
        let cfg = &self.cfg;
        let st = self.coins.get_mut(&asset.coin)?;
        let q = quote?;
        if q.bid <= Decimal::ZERO || q.ask <= q.bid {
            return None;
        }
        // Never act on top of an unacknowledged order or cancel.
        if working.iter().any(|o| matches!(o.status, OrderStatus::PendingNew | OrderStatus::PendingCancel)) {
            return None;
        }
        if st.last_action_ms.is_some_and(|t| now.saturating_sub(t) < cfg.min_action_interval_ms) {
            return None;
        }

        let cancel = |o: &Order, reason: &'static str| ExecAction::Cancel {
            cloid: o.cloid,
            coin: o.intent.coin.clone(),
            asset: o.intent.asset,
            reason,
        };
        let mid = q.mid();
        // Reversal: close first, unless what is left to close is too small to trade on its own
        // (e.g. a partially filled close); that remainder is folded into the opening order,
        // otherwise it would be skipped as "reached" and the reversal would never proceed.
        let reversing = !position.is_zero() && !st.target.is_zero() && Side::of(st.target) != Side::of(position);
        let dust = position.abs() * mid < cfg.min_order_notional;
        let step_target = if reversing && !dust { Decimal::ZERO } else { st.target };
        let delta = step_target - position;
        let side = Side::of(delta);
        let qty = asset.round_sz(delta.abs());

        let action = if qty.is_zero() || qty * mid < cfg.min_order_notional {
            working.first().map(|o| cancel(o, "target reached"))
        } else if working.len() > 1 {
            working.first().map(|o| cancel(o, "more than one working order"))
        } else {
            let aggressive = now.saturating_sub(st.since_ms) >= cfg.passive_timeout_ms;
            let (px, tif) = if aggressive {
                let slip = cfg.max_cross_slippage_bps / Decimal::from(10_000);
                match side {
                    Side::Buy => (
                        asset.round_px_with(q.ask * (Decimal::ONE + slip), RoundingStrategy::ToNegativeInfinity),
                        Tif::Ioc,
                    ),
                    Side::Sell => (
                        asset.round_px_with(q.bid * (Decimal::ONE - slip), RoundingStrategy::ToPositiveInfinity),
                        Tif::Ioc,
                    ),
                }
            } else {
                match side {
                    Side::Buy => (q.bid, Tif::Alo),
                    Side::Sell => (q.ask, Tif::Alo),
                }
            };
            match working.first() {
                Some(o) if o.intent.side != side => Some(cancel(o, "wrong side")),
                Some(o) if o.remaining() != qty => Some(cancel(o, "size changed")),
                Some(o) if o.intent.tif == Tif::Alo && (aggressive || o.intent.px != px) => {
                    let since = st.last_action_ms.map_or(u64::MAX, |t| now.saturating_sub(t));
                    (since >= cfg.requote_interval_ms)
                        .then(|| cancel(o, if aggressive { "passive timeout: cross" } else { "requote" }))
                }
                Some(_) => None,
                None => {
                    let reduce_only = !position.is_zero() && Side::of(position) != side && qty <= position.abs();
                    Some(ExecAction::Place {
                        intent: OrderIntent {
                            coin: asset.coin.clone(),
                            asset: asset.asset,
                            side,
                            px,
                            sz: qty,
                            tif,
                            reduce_only,
                        },
                        reason: if aggressive { "cross" } else { "join" },
                    })
                }
            }
        };
        if action.is_some() {
            st.last_action_ms = Some(now);
        }
        action
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hl_client::AssetKind;
    use rust_decimal_macros::dec;

    fn btc() -> AssetInfo {
        AssetInfo {
            coin: "BTC".into(),
            asset: 0,
            sz_decimals: 5,
            max_leverage: 40,
            only_isolated: false,
            is_delisted: false,
            kind: AssetKind::Perp { dex: String::new() },
        }
    }

    fn quote(now: u64) -> Option<Quote> {
        Some(Quote { bid: dec!(47000), ask: dec!(47001), recv_ms: now })
    }

    fn order(side: Side, px: Decimal, sz: Decimal, tif: Tif, status: OrderStatus) -> Order {
        Order {
            cloid: Cloid::from_u128(1),
            intent: OrderIntent { coin: "BTC".into(), asset: 0, side, px, sz, tif, reduce_only: false },
            status,
            oid: Some(1),
            filled: dec!(0),
            fill_msgs: dec!(0),
            reported_filled: dec!(0),
            created_ms: 0,
            updated_ms: 0,
            note: None,
            cancel_unsettled: false,
        }
    }

    fn exec() -> Executor {
        let mut e = Executor::new(ExecConfig::default());
        e.set_target("BTC", dec!(0.02), 0);
        e
    }

    #[test]
    fn joins_best_bid_post_only() {
        let mut e = exec();
        let a = e.plan(&btc(), dec!(0), &[], quote(0), 0).unwrap();
        let ExecAction::Place { intent, reason } = a else { panic!() };
        assert_eq!((intent.side, intent.px, intent.sz, intent.tif), (Side::Buy, dec!(47000), dec!(0.02), Tif::Alo));
        assert!(!intent.reduce_only);
        assert_eq!(reason, "join");
        // Throttled right after acting.
        assert_eq!(e.plan(&btc(), dec!(0), &[], quote(500), 500), None);
    }

    #[test]
    fn waits_for_pending_and_requotes_when_book_moves() {
        let mut e = exec();
        let pending = order(Side::Buy, dec!(47000), dec!(0.02), Tif::Alo, OrderStatus::PendingNew);
        assert_eq!(e.plan(&btc(), dec!(0), &[&pending], quote(0), 0), None);

        let resting = order(Side::Buy, dec!(46990), dec!(0.02), Tif::Alo, OrderStatus::Open);
        let a = e.plan(&btc(), dec!(0), &[&resting], quote(10_000), 10_000).unwrap();
        assert!(matches!(a, ExecAction::Cancel { reason: "requote", .. }));
        // Within requote interval: hold.
        assert_eq!(e.plan(&btc(), dec!(0), &[&resting], quote(12_000), 12_000), None);
        // Resting at the touch already: nothing to do.
        let at_touch = order(Side::Buy, dec!(47000), dec!(0.02), Tif::Alo, OrderStatus::Open);
        assert_eq!(e.plan(&btc(), dec!(0), &[&at_touch], quote(20_000), 20_000), None);
    }

    #[test]
    fn crosses_with_capped_ioc_after_timeout() {
        let mut e = exec();
        let resting = order(Side::Buy, dec!(47000), dec!(0.02), Tif::Alo, OrderStatus::Open);
        let a = e.plan(&btc(), dec!(0), &[&resting], quote(61_000), 61_000).unwrap();
        assert!(matches!(a, ExecAction::Cancel { reason: "passive timeout: cross", .. }));
        let ExecAction::Place { intent, .. } = e.plan(&btc(), dec!(0), &[], quote(63_000), 63_000).unwrap() else {
            panic!()
        };
        assert_eq!(intent.tif, Tif::Ioc);
        // 47001 × 1.003 = 47142.003 → rounded down to a valid tick (5 sig figs): 47142.
        assert_eq!(intent.px, dec!(47142));
    }

    #[test]
    fn closing_is_reduce_only_and_reversal_is_not() {
        let mut e = exec();
        e.set_target("BTC", dec!(0), 0);
        let ExecAction::Place { intent, .. } = e.plan(&btc(), dec!(0.02), &[], quote(0), 0).unwrap() else { panic!() };
        assert_eq!((intent.side, intent.px, intent.reduce_only), (Side::Sell, dec!(47001), true));

        // Reversal: close first (reduce-only), then open the other side once flat.
        let mut e = exec();
        e.set_target("BTC", dec!(-0.02), 0);
        let ExecAction::Place { intent, .. } = e.plan(&btc(), dec!(0.02), &[], quote(0), 0).unwrap() else { panic!() };
        assert_eq!((intent.side, intent.sz, intent.reduce_only), (Side::Sell, dec!(0.02), true));
        let ExecAction::Place { intent, .. } = e.plan(&btc(), dec!(0), &[], quote(2_000), 2_000).unwrap() else {
            panic!()
        };
        assert_eq!((intent.side, intent.sz, intent.reduce_only), (Side::Sell, dec!(0.02), false));
    }

    #[test]
    fn reversal_folds_a_too_small_remainder_into_the_opening_order() {
        // A partially filled close left 0.0001 BTC (≈ $4.70, below the $11 minimum).
        let mut e = exec();
        e.set_target("BTC", dec!(-0.02), 0);
        let ExecAction::Place { intent, .. } = e.plan(&btc(), dec!(0.0001), &[], quote(0), 0).unwrap() else {
            panic!("a dust remainder must not stall the reversal")
        };
        assert_eq!((intent.side, intent.sz, intent.reduce_only), (Side::Sell, dec!(0.0201), false));
    }

    #[test]
    fn cancels_when_target_reached_or_side_or_size_changes() {
        let mut e = exec();
        let resting = order(Side::Buy, dec!(47000), dec!(0.02), Tif::Alo, OrderStatus::Open);
        // Position already at target: leftover order is cancelled.
        assert!(matches!(
            e.plan(&btc(), dec!(0.02), &[&resting], quote(0), 0),
            Some(ExecAction::Cancel { reason: "target reached", .. })
        ));
        // Tiny remaining difference (< $11) is ignored.
        let mut e = exec();
        assert_eq!(e.plan(&btc(), dec!(0.0199), &[], quote(0), 0), None);
        // Target flipped: resting buy is on the wrong side.
        let mut e = exec();
        e.set_target("BTC", dec!(-0.02), 0);
        assert!(matches!(
            e.plan(&btc(), dec!(0), &[&resting], quote(0), 0),
            Some(ExecAction::Cancel { reason: "wrong side", .. })
        ));
        // Partially filled position changes the needed size.
        let mut e = exec();
        e.set_target("BTC", dec!(0.05), 0);
        assert!(matches!(
            e.plan(&btc(), dec!(0), &[&resting], quote(0), 0),
            Some(ExecAction::Cancel { reason: "size changed", .. })
        ));
    }

    #[test]
    fn no_target_or_no_quote_means_no_action() {
        let mut e = Executor::new(ExecConfig::default());
        assert_eq!(e.plan(&btc(), dec!(0), &[], quote(0), 0), None);
        let mut e = exec();
        assert_eq!(e.plan(&btc(), dec!(0), &[], None, 0), None);
    }
}
