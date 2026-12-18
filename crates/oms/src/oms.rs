//! Order and position book-keeping, and reconciliation against the exchange.

use std::collections::{HashMap, HashSet, VecDeque};

use hl_client::Cloid;
use hl_client::types::exchange::ActionStatus;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::cloid::CloidGen;
use crate::types::{AccountSnapshot, ExchangeOrder, Fill, Order, OrderIntent, OrderStatus, OrderUpdate};

/// Fill ids remembered for de-duplication.
const SEEN_TIDS: usize = 50_000;
/// Finished orders are forgotten this long after their last update.
const KEEP_FINISHED_MS: u64 = 10 * 60_000;

#[derive(Debug)]
pub struct Oms {
    cloids: CloidGen,
    orders: HashMap<Cloid, Order>,
    oid_index: HashMap<u64, Cloid>,
    positions: HashMap<String, Decimal>,
    seen_tids: HashSet<u64>,
    seen_order: VecDeque<u64>,
    /// Exchange position seen at the previous reconcile while it disagreed with ours.
    suspect: HashMap<String, Decimal>,
    /// Fills at or before these times are already in the adopted positions: per DEX, plus a default.
    fill_cutoff: HashMap<String, u64>,
    default_cutoff: Option<u64>,
    /// Per coin: the exchange time of the snapshot whose position was last adopted. Fills at or
    /// before it are inside that position (e.g. replayed after a WebSocket outage).
    coin_cutoff: HashMap<String, u64>,
    /// Open orders on the account that the OMS does not manage (manual, another engine, or our
    /// orphans awaiting cancel), per coin, as of the latest snapshot. They could fill at any
    /// time, so account-wide limits reserve room for them.
    external: HashMap<String, ExternalOrders>,
}

/// Remaining size of unmanaged open orders in one coin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExternalOrders {
    pub buy: Decimal,
    pub sell: Decimal,
    /// Highest limit price among them: values them if the coin has no other price.
    pub max_px: Decimal,
}

fn external_orders<'a>(orders: impl Iterator<Item = &'a ExchangeOrder>) -> HashMap<String, ExternalOrders> {
    let mut out: HashMap<String, ExternalOrders> = HashMap::new();
    for o in orders {
        let e = out.entry(o.coin.clone()).or_default();
        match o.side {
            crate::Side::Buy => e.buy += o.remaining_sz,
            crate::Side::Sell => e.sell += o.remaining_sz,
        }
        e.max_px = e.max_px.max(o.px);
    }
    out
}

/// What a reconciliation found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ReconcileReport {
    pub equity: Decimal,
    /// Orders we thought were working but the exchange no longer has (now marked finished).
    pub missing_orders: Vec<Cloid>,
    /// Orders resting on the exchange with our cloid tag that we do not track: cancel them.
    pub orphan_orders: Vec<ExchangeOrder>,
    /// Orders that are not ours (manual or another engine): left alone.
    pub foreign_orders: Vec<ExchangeOrder>,
    /// Position disagreements seen for the first time (may be in flight): `(coin, ours, exchange)`.
    pub suspect_positions: Vec<(String, Decimal, Decimal)>,
    /// Disagreements that persisted and were resolved by adopting the exchange value.
    pub adopted_positions: Vec<(String, Decimal, Decimal)>,
    /// Cancels that were never confirmed while the order is still on the book: reopened so the
    /// executor can act (and cancel again if it still wants to).
    pub reopened_cancels: Vec<Cloid>,
}

impl ReconcileReport {
    pub fn is_clean(&self) -> bool {
        self.missing_orders.is_empty()
            && self.orphan_orders.is_empty()
            && self.suspect_positions.is_empty()
            && self.adopted_positions.is_empty()
            && self.reopened_cancels.is_empty()
    }
}

impl Oms {
    pub fn new(cloids: CloidGen) -> Self {
        Self {
            cloids,
            orders: HashMap::new(),
            oid_index: HashMap::new(),
            positions: HashMap::new(),
            seen_tids: HashSet::new(),
            seen_order: VecDeque::new(),
            suspect: HashMap::new(),
            fill_cutoff: HashMap::new(),
            default_cutoff: None,
            coin_cutoff: HashMap::new(),
            external: HashMap::new(),
        }
    }

    pub fn is_ours(&self, cloid: &Cloid) -> bool {
        self.cloids.is_ours(cloid)
    }

    pub fn order(&self, cloid: &Cloid) -> Option<&Order> {
        self.orders.get(cloid)
    }

    pub fn orders(&self) -> impl Iterator<Item = &Order> {
        self.orders.values()
    }

    pub fn working_orders(&self, coin: &str) -> Vec<&Order> {
        let mut v: Vec<&Order> =
            self.orders.values().filter(|o| o.intent.coin == coin && o.status.is_working()).collect();
        v.sort_by_key(|o| o.created_ms);
        v
    }

    /// Position from confirmed fills.
    pub fn position(&self, coin: &str) -> Decimal {
        self.positions.get(coin).copied().unwrap_or_default()
    }

    pub fn positions(&self) -> &HashMap<String, Decimal> {
        &self.positions
    }

    /// Position including fills the exchange reported but whose fill messages are still in flight.
    pub fn effective_position(&self, coin: &str) -> Decimal {
        self.position(coin)
            + self.orders.values().filter(|o| o.intent.coin == coin).map(Order::signed_unconfirmed).sum::<Decimal>()
    }

    /// Remaining quantity of working buy orders and of working sell orders (both ≥ 0).
    pub fn working_by_side(&self, coin: &str) -> (Decimal, Decimal) {
        self.orders.values().filter(|o| o.intent.coin == coin && o.reserves()).fold(
            (Decimal::ZERO, Decimal::ZERO),
            |(buy, sell), o| match o.intent.side {
                crate::Side::Buy => (buy + o.remaining(), sell),
                crate::Side::Sell => (buy, sell + o.remaining()),
            },
        )
    }

    /// Unmanaged open orders in `coin` as of the latest snapshot.
    pub fn external_orders(&self, coin: &str) -> ExternalOrders {
        self.external.get(coin).copied().unwrap_or_default()
    }

    /// Largest absolute position `coin` can reach with what is working now, ours and unmanaged
    /// orders alike: any subset of them may fill, so a pending reduction is never assumed to
    /// have happened.
    ///
    /// While the exchange reports a different position that is not yet explained (see
    /// [`Oms::position_unsettled`]), the worse of the two is taken.
    pub fn worst_case_exposure(&self, coin: &str) -> Decimal {
        let (buy, sell) = self.working_by_side(coin);
        let ext = self.external_orders(coin);
        let worst = |pos: Decimal| pos.abs().max((pos + buy + ext.buy).abs()).max((pos - sell - ext.sell).abs());
        let ours = worst(self.effective_position(coin));
        self.suspect.get(coin).map_or(ours, |theirs| ours.max(worst(*theirs)))
    }

    /// The exchange reported a position in `coin` that differs from ours and no fill has
    /// explained it yet (e.g. an order filled while the fill stream was down). Our position may
    /// be stale, so nothing should be placed in `coin` until this clears: when the missing fill
    /// arrives, or when the next reconcile adopts the exchange's position.
    ///
    /// Also true while a cancelled order of `coin` may have filled first (see
    /// [`Order::cancel_unsettled`]).
    pub fn position_unsettled(&self, coin: &str) -> bool {
        self.suspect.contains_key(coin) || self.orders.values().any(|o| o.cancel_unsettled && o.intent.coin == coin)
    }

    /// Every coin with a position, a working order, a reported fill not yet confirmed (e.g. an
    /// IOC that filled on placement) or an unmanaged open order, configured or not.
    pub fn exposed_coins(&self) -> HashSet<String> {
        self.positions
            .iter()
            .filter(|(_, q)| !q.is_zero())
            .map(|(c, _)| c.clone())
            .chain(
                self.orders
                    .values()
                    .filter(|o| o.reserves() || !o.signed_unconfirmed().is_zero())
                    .map(|o| o.intent.coin.clone()),
            )
            .chain(self.external.keys().cloned())
            .chain(self.suspect.keys().cloned())
            .collect()
    }

    /// Signed quantity still working on the book for `coin`.
    pub fn working_qty(&self, coin: &str) -> Decimal {
        self.orders.values().filter(|o| o.intent.coin == coin).map(Order::signed_working).sum()
    }

    /// Take the exchange's positions as ours. Used once at startup, before any order is sent,
    /// so a restart picks up where the previous run left off instead of trading from zero.
    ///
    /// Fill messages can still be queued from before the snapshot (for example from an order
    /// left by the previous run); those with a time at or before the snapshot's are already in
    /// these positions, so [`Oms::on_fill`] records them as seen without applying them again.
    pub fn adopt_snapshot(&mut self, snap: &AccountSnapshot) {
        self.positions = snap.positions.iter().filter(|(_, q)| !q.is_zero()).map(|(c, q)| (c.clone(), *q)).collect();
        self.suspect.clear();
        self.fill_cutoff = snap.as_of.clone();
        self.default_cutoff = Some(snap.time);
        // Nothing is ours yet: every open order is unmanaged.
        self.external = external_orders(snap.open_orders.iter());
    }

    /// True if a fill is already reflected in a position adopted from the exchange, at startup
    /// or by reconciliation.
    fn before_snapshot(&self, f: &Fill) -> bool {
        self.adopted_through(&f.coin, f.time)
    }

    /// True if executions in `coin` up to exchange time `time` are inside a position adopted
    /// from the exchange (at startup or by reconciliation).
    fn adopted_through(&self, coin: &str, time: u64) -> bool {
        let startup = self.fill_cutoff.get(dex_of(coin)).copied().or(self.default_cutoff);
        let adopted = self.coin_cutoff.get(coin).copied();
        startup.max(adopted).is_some_and(|cutoff| time <= cutoff)
    }

    /// Register a new order before sending it.
    pub fn create(&mut self, intent: OrderIntent, now: u64) -> Order {
        let cloid = self.cloids.next_cloid();
        let order = Order {
            cloid,
            intent,
            status: OrderStatus::PendingNew,
            oid: None,
            filled: Decimal::ZERO,
            fill_msgs: Decimal::ZERO,
            reported_filled: Decimal::ZERO,
            created_ms: now,
            updated_ms: now,
            note: None,
            cancel_unsettled: false,
        };
        self.orders.insert(cloid, order.clone());
        order
    }

    fn set_oid(&mut self, cloid: Cloid, oid: u64) {
        if let Some(o) = self.orders.get_mut(&cloid) {
            o.oid = Some(oid);
            self.oid_index.insert(oid, cloid);
        }
    }

    /// Apply the exchange's answer to a place request.
    pub fn on_place_result(&mut self, cloid: Cloid, status: &ActionStatus, now: u64) {
        match status {
            ActionStatus::Resting { oid, .. } => {
                self.set_oid(cloid, *oid);
                if let Some(o) = self.orders.get_mut(&cloid) {
                    if o.status == OrderStatus::PendingNew {
                        o.status = OrderStatus::Open;
                    }
                    o.updated_ms = now;
                }
            }
            ActionStatus::Filled { oid, total_sz, .. } => {
                self.set_oid(cloid, *oid);
                if let Some(o) = self.orders.get_mut(&cloid) {
                    o.reported_filled = o.reported_filled.max(*total_sz);
                    // An immediate fill ends the order; an IOC remainder is cancelled by the exchange.
                    o.status = if *total_sz >= o.intent.sz { OrderStatus::Filled } else { OrderStatus::Canceled };
                    o.updated_ms = now;
                }
            }
            ActionStatus::Error(e) => self.finish(cloid, OrderStatus::Rejected, Some(e.clone()), now),
            other => {
                if let Some(o) = self.orders.get_mut(&cloid) {
                    o.note = Some(format!("unexpected place status: {other:?}"));
                    o.updated_ms = now;
                }
            }
        }
    }

    /// The request itself failed (network, timeout): the order may or may not exist.
    /// It stays `PendingNew`; the next reconciliation settles it.
    pub fn on_place_unknown(&mut self, cloid: Cloid, error: &str, now: u64) {
        if let Some(o) = self.orders.get_mut(&cloid) {
            o.note = Some(format!("place outcome unknown: {error}"));
            o.updated_ms = now;
        }
    }

    pub fn mark_cancel_requested(&mut self, cloid: Cloid, now: u64) {
        if let Some(o) = self.orders.get_mut(&cloid) {
            if o.status.is_working() {
                o.status = OrderStatus::PendingCancel;
                o.updated_ms = now;
            }
        }
    }

    /// Apply the answer to a cancel. On error (already filled / cancelled / unknown) the order
    /// stays `PendingCancel` and the next order update or reconciliation settles it.
    pub fn on_cancel_result(&mut self, cloid: Cloid, status: &ActionStatus, now: u64) {
        match status {
            ActionStatus::Success => {
                let was_working = self.orders.get(&cloid).is_some_and(|o| o.status.is_working());
                self.finish(cloid, OrderStatus::Canceled, None, now);
                // Part of it may have filled just before the cancel, with the fill message
                // still on its way (or lost): keep the reservation until that is known.
                if let Some(o) = self.orders.get_mut(&cloid).filter(|_| was_working) {
                    o.cancel_unsettled = true;
                }
            }
            ActionStatus::Error(e) => {
                if let Some(o) = self.orders.get_mut(&cloid) {
                    o.note = Some(format!("cancel error: {e}"));
                    o.updated_ms = now;
                }
            }
            _ => {}
        }
    }

    fn finish(&mut self, cloid: Cloid, status: OrderStatus, note: Option<String>, now: u64) {
        if let Some(o) = self.orders.get_mut(&cloid) {
            if o.status.is_working() {
                o.status = status;
            }
            if note.is_some() {
                o.note = note;
            }
            o.updated_ms = now;
        }
    }

    fn lookup(&self, cloid: Option<Cloid>, oid: u64) -> Option<Cloid> {
        cloid.filter(|c| self.orders.contains_key(c)).or_else(|| self.oid_index.get(&oid).copied())
    }

    /// Apply an order status pushed by the exchange.
    pub fn on_order_update(&mut self, u: &OrderUpdate, now: u64) {
        let Some(cloid) = self.lookup(u.cloid, u.oid) else { return };
        self.set_oid(cloid, u.oid);
        let adopted = self.adopted_through(&u.coin, u.time);
        let Some(o) = self.orders.get_mut(&cloid) else { return };
        o.reported_filled = o.reported_filled.max(u.orig_sz - u.remaining_sz);
        if adopted {
            // A status from before an adopted snapshot: the executions it reports are in that
            // position already, so they count as confirmed, not as fills still on their way.
            o.filled = o.filled.max(o.reported_filled);
        }
        o.updated_ms = now;
        if u.status != "open" && u.status != "triggered" {
            // A final status carries the executed size: any fill is now counted as unconfirmed.
            o.cancel_unsettled = false;
        }
        match u.status.as_str() {
            "open" | "triggered" => {
                if o.status == OrderStatus::PendingNew {
                    o.status = OrderStatus::Open;
                }
            }
            "filled" => o.status = OrderStatus::Filled,
            "rejected" => o.status = OrderStatus::Rejected,
            // canceled, marginCanceled, reduceOnlyCanceled, selfTradeCanceled, …
            s if s.ends_with("anceled") => o.status = OrderStatus::Canceled,
            s => o.note = Some(format!("unhandled order status: {s}")),
        }
    }

    /// Apply a fill. Returns false if it was not applied: a duplicate (same trade id seen
    /// before), or a fill already included in the positions adopted at startup.
    pub fn on_fill(&mut self, f: &Fill, now: u64) -> bool {
        if !self.seen_tids.insert(f.tid) {
            return false;
        }
        self.seen_order.push_back(f.tid);
        if self.seen_order.len() > SEEN_TIDS {
            if let Some(old) = self.seen_order.pop_front() {
                self.seen_tids.remove(&old);
            }
        }
        if self.before_snapshot(f) {
            // Already in the adopted position: not applied again, but it is still part of its
            // order's execution, so it must not linger as an unconfirmed fill either.
            // Adoption may already have counted it (from the reported size): catch up to the
            // fill messages seen, never add to what is already there.
            if let Some(cloid) = self.lookup(f.cloid, f.oid) {
                if let Some(o) = self.orders.get_mut(&cloid) {
                    o.fill_msgs += f.sz;
                    o.filled = o.filled.max(o.fill_msgs);
                    o.updated_ms = now;
                }
            }
            return false;
        }
        let pos = self.positions.entry(f.coin.clone()).or_default();
        *pos += f.side.sign() * f.sz;
        if self.suspect.get(&f.coin) == Some(pos) {
            // The fill that explains the disagreement arrived: settled.
            self.suspect.remove(&f.coin);
        }
        if let Some(cloid) = self.lookup(f.cloid, f.oid) {
            self.set_oid(cloid, f.oid);
            if let Some(o) = self.orders.get_mut(&cloid) {
                o.filled += f.sz;
                o.fill_msgs += f.sz;
                o.updated_ms = now;
                if o.filled >= o.intent.sz && o.status.is_working() {
                    o.status = OrderStatus::Filled;
                }
            }
        }
        true
    }

    /// Compare with the exchange and repair local state.
    ///
    /// `grace_ms`: a just-sent order missing from the snapshot is given this long to appear.
    pub fn reconcile(&mut self, snap: &AccountSnapshot, now: u64, grace_ms: u64) -> ReconcileReport {
        let mut report = ReconcileReport { equity: snap.equity, ..Default::default() };

        // Orders.
        let mut matched: HashSet<u64> = HashSet::new();
        let by_cloid: HashMap<Cloid, &ExchangeOrder> =
            snap.open_orders.iter().filter_map(|o| o.cloid.map(|c| (c, o))).collect();
        let by_oid: HashMap<u64, &ExchangeOrder> = snap.open_orders.iter().map(|o| (o.oid, o)).collect();
        let working: Vec<Cloid> = self.orders.values().filter(|o| o.status.is_working()).map(|o| o.cloid).collect();
        for cloid in working {
            let Some(o) = self.orders.get(&cloid) else { continue };
            let found = by_cloid.get(&cloid).copied().or_else(|| o.oid.and_then(|oid| by_oid.get(&oid).copied()));
            match found {
                Some(ex) => {
                    matched.insert(ex.oid);
                    let oid = ex.oid;
                    let reported = ex.orig_sz - ex.remaining_sz;
                    self.set_oid(cloid, oid);
                    if let Some(o) = self.orders.get_mut(&cloid) {
                        o.reported_filled = o.reported_filled.max(reported);
                        if o.status == OrderStatus::PendingNew {
                            o.status = OrderStatus::Open;
                        } else if o.status == OrderStatus::PendingCancel && now.saturating_sub(o.updated_ms) >= grace_ms
                        {
                            // The cancel never took effect (lost request or error) and the order
                            // still rests. Make it actionable again instead of waiting forever.
                            o.status = OrderStatus::Open;
                            o.note = Some("cancel not confirmed; still open at reconcile".into());
                            o.updated_ms = now;
                            report.reopened_cancels.push(cloid);
                        }
                    }
                }
                None => {
                    let young = o.status == OrderStatus::PendingNew && now.saturating_sub(o.created_ms) < grace_ms;
                    if !young {
                        // Gone from the book: filled or cancelled. Any fills are settled by the position check.
                        let status = if o.status == OrderStatus::PendingCancel {
                            OrderStatus::Canceled
                        } else if o.filled >= o.intent.sz {
                            OrderStatus::Filled
                        } else {
                            OrderStatus::Canceled
                        };
                        self.finish(cloid, status, Some("not on exchange at reconcile".into()), now);
                        report.missing_orders.push(cloid);
                    }
                }
            }
        }
        // Cancelled orders whose executed size was unknown: off the book in this snapshot, any
        // fill is in its positions, which the position check below compares with ours.
        for o in self.orders.values_mut().filter(|o| o.cancel_unsettled) {
            let on_book = by_cloid.contains_key(&o.cloid) || o.oid.is_some_and(|oid| by_oid.contains_key(&oid));
            if !on_book {
                o.cancel_unsettled = false;
            }
        }
        for ex in &snap.open_orders {
            if matched.contains(&ex.oid) {
                continue;
            }
            match ex.cloid {
                Some(c) if self.is_ours(&c) => report.orphan_orders.push(ex.clone()),
                _ => report.foreign_orders.push(ex.clone()),
            }
        }
        self.external = external_orders(report.foreign_orders.iter().chain(&report.orphan_orders));

        // Positions.
        let coins: HashSet<String> = self.positions.keys().chain(snap.positions.keys()).cloned().collect();
        let mut coins: Vec<String> = coins.into_iter().collect();
        coins.sort();
        for coin in coins {
            let ours = self.position(&coin);
            let theirs = snap.positions.get(&coin).copied().unwrap_or_default();
            if ours == theirs {
                self.suspect.remove(&coin);
                continue;
            }
            if self.suspect.get(&coin) == Some(&theirs) {
                // Same disagreement twice in a row: not a message in flight. Trust the exchange,
                // and remember as of when, so fills it already contains are not applied again
                // if they arrive later (e.g. replayed when a disconnected fill stream returns).
                self.positions.insert(coin.clone(), theirs);
                let as_of = snap.as_of.get(dex_of(&coin)).copied().unwrap_or(snap.time);
                let cutoff = self.coin_cutoff.entry(coin.clone()).or_default();
                *cutoff = (*cutoff).max(as_of);
                for o in self.orders.values_mut().filter(|o| o.intent.coin == coin) {
                    o.filled = o.filled.max(o.reported_filled);
                }
                self.suspect.remove(&coin);
                report.adopted_positions.push((coin, ours, theirs));
            } else {
                self.suspect.insert(coin.clone(), theirs);
                report.suspect_positions.push((coin, ours, theirs));
            }
        }

        // Forget finished orders after a while.
        let stale: Vec<Cloid> = self
            .orders
            .values()
            .filter(|o| !o.status.is_working() && now.saturating_sub(o.updated_ms) > KEEP_FINISHED_MS)
            .map(|o| o.cloid)
            .collect();
        for c in stale {
            if let Some(o) = self.orders.remove(&c) {
                if let Some(oid) = o.oid {
                    self.oid_index.remove(&oid);
                }
            }
        }
        report
    }
}

/// Perp DEX of a coin name: `"xyz"` for `xyz:NVDA`, `""` for the default DEX.
fn dex_of(coin: &str) -> &str {
    coin.split_once(':').map_or("", |(d, _)| d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Side;
    use hl_client::types::exchange::Tif;
    use rust_decimal_macros::dec;

    fn oms() -> Oms {
        Oms::new(CloidGen::new("test", 1))
    }

    fn intent(side: Side, sz: Decimal) -> OrderIntent {
        OrderIntent { coin: "BTC".into(), asset: 0, side, px: dec!(100), sz, tif: Tif::Alo, reduce_only: false }
    }

    fn fill(o: &Order, sz: Decimal, tid: u64) -> Fill {
        Fill {
            coin: "BTC".into(),
            side: o.intent.side,
            px: o.intent.px,
            sz,
            fee: dec!(0),
            time: 0,
            oid: o.oid.unwrap_or(0),
            cloid: Some(o.cloid),
            tid,
            crossed: false,
        }
    }

    #[test]
    fn lifecycle_with_partial_fills_and_duplicates() {
        let mut m = oms();
        let o = m.create(intent(Side::Buy, dec!(2)), 0);
        assert_eq!(m.working_qty("BTC"), dec!(2));
        m.on_place_result(o.cloid, &ActionStatus::Resting { oid: 7, cloid: None }, 1);
        let o = m.order(&o.cloid).unwrap().clone();
        assert_eq!(o.status, OrderStatus::Open);

        assert!(m.on_fill(&fill(&o, dec!(0.5), 1), 2));
        assert!(!m.on_fill(&fill(&o, dec!(0.5), 1), 2), "duplicate tid");
        assert_eq!(m.position("BTC"), dec!(0.5));
        assert_eq!(m.working_qty("BTC"), dec!(1.5));

        assert!(m.on_fill(&fill(&o, dec!(1.5), 2), 3));
        assert_eq!(m.order(&o.cloid).unwrap().status, OrderStatus::Filled);
        assert_eq!(m.working_qty("BTC"), dec!(0));
        assert_eq!(m.position("BTC"), dec!(2));
    }

    #[test]
    fn reported_fill_counts_before_fill_message_arrives() {
        let mut m = oms();
        let o = m.create(intent(Side::Sell, dec!(1)), 0);
        m.on_place_result(
            o.cloid,
            &ActionStatus::Filled { oid: 9, total_sz: dec!(1), avg_px: dec!(100), cloid: None },
            1,
        );
        // No fill message yet: confirmed position unchanged, effective position already −1.
        assert_eq!(m.position("BTC"), dec!(0));
        assert_eq!(m.effective_position("BTC"), dec!(-1));
        assert_eq!(m.working_qty("BTC"), dec!(0));
        assert!(m.exposed_coins().contains("BTC"), "terminal order with an unconfirmed fill is still exposure");
        assert_eq!(m.worst_case_exposure("BTC"), dec!(1));
        let o = m.order(&o.cloid).unwrap().clone();
        m.on_fill(&fill(&o, dec!(1), 5), 2);
        assert_eq!(m.position("BTC"), dec!(-1));
        assert_eq!(m.effective_position("BTC"), dec!(-1), "not double counted");
    }

    #[test]
    fn rejected_and_cancelled_orders_stop_working() {
        let mut m = oms();
        let a = m.create(intent(Side::Buy, dec!(1)), 0);
        m.on_place_result(a.cloid, &ActionStatus::Error("Post only order would have immediately matched".into()), 1);
        assert_eq!(m.order(&a.cloid).unwrap().status, OrderStatus::Rejected);

        let b = m.create(intent(Side::Buy, dec!(1)), 0);
        m.on_place_result(b.cloid, &ActionStatus::Resting { oid: 3, cloid: None }, 1);
        m.mark_cancel_requested(b.cloid, 2);
        assert_eq!(m.working_qty("BTC"), dec!(1), "still working until confirmed");
        m.on_cancel_result(b.cloid, &ActionStatus::Success, 3);
        assert_eq!(m.working_qty("BTC"), dec!(0));
    }

    #[test]
    fn order_updates_by_oid() {
        let mut m = oms();
        let o = m.create(intent(Side::Buy, dec!(3)), 0);
        m.on_place_result(o.cloid, &ActionStatus::Resting { oid: 42, cloid: None }, 1);
        let upd = |status: &str, remaining: Decimal| OrderUpdate {
            coin: "BTC".into(),
            oid: 42,
            cloid: None,
            status: status.into(),
            orig_sz: dec!(3),
            remaining_sz: remaining,
            time: 0,
        };
        m.on_order_update(&upd("open", dec!(2)), 2);
        assert_eq!(m.working_qty("BTC"), dec!(2));
        m.on_order_update(&upd("marginCanceled", dec!(2)), 3);
        assert_eq!(m.order(&o.cloid).unwrap().status, OrderStatus::Canceled);
    }

    fn snap(positions: &[(&str, Decimal)], orders: Vec<ExchangeOrder>) -> AccountSnapshot {
        AccountSnapshot {
            time: 0,
            equity: dec!(1000),
            positions: positions.iter().map(|(c, q)| (c.to_string(), *q)).collect(),
            open_orders: orders,
            ..Default::default()
        }
    }

    #[test]
    fn fills_replayed_after_an_adopted_position_are_not_applied_again() {
        let mut m = oms();
        let at = |t: u64| {
            let mut s = snap(&[("BTC", dec!(1))], vec![]);
            s.time = t;
            s
        };
        // The fill stream is down: the exchange shows a fill we have not seen, twice → adopted.
        m.reconcile(&at(1_000), 1_000, 0);
        let r = m.reconcile(&at(31_000), 31_000, 0);
        assert_eq!(r.adopted_positions.len(), 1);
        assert_eq!(m.position("BTC"), dec!(1));
        // The stream comes back and replays that fill: already in the adopted position.
        let fill = |tid: u64, time: u64| Fill {
            coin: "BTC".into(),
            side: Side::Buy,
            px: dec!(100),
            sz: dec!(1),
            fee: dec!(0),
            time,
            oid: 7,
            cloid: None,
            tid,
            crossed: false,
        };
        assert!(!m.on_fill(&fill(1, 500), 32_000));
        assert_eq!(m.position("BTC"), dec!(1));
        // A genuinely new fill still counts.
        assert!(m.on_fill(&fill(2, 32_000), 32_000));
        assert_eq!(m.position("BTC"), dec!(2));
    }

    #[test]
    fn a_cancelled_order_keeps_its_reservation_until_its_executed_size_is_known() {
        let mut m = oms();
        let o = m.create(intent(Side::Buy, dec!(1)), 0);
        m.on_place_result(o.cloid, &ActionStatus::Resting { oid: 7, cloid: None }, 0);
        m.mark_cancel_requested(o.cloid, 1);
        m.on_cancel_result(o.cloid, &ActionStatus::Success, 1);
        // Cancelled, but part of it may have filled first: still reserved, coin on hold.
        assert_eq!(m.order(&o.cloid).unwrap().status, OrderStatus::Canceled);
        assert!(m.position_unsettled("BTC"));
        assert_eq!(m.working_by_side("BTC"), (dec!(1), dec!(0)));
        assert_eq!(m.worst_case_exposure("BTC"), dec!(1));

        // The final order update says 0.4 executed before the cancel.
        let canceled = OrderUpdate {
            coin: "BTC".into(),
            oid: 7,
            cloid: None,
            status: "canceled".into(),
            orig_sz: dec!(1),
            remaining_sz: dec!(0.6),
            time: 1,
        };
        m.on_order_update(&canceled, 2);
        assert!(!m.position_unsettled("BTC"));
        assert_eq!(m.working_by_side("BTC"), (dec!(0), dec!(0)));
        assert_eq!(m.effective_position("BTC"), dec!(0.4), "the executed part counts before its fill message");

        // Without an order update, the next reconcile settles it instead.
        let o2 = m.create(intent(Side::Buy, dec!(1)), 3);
        m.on_place_result(o2.cloid, &ActionStatus::Resting { oid: 8, cloid: None }, 3);
        m.on_cancel_result(o2.cloid, &ActionStatus::Success, 4);
        assert!(m.position_unsettled("BTC"));
        m.reconcile(&snap(&[], vec![]), 5, 15_000);
        assert!(m.order(&o2.cloid).is_some_and(|o| !o.cancel_unsettled));
    }

    #[test]
    fn a_replayed_fill_of_a_still_resting_order_does_not_use_up_its_reservation() {
        // A buy of 2: 1 executed at t=500 (its fill message delayed), 1 still resting.
        let mut m = oms();
        let o = m.create(intent(Side::Buy, dec!(2)), 0);
        m.on_place_result(o.cloid, &ActionStatus::Resting { oid: 9, cloid: None }, 0);
        let resting = ExchangeOrder {
            coin: "BTC".into(),
            side: Side::Buy,
            px: dec!(100),
            remaining_sz: dec!(1),
            orig_sz: dec!(2),
            oid: 9,
            cloid: Some(o.cloid),
        };
        for t in [1_000, 2_000] {
            let snap = AccountSnapshot { time: t, ..snap(&[("BTC", dec!(1))], vec![resting.clone()]) };
            m.reconcile(&snap, t, 0);
        }
        assert_eq!(m.position("BTC"), dec!(1), "adopted, with the execution in it");
        assert_eq!(m.working_by_side("BTC"), (dec!(1), dec!(0)));

        m.on_fill(&Fill { time: 500, ..fill(&o, dec!(1), 80) }, 2_100);
        assert_eq!(m.position("BTC"), dec!(1));
        assert_eq!(m.working_by_side("BTC"), (dec!(1), dec!(0)), "the resting 1 stays reserved");
        assert_eq!(m.worst_case_exposure("BTC"), dec!(2));
    }

    #[test]
    fn late_news_of_an_execution_inside_an_adopted_position_is_not_counted_again() {
        // A buy of 1 fills at t=500 while both its status and its fill message are delayed.
        // Two reconciles (t=1000, t=2000) adopt the exchange's long of 1.
        let adopt = |m: &mut Oms| {
            for t in [1_000, 2_000] {
                let snap = AccountSnapshot { time: t, ..snap(&[("BTC", dec!(1))], vec![]) };
                m.reconcile(&snap, t, 0);
            }
            assert_eq!(m.position("BTC"), dec!(1));
        };
        let status = OrderUpdate {
            coin: "BTC".into(),
            oid: 9,
            cloid: None,
            status: "filled".into(),
            orig_sz: dec!(1),
            remaining_sz: dec!(0),
            time: 500,
        };

        // The status arrives first, then the fill message.
        let mut m = oms();
        let o = m.create(intent(Side::Buy, dec!(1)), 0);
        m.on_place_result(o.cloid, &ActionStatus::Resting { oid: 9, cloid: None }, 0);
        adopt(&mut m);
        m.on_order_update(&status, 2_100);
        assert_eq!(m.effective_position("BTC"), dec!(1), "not 2: the execution is in the adopted long");
        m.on_fill(&Fill { time: 500, ..fill(&o, dec!(1), 70) }, 2_200);
        assert_eq!(m.effective_position("BTC"), dec!(1));

        // The fill message arrives first, then the status.
        let mut m = oms();
        let o = m.create(intent(Side::Buy, dec!(1)), 0);
        m.on_place_result(o.cloid, &ActionStatus::Resting { oid: 9, cloid: None }, 0);
        adopt(&mut m);
        m.on_fill(&Fill { time: 500, ..fill(&o, dec!(1), 70) }, 2_100);
        m.on_order_update(&status, 2_200);
        assert_eq!(m.effective_position("BTC"), dec!(1));
        assert_eq!(m.position("BTC"), dec!(1));
        // Executions on both sides of the adopted snapshot: 1 at t=500 (adopted), 1 more at
        // t=2500 (after it), so the final status, also at t=2500, is newer than the snapshot.
        let mut m = oms();
        let o = m.create(intent(Side::Buy, dec!(2)), 0);
        m.on_place_result(o.cloid, &ActionStatus::Resting { oid: 9, cloid: None }, 0);
        adopt(&mut m);
        m.on_fill(&Fill { time: 500, ..fill(&o, dec!(1), 71) }, 2_400);
        m.on_fill(&Fill { time: 2_500, ..fill(&o, dec!(1), 72) }, 2_500);
        m.on_order_update(&OrderUpdate { orig_sz: dec!(2), time: 2_500, ..status.clone() }, 2_600);
        assert_eq!(m.position("BTC"), dec!(2));
        assert_eq!(m.effective_position("BTC"), dec!(2), "the adopted part is not unconfirmed as well");
    }

    #[test]
    fn an_order_counted_both_resting_and_filled_keeps_its_reservation_and_holds_the_coin() {
        // Orders are read before positions: an order filling in between appears in both.
        let mut m = oms();
        let o = m.create(intent(Side::Buy, dec!(1)), 0);
        m.on_place_result(o.cloid, &ActionStatus::Resting { oid: 9, cloid: None }, 0);
        let resting = ExchangeOrder {
            coin: "BTC".into(),
            side: Side::Buy,
            px: dec!(100),
            remaining_sz: dec!(1),
            orig_sz: dec!(1),
            oid: 9,
            cloid: Some(o.cloid),
        };
        m.reconcile(&snap(&[("BTC", dec!(1))], vec![resting]), 1, 15_000);
        assert_eq!(m.working_by_side("BTC"), (dec!(1), dec!(0)), "reservation kept");
        assert!(m.position_unsettled("BTC"), "nothing new until the fill is explained");
        assert_eq!(m.worst_case_exposure("BTC"), dec!(2), "both counted: errs on the safe side");
    }

    #[test]
    fn unexplained_exchange_position_blocks_until_its_fill_arrives() {
        let mut m = oms();
        let o = m.create(intent(Side::Buy, dec!(2)), 0);
        m.on_place_result(o.cloid, &ActionStatus::Resting { oid: 5, cloid: None }, 0);
        // Filled while fill messages were lost: gone from the book, the exchange holds 2.
        m.reconcile(&snap(&[("BTC", dec!(2))], vec![]), 20_000, 15_000);
        assert_eq!(m.position("BTC"), dec!(0));
        assert!(m.position_unsettled("BTC"));
        assert_eq!(m.worst_case_exposure("BTC"), dec!(2), "the exchange's position counts meanwhile");
        // The fill message turns up: positions agree again, no need to wait for reconcile.
        m.on_fill(&fill(&o, dec!(2), 77), 21_000);
        assert_eq!(m.position("BTC"), dec!(2));
        assert!(!m.position_unsettled("BTC"));
    }

    #[test]
    fn unmanaged_open_orders_reserve_exposure_until_they_are_gone() {
        let manual = |oid: u64, side: Side, sz: Decimal, px: Decimal| ExchangeOrder {
            coin: "ETH".into(),
            side,
            px,
            remaining_sz: sz,
            orig_sz: sz,
            oid,
            cloid: Some(CloidGen::new("someone-else", 1).next_cloid()),
        };
        let mut m = oms();
        m.adopt_snapshot(&snap(&[], vec![manual(1, Side::Buy, dec!(15), dec!(90))]));
        assert!(m.exposed_coins().contains("ETH"));
        assert_eq!(m.worst_case_exposure("ETH"), dec!(15));
        assert_eq!(m.external_orders("ETH").max_px, dec!(90));

        // Reconcile: a long of 5 plus a resting manual sell of 20 → worst case short 15.
        m.reconcile(&snap(&[("ETH", dec!(5))], vec![manual(2, Side::Sell, dec!(20), dec!(110))]), 0, 0);
        m.reconcile(&snap(&[("ETH", dec!(5))], vec![manual(2, Side::Sell, dec!(20), dec!(110))]), 1, 0);
        assert_eq!(m.position("ETH"), dec!(5));
        assert_eq!(m.worst_case_exposure("ETH"), dec!(15));

        // Gone from the book: nothing reserved any more.
        m.reconcile(&snap(&[("ETH", dec!(5))], vec![]), 2, 0);
        assert_eq!(m.external_orders("ETH"), ExternalOrders::default());
        assert_eq!(m.worst_case_exposure("ETH"), dec!(5));
    }

    #[test]
    fn worst_case_exposure_does_not_net_pending_reductions() {
        let mut m = oms();
        m.adopt_snapshot(&snap(&[("BTC", dec!(10))], vec![]));
        assert_eq!(m.worst_case_exposure("BTC"), dec!(10));
        // A resting order to close the position: until it fills, the position is still there.
        let close = m.create(intent(Side::Sell, dec!(10)), 0);
        m.on_place_result(close.cloid, &ActionStatus::Resting { oid: 1, cloid: None }, 0);
        assert_eq!(m.working_qty("BTC") + m.position("BTC"), dec!(0), "netted view says flat");
        assert_eq!(m.worst_case_exposure("BTC"), dec!(10));
        // An order that would flip past zero: worst case is the larger side.
        let flip = m.create(intent(Side::Sell, dec!(15)), 0);
        m.on_place_result(flip.cloid, &ActionStatus::Resting { oid: 2, cloid: None }, 0);
        assert_eq!(m.worst_case_exposure("BTC"), dec!(15));
        assert_eq!(m.working_by_side("BTC"), (dec!(0), dec!(25)));
    }

    #[test]
    fn unconfirmed_cancel_is_reopened_after_grace() {
        let mut m = oms();
        let o = m.create(intent(Side::Buy, dec!(1)), 0);
        m.on_place_result(o.cloid, &ActionStatus::Resting { oid: 1, cloid: None }, 0);
        // The cancel request is lost: the order stays PendingCancel and still rests.
        m.mark_cancel_requested(o.cloid, 1_000);
        let ex = ExchangeOrder {
            coin: "BTC".into(),
            side: Side::Buy,
            px: dec!(100),
            remaining_sz: dec!(1),
            orig_sz: dec!(1),
            oid: 1,
            cloid: Some(o.cloid),
        };
        let r = m.reconcile(&snap(&[], vec![ex.clone()]), 3_000, 5_000);
        assert!(r.reopened_cancels.is_empty(), "within grace: the cancel may still land");
        assert_eq!(m.order(&o.cloid).unwrap().status, OrderStatus::PendingCancel);
        let r = m.reconcile(&snap(&[], vec![ex]), 7_000, 5_000);
        assert_eq!(r.reopened_cancels, vec![o.cloid]);
        assert_eq!(m.order(&o.cloid).unwrap().status, OrderStatus::Open);
    }

    #[test]
    fn fills_already_in_the_startup_snapshot_are_not_applied_twice() {
        let mut m = oms();
        let mut s = snap(&[("BTC", dec!(2)), ("xyz:NVDA", dec!(5))], vec![]);
        s.time = 1_000;
        s.as_of.insert("xyz".into(), 2_000);
        m.adopt_snapshot(&s);
        let f = |coin: &str, tid: u64, time: u64| Fill {
            coin: coin.into(),
            side: Side::Buy,
            px: dec!(100),
            sz: dec!(1),
            fee: dec!(0),
            time,
            oid: 99,
            cloid: None,
            tid,
            crossed: false,
        };
        // Queued from before the snapshot: already counted.
        assert!(!m.on_fill(&f("BTC", 1, 900), 3_000));
        assert!(!m.on_fill(&f("xyz:NVDA", 2, 1_500), 3_000), "per-DEX snapshot time");
        assert_eq!((m.position("BTC"), m.position("xyz:NVDA")), (dec!(2), dec!(5)));
        // After the snapshot: applied.
        assert!(m.on_fill(&f("BTC", 3, 1_001), 3_000));
        assert!(m.on_fill(&f("xyz:NVDA", 4, 2_001), 3_000));
        assert_eq!((m.position("BTC"), m.position("xyz:NVDA")), (dec!(3), dec!(6)));
    }

    #[test]
    fn reconcile_orders_orphans_and_foreign() {
        let mut m = oms();
        let resting = m.create(intent(Side::Buy, dec!(1)), 0);
        m.on_place_result(resting.cloid, &ActionStatus::Resting { oid: 1, cloid: None }, 0);
        let gone = m.create(intent(Side::Buy, dec!(1)), 0);
        m.on_place_result(gone.cloid, &ActionStatus::Resting { oid: 2, cloid: None }, 0);
        let young = m.create(intent(Side::Buy, dec!(1)), 9_000);

        let ex = |oid: u64, cloid: Option<Cloid>| ExchangeOrder {
            coin: "BTC".into(),
            side: Side::Buy,
            px: dec!(100),
            remaining_sz: dec!(1),
            orig_sz: dec!(1),
            oid,
            cloid,
        };
        // An order of ours from before a restart, and a manual order.
        let mut previous_run = CloidGen::new("test", 0);
        let orphan = previous_run.next_cloid();
        let manual = CloidGen::new("someone-else", 0).next_cloid();
        let r = m.reconcile(
            &snap(&[], vec![ex(1, None), ex(5, Some(orphan)), ex(6, Some(manual)), ex(7, None)]),
            10_000,
            5_000,
        );

        assert_eq!(r.missing_orders, vec![gone.cloid]);
        assert_eq!(m.order(&gone.cloid).unwrap().status, OrderStatus::Canceled);
        assert_eq!(m.order(&resting.cloid).unwrap().status, OrderStatus::Open);
        assert_eq!(m.order(&young.cloid).unwrap().status, OrderStatus::PendingNew, "within grace");
        assert_eq!(r.orphan_orders.iter().map(|o| o.oid).collect::<Vec<_>>(), vec![5]);
        assert_eq!(r.foreign_orders.iter().map(|o| o.oid).collect::<Vec<_>>(), vec![6, 7]);
    }

    #[test]
    fn position_mismatch_adopted_only_when_it_persists() {
        let mut m = oms();
        let r1 = m.reconcile(&snap(&[("BTC", dec!(0.3))], vec![]), 0, 0);
        assert_eq!(r1.suspect_positions, vec![("BTC".to_string(), dec!(0), dec!(0.3))]);
        assert_eq!(m.position("BTC"), dec!(0));

        let r2 = m.reconcile(&snap(&[("BTC", dec!(0.3))], vec![]), 1, 0);
        assert_eq!(r2.adopted_positions, vec![("BTC".to_string(), dec!(0), dec!(0.3))]);
        assert_eq!(m.position("BTC"), dec!(0.3));
        assert!(m.reconcile(&snap(&[("BTC", dec!(0.3))], vec![]), 2, 0).is_clean());

        // A transient difference that resolves before the next round is never adopted.
        let mut m = oms();
        m.reconcile(&snap(&[("ETH", dec!(1))], vec![]), 0, 0);
        let r = m.reconcile(&snap(&[], vec![]), 1, 0);
        assert!(r.adopted_positions.is_empty());
        assert_eq!(m.position("ETH"), dec!(0));
    }
}
