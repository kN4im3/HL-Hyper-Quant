//! In-memory exchange for paper trading and tests.
//!
//! Fed with real (or scripted) best bid/ask, it matches our orders the way the exchange would
//! from our side of the book:
//! - ALO (post-only) that would cross is rejected; otherwise it rests and fills at its limit
//!   price once the opposite side trades through it (best ask ≤ our bid, or best bid ≥ our ask).
//!   Touching is not enough: queue position is unknown, so this is deliberately conservative.
//!   Only quotes stamped (exchange time) at or after the order was placed can fill it: a quote
//!   that was already queued when the order was sent shows a book the order was never part of.
//! - IOC fills at the touch if within its limit, else is cancelled. Depth is not modelled, so
//!   keep paper sizes small relative to the book.
//! - GTC crosses like IOC, otherwise rests like ALO.
//!
//! Fills and order updates are pushed to the event channel like the real exchange's WebSocket.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use hl_client::types::exchange::{ActionStatus, Tif};
use hl_client::{Cloid, Error, Result};
use rust_decimal::Decimal;
use serde::Serialize;
use tokio::sync::mpsc;

use crate::exchange::{ExchangeApi, ExchangeEvent};
use crate::types::{AccountSnapshot, ExchangeOrder, Fill, OrderIntent, OrderUpdate, Quote, Side, Transfer};

#[derive(Debug, Clone, Copy)]
pub struct SimConfig {
    pub initial_equity: Decimal,
    /// Fee rates as fractions (0.00015 = 1.5 bps). Hyperliquid base tier: 1.5 maker / 4.5 taker.
    pub maker_fee: Decimal,
    pub taker_fee: Decimal,
}

#[derive(Debug, Clone)]
struct SimOrder {
    cloid: Cloid,
    oid: u64,
    intent: OrderIntent,
    placed_ms: u64,
}

#[derive(Debug, Default)]
struct State {
    now: u64,
    next_oid: u64,
    next_tid: u64,
    quotes: HashMap<String, Quote>,
    /// Resting orders by oid (ordered for deterministic matching).
    book: BTreeMap<u64, SimOrder>,
    positions: HashMap<String, Decimal>,
    /// USDC balance: initial equity, minus cost of buys, plus proceeds of sells, minus fees and funding.
    cash: Decimal,
    fees: Decimal,
    funding: Decimal,
    scheduled_cancel: Option<u64>,
    ledger: Vec<Transfer>,
}

/// Running totals, for reports.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SimStats {
    pub equity: Decimal,
    pub cash: Decimal,
    pub fees: Decimal,
    pub funding: Decimal,
    pub fills: u64,
}

pub struct SimExchange {
    cfg: SimConfig,
    state: Mutex<State>,
    events: mpsc::UnboundedSender<ExchangeEvent>,
}

impl SimExchange {
    pub fn new(cfg: SimConfig) -> (Self, mpsc::UnboundedReceiver<ExchangeEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let state = State { next_oid: 1, next_tid: 1, cash: cfg.initial_equity, ..Default::default() };
        (Self { cfg, state: Mutex::new(state), events: tx }, rx)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while holding the lock leaves plain data behind; keep going with it.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Feed the latest best bid / ask with its exchange timestamp; resting orders placed at or
    /// before `exch_time` that the market traded through are filled.
    pub fn on_quote(&self, coin: &str, quote: Quote, exch_time: u64) {
        let mut st = self.lock();
        st.now = st.now.max(quote.recv_ms);
        st.quotes.insert(coin.to_owned(), quote);
        let hits: Vec<u64> = st
            .book
            .values()
            .filter(|o| {
                o.intent.coin == coin
                    && exch_time >= o.placed_ms
                    && match o.intent.side {
                        Side::Buy => quote.ask <= o.intent.px,
                        Side::Sell => quote.bid >= o.intent.px,
                    }
            })
            .map(|o| o.oid)
            .collect();
        for oid in hits {
            if let Some(o) = st.book.remove(&oid) {
                let px = o.intent.px;
                self.fill(&mut st, &o, px, false);
                self.update(&st, &o, "filled", Decimal::ZERO);
            }
        }
        self.check_dead_man(&mut st);
    }

    /// Advance the clock without a quote (runs the dead-man switch).
    pub fn set_time(&self, now: u64) {
        let mut st = self.lock();
        st.now = st.now.max(now);
        self.check_dead_man(&mut st);
    }

    /// Charge one funding payment: longs pay `rate × size × mark` when the rate is positive.
    pub fn apply_funding(&self, coin: &str, rate: Decimal, mark: Decimal) {
        let mut st = self.lock();
        let pos = st.positions.get(coin).copied().unwrap_or_default();
        let paid = pos * mark * rate;
        st.cash -= paid;
        st.funding += paid;
    }

    /// Move money in (positive) or out of the account now, as a deposit or withdrawal would.
    pub fn transfer(&self, amount: Decimal) {
        let kind = if amount >= Decimal::ZERO { "deposit" } else { "withdraw" };
        self.ledger_entry(kind, amount, Some(amount));
    }

    /// A ledger entry of any kind that changes the balance by `cash_change`; `amount` is what
    /// [`ExchangeApi::transfers`] reports for it (`None`: a kind the engine cannot value).
    pub fn ledger_entry(&self, kind: &str, cash_change: Decimal, amount: Option<Decimal>) {
        let mut st = self.lock();
        st.cash += cash_change;
        let (time, n) = (st.now, st.ledger.len());
        st.ledger.push(Transfer { time, id: format!("sim:{n}"), kind: kind.to_owned(), amount });
    }

    /// Pending dead-man switch deadline, if armed.
    pub fn scheduled_cancel(&self) -> Option<u64> {
        self.lock().scheduled_cancel
    }

    pub fn stats(&self) -> SimStats {
        let st = self.lock();
        SimStats { equity: equity(&st), cash: st.cash, fees: st.fees, funding: st.funding, fills: st.next_tid - 1 }
    }

    fn check_dead_man(&self, st: &mut State) {
        if let Some(at) = st.scheduled_cancel {
            if st.now >= at {
                st.scheduled_cancel = None;
                let all: Vec<SimOrder> = std::mem::take(&mut st.book).into_values().collect();
                for o in &all {
                    self.update(st, o, "canceled", o.intent.sz);
                }
            }
        }
    }

    fn fill(&self, st: &mut State, o: &SimOrder, px: Decimal, crossed: bool) {
        let fee_rate = if crossed { self.cfg.taker_fee } else { self.cfg.maker_fee };
        let notional = px * o.intent.sz;
        let fee = notional * fee_rate;
        let signed = o.intent.side.sign() * o.intent.sz;
        *st.positions.entry(o.intent.coin.clone()).or_default() += signed;
        st.cash -= signed * px + fee;
        st.fees += fee;
        let tid = st.next_tid;
        st.next_tid += 1;
        let _ = self.events.send(ExchangeEvent::Fill(Fill {
            coin: o.intent.coin.clone(),
            side: o.intent.side,
            px,
            sz: o.intent.sz,
            fee,
            time: st.now,
            oid: o.oid,
            cloid: Some(o.cloid),
            tid,
            crossed,
        }));
    }

    fn update(&self, st: &State, o: &SimOrder, status: &str, remaining: Decimal) {
        let _ = self.events.send(ExchangeEvent::OrderUpdate(OrderUpdate {
            coin: o.intent.coin.clone(),
            oid: o.oid,
            cloid: Some(o.cloid),
            status: status.to_owned(),
            orig_sz: o.intent.sz,
            remaining_sz: remaining,
            time: st.now,
        }));
    }

    fn place_one(&self, st: &mut State, cloid: Cloid, intent: &OrderIntent) -> ActionStatus {
        let Some(q) = st.quotes.get(&intent.coin).copied() else {
            return ActionStatus::Error(format!("no market data for {}", intent.coin));
        };
        if intent.sz <= Decimal::ZERO || intent.px <= Decimal::ZERO {
            return ActionStatus::Error("invalid size or price".into());
        }
        if intent.reduce_only {
            let pos = st.positions.get(&intent.coin).copied().unwrap_or_default();
            let after = pos + intent.side.sign() * intent.sz;
            if pos.is_zero() || after.abs() > pos.abs() || after * pos < Decimal::ZERO {
                return ActionStatus::Error("Reduce only order would increase position.".into());
            }
        }
        let touch = match intent.side {
            Side::Buy => q.ask,
            Side::Sell => q.bid,
        };
        let crosses = match intent.side {
            Side::Buy => intent.px >= touch,
            Side::Sell => intent.px <= touch,
        };
        let oid = st.next_oid;
        st.next_oid += 1;
        let o = SimOrder { cloid, oid, intent: intent.clone(), placed_ms: st.now };
        match (intent.tif, crosses) {
            (Tif::Alo, true) => {
                ActionStatus::Error("Post only order would have immediately matched, bbo was 0@0.".into())
            }
            (Tif::Ioc, false) => {
                ActionStatus::Error("Order could not immediately match against any resting orders.".into())
            }
            (_, true) => {
                self.fill(st, &o, touch, true);
                self.update(st, &o, "filled", Decimal::ZERO);
                ActionStatus::Filled { oid, total_sz: intent.sz, avg_px: touch, cloid: Some(cloid) }
            }
            (_, false) => {
                self.update(st, &o, "open", intent.sz);
                st.book.insert(oid, o);
                ActionStatus::Resting { oid, cloid: Some(cloid) }
            }
        }
    }
}

fn equity(st: &State) -> Decimal {
    st.cash
        + st.positions.iter().map(|(c, q)| *q * st.quotes.get(c).map(Quote::mid).unwrap_or_default()).sum::<Decimal>()
}

impl ExchangeApi for SimExchange {
    async fn place(&self, orders: &[(Cloid, OrderIntent)]) -> Result<Vec<ActionStatus>> {
        let mut st = self.lock();
        Ok(orders.iter().map(|(c, o)| self.place_one(&mut st, *c, o)).collect())
    }

    async fn cancel(&self, cancels: &[(u32, Cloid)]) -> Result<Vec<ActionStatus>> {
        let mut st = self.lock();
        let mut out = Vec::with_capacity(cancels.len());
        for (_, cloid) in cancels {
            let oid = st.book.values().find(|o| o.cloid == *cloid).map(|o| o.oid);
            match oid.and_then(|oid| st.book.remove(&oid)) {
                Some(o) => {
                    self.update(&st, &o, "canceled", o.intent.sz);
                    out.push(ActionStatus::Success);
                }
                None => out.push(ActionStatus::Error("Order was never placed, already canceled, or filled.".into())),
            }
        }
        Ok(out)
    }

    async fn schedule_cancel(&self, at_ms: Option<u64>) -> Result<()> {
        let mut st = self.lock();
        if let Some(at) = at_ms {
            if at < st.now + 5_000 {
                return Err(Error::Rejected(
                    "Scheduled cancel time too early, must be at least 5 seconds after current time.".into(),
                ));
            }
        }
        st.scheduled_cancel = at_ms;
        Ok(())
    }

    async fn transfers(&self, start_ms: u64, end_ms: u64) -> Result<Vec<Transfer>> {
        let st = self.lock();
        Ok(st.ledger.iter().filter(|t| (start_ms..=end_ms).contains(&t.time)).cloned().collect())
    }

    async fn snapshot(&self) -> Result<AccountSnapshot> {
        let st = self.lock();
        Ok(AccountSnapshot {
            time: st.now,
            equity: equity(&st),
            positions: st.positions.iter().filter(|(_, q)| !q.is_zero()).map(|(c, q)| (c.clone(), *q)).collect(),
            open_orders: st
                .book
                .values()
                .map(|o| ExchangeOrder {
                    coin: o.intent.coin.clone(),
                    side: o.intent.side,
                    px: o.intent.px,
                    remaining_sz: o.intent.sz,
                    orig_sz: o.intent.sz,
                    oid: o.oid,
                    cloid: Some(o.cloid),
                })
                .collect(),
            as_of: HashMap::new(),
            marks: st
                .positions
                .iter()
                .filter(|(_, q)| !q.is_zero())
                .filter_map(|(c, _)| Some((c.clone(), st.quotes.get(c)?.mid())))
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn sim() -> (SimExchange, mpsc::UnboundedReceiver<ExchangeEvent>) {
        SimExchange::new(SimConfig { initial_equity: dec!(1000), maker_fee: dec!(0.0001), taker_fee: dec!(0.0005) })
    }

    fn intent(side: Side, px: Decimal, tif: Tif) -> OrderIntent {
        OrderIntent { coin: "BTC".into(), asset: 0, side, px, sz: dec!(1), tif, reduce_only: false }
    }

    fn q(bid: Decimal, ask: Decimal, t: u64) -> Quote {
        Quote { bid, ask, recv_ms: t }
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread().build().unwrap().block_on(f)
    }

    #[test]
    fn alo_rests_then_fills_when_traded_through() {
        let (s, mut rx) = sim();
        s.on_quote("BTC", q(dec!(100), dec!(101), 1), 1);
        let c = Cloid::from_u128(7);
        let r = block_on(s.place(&[(c, intent(Side::Buy, dec!(100), Tif::Alo))])).unwrap();
        assert!(matches!(r[0], ActionStatus::Resting { .. }));
        // Touching our price does not fill.
        s.on_quote("BTC", q(dec!(99), dec!(100.5), 2), 2);
        assert_eq!(block_on(s.snapshot()).unwrap().open_orders.len(), 1);
        s.on_quote("BTC", q(dec!(99), dec!(100), 3), 3);
        let snap = block_on(s.snapshot()).unwrap();
        assert!(snap.open_orders.is_empty());
        assert_eq!(snap.positions["BTC"], dec!(1));
        // cash 1000 − 100 − 0.01 fee; mark 99.5 → equity 999.49
        assert_eq!(snap.equity, dec!(999.49));
        let mut kinds = Vec::new();
        while let Ok(e) = rx.try_recv() {
            kinds.push(match e {
                ExchangeEvent::Fill(f) => format!("fill {} {}", f.px, f.crossed),
                ExchangeEvent::OrderUpdate(u) => u.status,
            });
        }
        assert_eq!(kinds, ["open", "fill 100 false", "filled"]);
    }

    #[test]
    fn quote_older_than_order_does_not_fill_it() {
        let (s, _rx) = sim();
        s.on_quote("BTC", q(dec!(100), dec!(101), 1_000), 1_000);
        s.set_time(2_000);
        block_on(s.place(&[(Cloid::from_u128(1), intent(Side::Buy, dec!(100), Tif::Alo))])).unwrap();
        // Stamped before the order existed (it was queued while we were sending): no fill.
        s.on_quote("BTC", q(dec!(99), dec!(99.5), 2_001), 1_500);
        assert_eq!(block_on(s.snapshot()).unwrap().open_orders.len(), 1);
        s.on_quote("BTC", q(dec!(99), dec!(99.5), 2_100), 2_050);
        assert!(block_on(s.snapshot()).unwrap().open_orders.is_empty());
    }

    #[test]
    fn alo_crossing_is_rejected_and_ioc_fills_at_touch() {
        let (s, _rx) = sim();
        s.on_quote("BTC", q(dec!(100), dec!(101), 1), 1);
        let r = block_on(s.place(&[
            (Cloid::from_u128(1), intent(Side::Buy, dec!(101), Tif::Alo)),
            (Cloid::from_u128(2), intent(Side::Buy, dec!(100.5), Tif::Ioc)),
            (Cloid::from_u128(3), intent(Side::Buy, dec!(102), Tif::Ioc)),
        ]))
        .unwrap();
        assert!(r[0].is_error() && r[1].is_error());
        assert!(matches!(r[2], ActionStatus::Filled { avg_px, .. } if avg_px == dec!(101)));
        assert_eq!(block_on(s.snapshot()).unwrap().positions["BTC"], dec!(1));
    }

    #[test]
    fn reduce_only_cancel_and_dead_man() {
        let (s, _rx) = sim();
        s.on_quote("BTC", q(dec!(100), dec!(101), 1), 1);
        let mut ro = intent(Side::Sell, dec!(101), Tif::Alo);
        ro.reduce_only = true;
        assert!(block_on(s.place(&[(Cloid::from_u128(1), ro)])).unwrap()[0].is_error());

        let c = Cloid::from_u128(2);
        block_on(s.place(&[(c, intent(Side::Buy, dec!(99), Tif::Alo))])).unwrap();
        assert_eq!(block_on(s.cancel(&[(0, c)])).unwrap(), [ActionStatus::Success]);
        assert!(block_on(s.cancel(&[(0, c)])).unwrap()[0].is_error());

        block_on(s.place(&[(Cloid::from_u128(3), intent(Side::Buy, dec!(99), Tif::Alo))])).unwrap();
        assert!(block_on(s.schedule_cancel(Some(2_000))).is_err(), "must be ≥ 5s ahead");
        block_on(s.schedule_cancel(Some(10_000))).unwrap();
        s.set_time(9_999);
        assert_eq!(block_on(s.snapshot()).unwrap().open_orders.len(), 1);
        s.set_time(10_000);
        assert!(block_on(s.snapshot()).unwrap().open_orders.is_empty());
    }
}
