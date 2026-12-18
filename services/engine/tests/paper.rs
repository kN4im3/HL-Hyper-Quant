//! End-to-end: bars → Donchian signal → target → post-only order → simulated fill →
//! reconcile, then exit, kill switch and passive-timeout crossing. Driven step by step with
//! the simulator, exactly as the live loop drives the real exchange.
#![allow(clippy::unwrap_used)]

use hl_client::{AssetInfo, AssetKind};
use hl_engine::alert::Alerts;
use hl_engine::audit::Audit;
use hl_engine::config::Config;
use hl_engine::engine::Engine;
use hl_oms::exchange::ExchangeApi;
use hl_oms::sim::{SimConfig, SimExchange};
use hl_oms::{OrderStatus, Quote};
use hl_strategy::Bar;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tokio::sync::mpsc::UnboundedReceiver;

const H: u64 = 3_600_000;
const T0: u64 = 1_700_000_000_000 / H * H;

const CONFIG: &str = r#"
name = "test"
network = "mainnet"
mode = "paper"
kill_policy = "flatten"

[[markets]]
coin = "BTC"
interval = "1h"
notional = 1000

[strategy]
kind = "donchian"
entry_period = 5
exit_period = 3

[risk]
max_order_notional = 1500
max_position_notional = 1500
max_gross_notional = 2000
max_daily_loss_pct = 3
max_drawdown_pct = 10

[exec]
passive_timeout_ms = 60000
"#;

struct Harness {
    engine: Engine<SimExchange>,
    events: UnboundedReceiver<hl_oms::exchange::ExchangeEvent>,
    now: u64,
    last_quote: Option<(Decimal, Decimal)>,
}

impl Harness {
    fn new() -> Self {
        Self::with_config(CONFIG)
    }

    fn with_config(text: &str) -> Self {
        let cfg: Config = toml::from_str(text).unwrap();
        cfg.validate().unwrap();
        let (sim, events) = SimExchange::new(SimConfig {
            initial_equity: dec!(10000),
            maker_fee: dec!(0.00015),
            taker_fee: dec!(0.00045),
        });
        let asset = AssetInfo {
            coin: "BTC".into(),
            asset: 0,
            sz_decimals: 5,
            max_leverage: 40,
            only_isolated: false,
            is_delisted: false,
            kind: AssetKind::Perp { dex: String::new() },
        };
        let engine = Engine::new(&cfg, sim, vec![(cfg.markets[0].clone(), asset)], Audit::null(), T0);
        Self { engine, events, now: T0, last_quote: None }
    }

    fn bar(&mut self, i: u64, close: Decimal) {
        let open_time = T0 + i * H;
        let bar = Bar {
            open_time,
            close_time: open_time + H - 1,
            open: close,
            high: close + dec!(1),
            low: close - dec!(1),
            close,
            volume: dec!(1),
        };
        self.now = self.now.max(open_time + H + 3_000);
        // The live feed keeps streaming while time passes: refresh the quote's timestamp.
        if let Some((bid, ask)) = self.last_quote {
            self.quote(bid, ask);
        }
        assert!(self.engine.on_bar("BTC", &bar, self.now));
    }

    fn quote(&mut self, bid: Decimal, ask: Decimal) {
        self.last_quote = Some((bid, ask));
        self.engine.on_quote("BTC", Quote { bid, ask, recv_ms: self.now }, self.now);
        self.drain();
    }

    fn drain(&mut self) {
        while let Ok(ev) = self.events.try_recv() {
            self.engine.on_event(ev, self.now);
        }
    }

    async fn tick(&mut self, advance_ms: u64) {
        self.now += advance_ms;
        self.engine.tick(self.now).await;
        self.drain();
    }

    fn position(&self) -> Decimal {
        self.engine.oms.position("BTC")
    }

    fn working(&self) -> Vec<(hl_oms::Side, Decimal, Decimal, OrderStatus)> {
        self.engine
            .oms
            .working_orders("BTC")
            .iter()
            .map(|o| (o.intent.side, o.intent.px, o.intent.sz, o.status))
            .collect()
    }
}

#[tokio::test]
async fn breakout_entry_fill_reconcile_and_exit() {
    let mut h = Harness::new();
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.quote(dec!(99.9), dec!(100.1));
    h.engine.start(h.now).await.unwrap();
    h.tick(1000).await;
    assert!(h.working().is_empty(), "flat signal: nothing to do");

    // Breakout above the 5-bar high (101) → long $1000 at ~110 → 9.0909 BTC (5 dp).
    h.quote(dec!(109.9), dec!(110.1));
    h.bar(6, dec!(110));
    assert_eq!(h.engine.markets[0].exposure, dec!(1));
    assert_eq!(h.engine.exec.target("BTC"), Some(dec!(9.09090)));

    h.tick(1000).await;
    assert_eq!(h.working(), [(hl_oms::Side::Buy, dec!(109.9), dec!(9.0909), OrderStatus::Open)]);

    // Market trades through our bid → maker fill.
    h.quote(dec!(109.5), dec!(109.8));
    assert_eq!(h.position(), dec!(9.0909));
    assert!(h.working().is_empty());
    h.tick(1000).await;
    assert!(h.working().is_empty(), "at target: no more orders");

    h.engine.reconcile(h.now).await;
    let snap = h.engine.venue.snapshot().await.unwrap();
    assert_eq!(snap.positions["BTC"], dec!(9.0909));

    // Close drops below the 3-bar exit low → flat; reduce-only sell at the ask.
    for (i, c) in [(7, dec!(108)), (8, dec!(109)), (9, dec!(108))] {
        h.bar(i, c);
    }
    // 104 is below the 3-bar exit low (107) but above the 5-bar entry low (99): exit, no reversal.
    h.bar(10, dec!(104));
    assert_eq!(h.engine.markets[0].exposure, dec!(0));
    h.quote(dec!(103.9), dec!(104.1));
    h.tick(1000).await;
    let w = h.engine.oms.working_orders("BTC");
    assert_eq!(w.len(), 1);
    assert!(w[0].intent.reduce_only && w[0].intent.px == dec!(104.1));
    h.quote(dec!(104.2), dec!(104.4));
    assert_eq!(h.position(), dec!(0));

    let stats = h.engine.venue.stats();
    assert_eq!(stats.fills, 2);
    // Bought 9.0909 @ 109.9, sold @ 104.1: lost 52.73 plus 0.29 maker fees.
    assert_eq!(stats.equity.round_dp(2), dec!(9946.98));
}

#[tokio::test]
async fn out_of_order_quotes_are_dropped() {
    let mut h = Harness::new();
    h.engine.on_quote("BTC", Quote { bid: dec!(100), ask: dec!(101), recv_ms: h.now }, 2_000);
    // A queued WebSocket quote from before the REST snapshot arrives late: ignored.
    h.engine.on_quote("BTC", Quote { bid: dec!(105), ask: dec!(106), recv_ms: h.now + 5 }, 1_000);
    assert_eq!(h.engine.markets[0].quote.unwrap().bid, dec!(100));
    h.engine.on_quote("BTC", Quote { bid: dec!(102), ask: dec!(103), recv_ms: h.now + 10 }, 2_500);
    assert_eq!(h.engine.markets[0].quote.unwrap().bid, dec!(102));
}

#[tokio::test]
async fn crosses_with_ioc_after_passive_timeout() {
    let mut h = Harness::new();
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.quote(dec!(109.9), dec!(110.1));
    h.engine.start(h.now).await.unwrap();
    h.bar(6, dec!(110));
    h.tick(1000).await;
    assert_eq!(h.working().len(), 1);
    // Market drifts up and never comes back to our bid.
    for _ in 0..70 {
        h.quote(dec!(110.4), dec!(110.6));
        h.tick(1000).await;
    }
    assert_eq!(h.position(), dec!(9.0909), "crossed with an IOC after the passive timeout");
    assert!(h.working().is_empty());
    let fills = h.engine.venue.stats();
    assert!(fills.fees > dec!(0.4), "taker fee charged: {}", fills.fees);
}

#[tokio::test]
async fn kill_switch_flattens_and_blocks_new_risk() {
    let mut h = Harness::new();
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.quote(dec!(109.9), dec!(110.1));
    h.engine.start(h.now).await.unwrap();
    h.bar(6, dec!(110));
    h.tick(1000).await;
    h.quote(dec!(109.5), dec!(109.8));
    assert_eq!(h.position(), dec!(9.0909));
    h.engine.reconcile(h.now).await;

    // Crash: 9.09 BTC × −40 ≈ −$364 = −3.6% of equity in a day → kill once the next reading
    // confirms it.
    h.quote(dec!(69.9), dec!(70.1));
    h.engine.reconcile(h.now).await;
    assert!(h.engine.risk.killed().is_none(), "one reading is not enough");
    h.engine.reconcile(h.now).await;
    assert!(h.engine.risk.killed().is_some());
    assert_eq!(h.engine.exec.target("BTC"), Some(dec!(0)));

    h.tick(1000).await;
    // New signals are ignored while killed.
    h.engine.on_bar(
        "BTC",
        &Bar {
            open_time: T0 + 7 * H,
            close_time: T0 + 8 * H - 1,
            open: dec!(70),
            high: dec!(201),
            low: dec!(70),
            close: dec!(200),
            volume: dec!(1),
        },
        h.now,
    );
    assert_eq!(h.engine.exec.target("BTC"), Some(dec!(0)));
    let w = h.engine.oms.working_orders("BTC");
    assert!(
        w.len() == 1 && w[0].intent.reduce_only,
        "flatten order is reduce-only: {w:?} {:?}",
        h.engine.oms.orders().collect::<Vec<_>>()
    );
    h.quote(dec!(70.2), dec!(70.4));
    assert_eq!(h.position(), dec!(0));
}

#[tokio::test]
async fn restart_adopts_positions_and_cancels_own_leftovers() {
    let mut h = Harness::new();
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.quote(dec!(109.9), dec!(110.1));
    h.engine.start(h.now).await.unwrap();
    h.bar(6, dec!(110));
    h.tick(1000).await;
    h.quote(dec!(109.5), dec!(109.8));
    assert_eq!(h.position(), dec!(9.0909));
    // Leave an order of ours resting, then "crash" (drop the engine, keep the exchange).
    h.bar(7, dec!(111));
    h.engine.markets[0].exposure = dec!(0);
    h.engine.exec.set_target("BTC", dec!(0), h.now);
    h.tick(2000).await;
    assert_eq!(h.engine.venue.snapshot().await.unwrap().open_orders.len(), 1);

    let Harness { engine, events, now, .. } = h;
    let sim = engine.venue;
    let cfg: Config = toml::from_str(CONFIG).unwrap();
    let asset = engine.markets[0].asset.clone();
    let mut engine2 = Engine::new(&cfg, sim, vec![(cfg.markets[0].clone(), asset)], Audit::null(), now + 5_000);
    engine2.start(now + 5_000).await.unwrap();
    assert_eq!(engine2.oms.position("BTC"), dec!(9.0909), "position adopted from the exchange");
    assert!(engine2.venue.snapshot().await.unwrap().open_orders.is_empty(), "own leftover order cancelled");
    drop(events);
}

/// The simulator, except every cancel request fails (as if the network dropped it).
struct CancelsFail(SimExchange);

impl ExchangeApi for CancelsFail {
    async fn place(
        &self,
        orders: &[(hl_client::Cloid, hl_oms::OrderIntent)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        self.0.place(orders).await
    }
    async fn cancel(
        &self,
        _: &[(u32, hl_client::Cloid)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        Err(hl_client::Error::Rejected("connection reset".into()))
    }
    async fn schedule_cancel(&self, at_ms: Option<u64>) -> hl_client::Result<()> {
        self.0.schedule_cancel(at_ms).await
    }
    async fn snapshot(&self) -> hl_client::Result<hl_oms::AccountSnapshot> {
        self.0.snapshot().await
    }
    async fn transfers(&self, start_ms: u64, end_ms: u64) -> hl_client::Result<Vec<hl_oms::Transfer>> {
        self.0.transfers(start_ms, end_ms).await
    }
}

impl hl_engine::engine::Venue for CancelsFail {
    fn on_quote(&self, coin: &str, quote: Quote, exch_time: u64) {
        self.0.on_quote(coin, quote, exch_time);
    }
    fn on_time(&self, now: u64) {
        self.0.set_time(now);
    }
}

async fn resting_order<V: hl_engine::engine::Venue>(engine: &mut Engine<V>, now: &mut u64) {
    for i in 0..6 {
        let t = T0 + i * H;
        let bar = Bar {
            open_time: t,
            close_time: t + H - 1,
            open: dec!(100),
            high: dec!(101),
            low: dec!(99),
            close: dec!(100),
            volume: dec!(1),
        };
        engine.on_bar("BTC", &bar, t + H);
    }
    *now = T0 + 7 * H + 3_000;
    engine.on_quote("BTC", Quote { bid: dec!(109.9), ask: dec!(110.1), recv_ms: *now }, *now);
    engine.start(*now).await.unwrap();
    let t = T0 + 6 * H;
    let bar = Bar {
        open_time: t,
        close_time: t + H - 1,
        open: dec!(110),
        high: dec!(111),
        low: dec!(109),
        close: dec!(110),
        volume: dec!(1),
    };
    engine.on_bar("BTC", &bar, *now);
    *now += 1_000;
    engine.tick(*now).await;
    engine.heartbeat(*now).await;
}

fn engine_with<V: hl_engine::engine::Venue>(venue: V) -> Engine<V> {
    let cfg: Config = toml::from_str(CONFIG).unwrap();
    let asset = AssetInfo {
        coin: "BTC".into(),
        asset: 0,
        sz_decimals: 5,
        max_leverage: 40,
        only_isolated: false,
        is_delisted: false,
        kind: AssetKind::Perp { dex: String::new() },
    };
    Engine::new(&cfg, venue, vec![(cfg.markets[0].clone(), asset)], Audit::null(), T0)
}

fn sim() -> SimExchange {
    SimExchange::new(SimConfig { initial_equity: dec!(10000), maker_fee: dec!(0.00015), taker_fee: dec!(0.00045) }).0
}

#[tokio::test]
async fn shutdown_disarms_dead_man_only_when_orders_are_gone() {
    // Cancels work: orders gone, switch cleared.
    let mut e = engine_with(sim());
    let mut now = 0;
    resting_order(&mut e, &mut now).await;
    assert_eq!(e.venue.snapshot().await.unwrap().open_orders.len(), 1);
    assert!(e.venue.scheduled_cancel().is_some());
    e.shutdown(now + 1_000).await;
    assert!(e.venue.snapshot().await.unwrap().open_orders.is_empty());
    assert_eq!(e.venue.scheduled_cancel(), None);

    // Cancels fail: the order is still resting, so the switch must stay armed.
    let mut e = engine_with(CancelsFail(sim()));
    let mut now = 0;
    resting_order(&mut e, &mut now).await;
    e.shutdown(now + 1_000).await;
    assert_eq!(e.venue.0.snapshot().await.unwrap().open_orders.len(), 1);
    assert!(e.venue.0.scheduled_cancel().is_some(), "exchange will still cancel it at the deadline");
}

#[tokio::test]
async fn cancel_only_kill_cancels_and_never_trades_back_a_racing_fill() {
    let mut h = Harness::with_config(&CONFIG.replace(r#"kill_policy = "flatten""#, r#"kill_policy = "cancel_only""#));
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.quote(dec!(109.9), dec!(110.1));
    h.engine.start(h.now).await.unwrap();
    h.bar(6, dec!(110));
    h.tick(1000).await;
    assert_eq!(h.working().len(), 1, "opening buy resting");

    // Kill while flat, and the opening buy fills before the next tick can cancel it.
    h.engine.kill("operator", h.now);
    h.quote(dec!(109.5), dec!(109.8));
    assert_eq!(h.position(), dec!(9.0909));
    for _ in 0..5 {
        h.tick(2000).await;
    }
    assert!(h.working().is_empty());
    assert_eq!(h.position(), dec!(9.0909), "position kept: no reduce-only order to undo the fill");
    assert_eq!(h.engine.venue.stats().fills, 1);

    // A resting order at kill time is cancelled, and nothing replaces it.
    let mut h = Harness::with_config(&CONFIG.replace(r#"kill_policy = "flatten""#, r#"kill_policy = "cancel_only""#));
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.quote(dec!(109.9), dec!(110.1));
    h.engine.start(h.now).await.unwrap();
    h.bar(6, dec!(110));
    h.tick(1000).await;
    h.engine.kill("operator", h.now);
    h.tick(1000).await;
    for _ in 0..70 {
        h.tick(1000).await;
    }
    assert!(h.engine.venue.snapshot().await.unwrap().open_orders.is_empty());
    assert_eq!(h.position(), dec!(0));
}

#[tokio::test]
async fn reversal_closes_then_opens_within_the_order_limit() {
    // max_order_notional is 1500 and notional 1000: a one-shot $2000 reversal would be rejected.
    let mut h = Harness::new();
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.quote(dec!(109.9), dec!(110.1));
    h.engine.start(h.now).await.unwrap();
    h.bar(6, dec!(110));
    h.tick(1000).await;
    h.quote(dec!(109.5), dec!(109.8));
    assert_eq!(h.position(), dec!(9.0909));

    // Close 95 breaks both the exit low and the 5-bar entry low (99): long → short.
    h.quote(dec!(94.9), dec!(95.1));
    h.bar(7, dec!(95));
    assert_eq!(h.engine.markets[0].exposure, dec!(-1));
    h.tick(1000).await;
    let w = h.engine.oms.working_orders("BTC");
    assert!(w.len() == 1 && w[0].intent.reduce_only && w[0].intent.sz == dec!(9.0909), "close first: {w:?}");
    h.quote(dec!(95.2), dec!(95.4));
    assert_eq!(h.position(), dec!(0));

    h.tick(2000).await;
    let w = h.engine.oms.working_orders("BTC");
    assert!(w.len() == 1 && !w[0].intent.reduce_only && w[0].intent.side == hl_oms::Side::Sell, "then open: {w:?}");
    h.quote(dec!(95.5), dec!(95.7));
    assert_eq!(h.position(), dec!(-10.52631), "short $1000 at the signal price 95");
}

#[tokio::test]
async fn start_cancels_own_leftovers_in_markets_no_longer_configured() {
    let mut h = Harness::new();
    // A previous run of this engine (same name → same cloid tag) left an ETH order; ETH is
    // no longer in the config.
    let ours = hl_oms::CloidGen::new("test", 1).next_cloid();
    let manual = hl_oms::CloidGen::new("someone-else", 1).next_cloid();
    h.engine.venue.on_quote("ETH", Quote { bid: dec!(2000), ask: dec!(2001), recv_ms: h.now }, h.now);
    let eth = |side| hl_oms::OrderIntent {
        coin: "ETH".into(),
        asset: 1,
        side,
        px: dec!(1900),
        sz: dec!(0.01),
        tif: hl_client::types::exchange::Tif::Alo,
        reduce_only: false,
    };
    h.engine.venue.place(&[(ours, eth(hl_oms::Side::Buy)), (manual, eth(hl_oms::Side::Buy))]).await.unwrap();
    h.engine.add_asset_ids([("ETH".to_string(), 1)]);
    h.quote(dec!(99.9), dec!(100.1));
    h.engine.start(h.now).await.unwrap();
    let left: Vec<_> = h.engine.venue.snapshot().await.unwrap().open_orders.into_iter().map(|o| o.cloid).collect();
    assert_eq!(left, [Some(manual)], "ours cancelled, manual order left alone");
}

/// The simulator, optionally without the position marks in its snapshots (as if the exchange
/// could not value a position).
struct Marks {
    sim: SimExchange,
    keep: bool,
}

impl ExchangeApi for Marks {
    async fn place(
        &self,
        orders: &[(hl_client::Cloid, hl_oms::OrderIntent)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        self.sim.place(orders).await
    }
    async fn cancel(
        &self,
        cancels: &[(u32, hl_client::Cloid)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        self.sim.cancel(cancels).await
    }
    async fn schedule_cancel(&self, at_ms: Option<u64>) -> hl_client::Result<()> {
        self.sim.schedule_cancel(at_ms).await
    }
    async fn snapshot(&self) -> hl_client::Result<hl_oms::AccountSnapshot> {
        let mut snap = self.sim.snapshot().await?;
        if !self.keep {
            snap.marks.clear();
        }
        Ok(snap)
    }
    async fn transfers(&self, start_ms: u64, end_ms: u64) -> hl_client::Result<Vec<hl_oms::Transfer>> {
        self.sim.transfers(start_ms, end_ms).await
    }
}

impl hl_engine::engine::Venue for Marks {
    fn on_quote(&self, coin: &str, quote: Quote, exch_time: u64) {
        self.sim.on_quote(coin, quote, exch_time);
    }
    fn on_time(&self, now: u64) {
        self.sim.set_time(now);
    }
}

/// Hold `eth` ETH bought by hand (ETH is not configured), then let a BTC breakout ask for a
/// $1000 long under a $2000 gross limit. Returns whether the BTC order went out.
async fn breakout_with_manual_eth(eth: Decimal, keep_marks: bool) -> bool {
    let sim = sim();
    sim.on_quote("ETH", Quote { bid: dec!(100), ask: dec!(100.1), recv_ms: 0 }, 0);
    let manual = hl_oms::OrderIntent {
        coin: "ETH".into(),
        asset: 1,
        side: hl_oms::Side::Buy,
        px: dec!(101),
        sz: eth,
        tif: hl_client::types::exchange::Tif::Ioc,
        reduce_only: false,
    };
    sim.place(&[(hl_oms::CloidGen::new("manual", 1).next_cloid(), manual)]).await.unwrap();
    assert_eq!(sim.snapshot().await.unwrap().positions["ETH"], eth);

    let mut e = engine_with(Marks { sim, keep: keep_marks });
    let mut now = 0;
    resting_order(&mut e, &mut now).await;
    assert_eq!(e.oms.position("ETH"), eth, "manual position adopted");
    !e.oms.working_orders("BTC").is_empty()
}

#[tokio::test]
async fn gross_limit_counts_positions_outside_the_configured_markets() {
    assert!(breakout_with_manual_eth(dec!(1), true).await, "$100 ETH + $1000 BTC fits under $2000");
    assert!(!breakout_with_manual_eth(dec!(15), true).await, "$1500 ETH + $1000 BTC does not");
    assert!(!breakout_with_manual_eth(dec!(1), false).await, "an ETH position that cannot be valued blocks new risk");
}

/// The simulator, except cancels are answered with an error status and do nothing.
struct CancelsIgnored(SimExchange);

impl ExchangeApi for CancelsIgnored {
    async fn place(
        &self,
        orders: &[(hl_client::Cloid, hl_oms::OrderIntent)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        self.0.place(orders).await
    }
    async fn cancel(
        &self,
        cancels: &[(u32, hl_client::Cloid)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        Ok(cancels.iter().map(|_| hl_client::types::exchange::ActionStatus::Error("busy".into())).collect())
    }
    async fn schedule_cancel(&self, at_ms: Option<u64>) -> hl_client::Result<()> {
        self.0.schedule_cancel(at_ms).await
    }
    async fn snapshot(&self) -> hl_client::Result<hl_oms::AccountSnapshot> {
        self.0.snapshot().await
    }
    async fn transfers(&self, start_ms: u64, end_ms: u64) -> hl_client::Result<Vec<hl_oms::Transfer>> {
        self.0.transfers(start_ms, end_ms).await
    }
}

impl hl_engine::engine::Venue for CancelsIgnored {}

#[tokio::test]
async fn start_refuses_to_trade_while_a_leftover_order_is_still_open() {
    let sim = sim();
    sim.on_quote("BTC", Quote { bid: dec!(99.9), ask: dec!(100.1), recv_ms: 0 }, 0);
    let leftover = hl_oms::OrderIntent {
        coin: "BTC".into(),
        asset: 0,
        side: hl_oms::Side::Buy,
        px: dec!(95),
        sz: dec!(1),
        tif: hl_client::types::exchange::Tif::Alo,
        reduce_only: false,
    };
    // Same engine name ("test") → our cloid tag.
    sim.place(&[(hl_oms::CloidGen::new("test", 1).next_cloid(), leftover)]).await.unwrap();

    let mut e = engine_with(CancelsIgnored(sim));
    let err = e.start(T0).await.unwrap_err();
    assert!(err.to_string().contains("still open"), "{err}");
    assert!(!e.is_started(), "no trading while risk cannot see the leftover order");
}

/// A flat account with a manual ETH buy resting below the market (ETH is not configured), then
/// a BTC breakout asks for a $1000 long under a $2000 gross limit. Returns whether it went out.
async fn breakout_with_resting_manual_eth_buy(eth: Decimal) -> bool {
    let sim = sim();
    sim.on_quote("ETH", Quote { bid: dec!(100), ask: dec!(100.1), recv_ms: 0 }, 0);
    let manual = hl_oms::OrderIntent {
        coin: "ETH".into(),
        asset: 1,
        side: hl_oms::Side::Buy,
        px: dec!(90),
        sz: eth,
        tif: hl_client::types::exchange::Tif::Alo,
        reduce_only: false,
    };
    sim.place(&[(hl_oms::CloidGen::new("manual", 1).next_cloid(), manual)]).await.unwrap();

    let mut e = engine_with(sim);
    let mut now = 0;
    resting_order(&mut e, &mut now).await;
    assert_eq!(e.oms.position("ETH"), dec!(0));
    assert_eq!(e.venue.snapshot().await.unwrap().open_orders.iter().filter(|o| o.coin == "ETH").count(), 1);
    !e.oms.working_orders("BTC").is_empty()
}

#[tokio::test]
async fn gross_limit_reserves_room_for_resting_orders_the_engine_does_not_manage() {
    assert!(breakout_with_resting_manual_eth_buy(dec!(1)).await, "$90 ETH bid + $1000 BTC fits under $2000");
    assert!(!breakout_with_resting_manual_eth_buy(dec!(16.7)).await, "$1503 ETH bid + $1000 BTC does not");
}

#[tokio::test]
async fn an_order_filled_while_fills_were_lost_is_not_placed_again() {
    let mut h = Harness::new();
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.quote(dec!(109.9), dec!(110.1));
    h.engine.start(h.now).await.unwrap();
    h.bar(6, dec!(110));
    h.tick(1000).await;
    assert_eq!(h.working().len(), 1, "entry order resting");

    // The market trades through our bid while the fill stream is down: the fill message is lost.
    h.engine.on_quote("BTC", Quote { bid: dec!(109.5), ask: dec!(109.8), recv_ms: h.now }, h.now);
    while h.events.try_recv().is_ok() {}
    h.last_quote = Some((dec!(109.5), dec!(109.8)));

    // Reconcile: the order is gone, the exchange holds the long we have not seen yet.
    h.now += 30_000;
    h.quote(dec!(109.5), dec!(109.8));
    h.engine.reconcile(h.now).await;
    assert_eq!(h.position(), dec!(0));
    assert!(h.engine.oms.position_unsettled("BTC"));
    h.tick(1000).await;
    assert!(h.working().is_empty(), "the filled entry must not be bought a second time");

    // Next reconcile adopts the exchange's position: at target, nothing to do.
    h.now += 30_000;
    h.quote(dec!(109.5), dec!(109.8));
    h.engine.reconcile(h.now).await;
    assert_eq!(h.position(), dec!(9.0909));
    assert!(!h.engine.oms.position_unsettled("BTC"));
    h.tick(1000).await;
    assert!(h.working().is_empty());
    assert_eq!(h.engine.venue.snapshot().await.unwrap().positions["BTC"], dec!(9.0909), "bought once");
}

#[tokio::test]
async fn nothing_is_placed_after_a_cancel_until_its_executed_size_is_known() {
    let mut h = Harness::new();
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.quote(dec!(109.9), dec!(110.1));
    h.engine.start(h.now).await.unwrap();
    h.bar(6, dec!(110));
    h.tick(1000).await;
    assert_eq!(h.working().len(), 1, "entry bid resting");

    // The market moves away: the executor cancels the stale bid to requote. The order update
    // that would say how much of it filled first is lost (the stream is down).
    h.now += 6_000;
    h.engine.on_quote("BTC", Quote { bid: dec!(111.9), ask: dec!(112.1), recv_ms: h.now }, h.now);
    h.engine.tick(h.now).await;
    while h.events.try_recv().is_ok() {}
    assert!(h.working().is_empty(), "stale bid cancelled");
    assert!(h.engine.oms.position_unsettled("BTC"));
    for _ in 0..3 {
        h.now += 1_000;
        h.engine.on_quote("BTC", Quote { bid: dec!(111.9), ask: dec!(112.1), recv_ms: h.now }, h.now);
        h.engine.tick(h.now).await;
        assert!(h.working().is_empty(), "no replacement while the cancelled order's fills are unknown");
    }

    // Reconcile: off the book, positions agree (it had not filled) → requote.
    h.engine.reconcile(h.now).await;
    assert!(!h.engine.oms.position_unsettled("BTC"));
    h.tick(1000).await;
    assert_eq!(h.working().len(), 1, "requoted once settled");
    assert_eq!(h.working()[0].1, dec!(111.9));
}

/// History in which a breakout to 110 happened before the engine started.
fn replay_into_a_long(h: &mut Harness) {
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.bar(6, dec!(110));
    h.quote(dec!(109.9), dec!(110.1));
    assert_eq!(h.engine.markets[0].exposure, dec!(1), "replay ends mid-trend");
}

#[tokio::test]
async fn a_flat_start_mid_trend_waits_for_the_next_signal() {
    let mut h = Harness::new();
    replay_into_a_long(&mut h);
    h.engine.start(h.now).await.unwrap();
    h.tick(1000).await;
    assert!(h.working().is_empty(), "no mid-trend entry");
    assert_eq!(h.engine.exec.target("BTC"), Some(dec!(0)));

    // The trend ends (exit signal): now in step with the strategy, still flat.
    for (i, c) in [(7, dec!(108)), (8, dec!(109)), (9, dec!(108)), (10, dec!(104))] {
        h.bar(i, c);
    }
    assert_eq!(h.engine.markets[0].exposure, dec!(0));
    assert!(h.engine.markets[0].waiting_for_signal.is_none());
    h.tick(1000).await;
    assert!(h.working().is_empty());

    // A fresh breakout: entered.
    h.quote(dec!(119.9), dec!(120.1));
    h.bar(11, dec!(120));
    h.tick(1000).await;
    assert_eq!(h.working().len(), 1, "enters on the next signal");
    assert_eq!(h.working()[0].0, hl_oms::Side::Buy);
}

#[tokio::test]
async fn a_restart_keeps_a_position_in_the_replayed_direction() {
    let mut h = Harness::new();
    replay_into_a_long(&mut h);
    // The previous run left the long on the account.
    let held = hl_oms::OrderIntent {
        coin: "BTC".into(),
        asset: 0,
        side: hl_oms::Side::Buy,
        px: dec!(111),
        sz: dec!(9.0909),
        tif: hl_client::types::exchange::Tif::Ioc,
        reduce_only: false,
    };
    h.engine.venue.place(&[(hl_oms::CloidGen::new("earlier", 1).next_cloid(), held)]).await.unwrap();
    h.drain();
    h.engine.start(h.now).await.unwrap();
    h.tick(1000).await;
    assert!(h.engine.markets[0].waiting_for_signal.is_none());
    assert_eq!(h.position(), dec!(9.0909));
    assert!(h.working().is_empty(), "kept, not closed");
}

#[tokio::test]
async fn enter_mid_trend_follows_the_replayed_direction_at_once() {
    let mut h = Harness::with_config(
        &CONFIG.replace("kill_policy = \"flatten\"", "kill_policy = \"flatten\"\nenter_mid_trend = true"),
    );
    replay_into_a_long(&mut h);
    h.engine.start(h.now).await.unwrap();
    h.tick(1000).await;
    assert_eq!(h.working().len(), 1, "enters the running trend");
}

fn alerts_of(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> Vec<String> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

#[tokio::test]
async fn a_withdrawal_is_not_a_loss_but_a_real_loss_after_it_still_trips_the_switch() {
    let mut h = Harness::new();
    let (alerts, mut rx) = Alerts::new("test", 0);
    h.engine.set_alerts(alerts);
    for i in 0..6 {
        h.bar(i, dec!(100));
    }
    h.quote(dec!(109.9), dec!(110.1));
    h.engine.start(h.now).await.unwrap();
    h.tick(1000).await;

    // Half the account is withdrawn: equity −50%, nothing lost.
    h.engine.venue.transfer(dec!(-5000));
    // Reads ending at the very millisecond of the withdrawal: the next window starts there
    // again, and must not count it twice.
    h.engine.reconcile(h.now).await;
    h.engine.reconcile(h.now).await;
    assert_eq!(h.engine.risk.transfers(), dec!(-5000));
    for _ in 0..3 {
        h.tick(1000).await;
        h.engine.reconcile(h.now).await;
    }
    assert!(h.engine.risk.killed().is_none(), "{:?}", h.engine.risk.killed());
    let sent = alerts_of(&mut rx);
    assert!(sent.iter().any(|a| a.contains("withdraw -5000 USD seen")), "{sent:?}");

    // Then a real loss: 9.09 BTC × −40 ≈ −$364, now −7% of the 5000 left.
    h.bar(6, dec!(110));
    h.tick(1000).await;
    h.quote(dec!(109.5), dec!(109.8));
    assert_eq!(h.position(), dec!(9.0909));
    h.engine.reconcile(h.now).await;
    h.quote(dec!(69.9), dec!(70.1));
    h.engine.reconcile(h.now).await;
    h.engine.reconcile(h.now).await;
    let reason = &h.engine.risk.killed().expect("killed").reason;
    assert!(reason.contains("daily loss 7."), "{reason}");
    let sent = alerts_of(&mut rx);
    assert!(sent.iter().any(|a| a.starts_with("🚨") && a.contains("KILL SWITCH")), "{sent:?}");
}

#[tokio::test]
async fn a_ledger_entry_the_engine_cannot_value_is_alerted() {
    let mut h = Harness::new();
    let (alerts, mut rx) = Alerts::new("test", 0);
    h.engine.set_alerts(alerts);
    h.quote(dec!(99.9), dec!(100.1));
    h.engine.start(h.now).await.unwrap();
    h.tick(1000).await;
    h.engine.venue.ledger_entry("somethingNew", dec!(-100), None);
    h.tick(1000).await;
    h.engine.reconcile(h.now).await;
    h.engine.reconcile(h.now).await;
    let sent = alerts_of(&mut rx);
    assert!(sent.iter().any(|a| a.starts_with("⚠️") && a.contains("somethingNew")), "{sent:?}");
    // Counted as a 1% loss: under the limit.
    assert!(h.engine.risk.killed().is_none());
}

/// A venue whose transfer ledger can be switched off.
struct LedgerDown {
    sim: SimExchange,
    down: std::sync::atomic::AtomicBool,
}

impl ExchangeApi for LedgerDown {
    async fn place(
        &self,
        orders: &[(hl_client::Cloid, hl_oms::OrderIntent)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        self.sim.place(orders).await
    }
    async fn cancel(
        &self,
        cancels: &[(u32, hl_client::Cloid)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        self.sim.cancel(cancels).await
    }
    async fn schedule_cancel(&self, at_ms: Option<u64>) -> hl_client::Result<()> {
        self.sim.schedule_cancel(at_ms).await
    }
    async fn snapshot(&self) -> hl_client::Result<hl_oms::AccountSnapshot> {
        self.sim.snapshot().await
    }
    async fn transfers(&self, start_ms: u64, end_ms: u64) -> hl_client::Result<Vec<hl_oms::Transfer>> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(hl_client::Error::Api { status: 500, body: "ledger unavailable".into() });
        }
        self.sim.transfers(start_ms, end_ms).await
    }
}

impl hl_engine::engine::Venue for LedgerDown {
    fn on_time(&self, now: u64) {
        self.sim.set_time(now);
    }
}

#[tokio::test]
async fn without_the_ledger_equity_is_not_judged_and_a_withdrawal_then_is_still_not_a_loss() {
    let venue = LedgerDown { sim: sim(), down: false.into() };
    let mut engine = engine_with(venue);
    let (alerts, mut rx) = Alerts::new("test", 0);
    engine.set_alerts(alerts);
    let mut now = T0 + 1_000;
    engine.venue.sim.set_time(now);
    engine.start(now).await.unwrap();

    engine.venue.down.store(true, std::sync::atomic::Ordering::SeqCst);
    now += 1_000;
    engine.venue.sim.set_time(now);
    engine.venue.sim.transfer(dec!(-5000));
    for i in 1..=3 {
        now += 30_000;
        engine.venue.sim.set_time(now);
        engine.reconcile(now).await;
        assert!(engine.risk.killed().is_none(), "round {i}: the withdrawal is not known yet, so equity is not judged");
    }
    let sent = alerts_of(&mut rx);
    assert_eq!(sent.len(), 2, "{sent:?}"); // start, then the third failure
    assert!(sent[1].contains("Cannot read the account (3 reconciles in a row)"), "{sent:?}");

    engine.venue.down.store(false, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..2 {
        now += 30_000;
        engine.venue.sim.set_time(now);
        engine.reconcile(now).await;
    }
    assert!(engine.risk.killed().is_none());
    let sent = alerts_of(&mut rx);
    assert!(sent.iter().any(|a| a.contains("withdraw -5000 USD seen")), "{sent:?}");
    assert!(sent.iter().any(|a| a.contains("Account reads work again")), "{sent:?}");
}

/// A venue whose BTC orders take a while to be answered.
struct SlowBtcPlaces(SimExchange);

impl ExchangeApi for SlowBtcPlaces {
    async fn place(
        &self,
        orders: &[(hl_client::Cloid, hl_oms::OrderIntent)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        if orders.iter().any(|(_, o)| o.coin == "BTC") {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        self.0.place(orders).await
    }
    async fn cancel(
        &self,
        cancels: &[(u32, hl_client::Cloid)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        self.0.cancel(cancels).await
    }
    async fn schedule_cancel(&self, at_ms: Option<u64>) -> hl_client::Result<()> {
        self.0.schedule_cancel(at_ms).await
    }
    async fn snapshot(&self) -> hl_client::Result<hl_oms::AccountSnapshot> {
        self.0.snapshot().await
    }
    async fn transfers(&self, start_ms: u64, end_ms: u64) -> hl_client::Result<Vec<hl_oms::Transfer>> {
        self.0.transfers(start_ms, end_ms).await
    }
}

impl hl_engine::engine::Venue for SlowBtcPlaces {
    fn on_quote(&self, coin: &str, quote: Quote, exch_time: u64) {
        self.0.on_quote(coin, quote, exch_time);
    }
    fn on_time(&self, now: u64) {
        self.0.set_time(now);
    }
}

#[tokio::test]
async fn a_slow_request_for_one_market_ages_the_next_markets_quote() {
    let text = CONFIG
        .replace("[strategy]", "[[markets]]\ncoin = \"ETH\"\ninterval = \"1h\"\nnotional = 1000\n\n[strategy]")
        .replace("max_drawdown_pct = 10", "max_drawdown_pct = 10\nmax_quote_age_ms = 250");
    let cfg: Config = toml::from_str(&text).unwrap();
    let asset = |coin: &str, asset: u32| AssetInfo {
        coin: coin.into(),
        asset,
        sz_decimals: 4,
        max_leverage: 40,
        only_isolated: false,
        is_delisted: false,
        kind: AssetKind::Perp { dex: String::new() },
    };
    let mut engine = Engine::new(
        &cfg,
        SlowBtcPlaces(sim()),
        vec![(cfg.markets[0].clone(), asset("BTC", 0)), (cfg.markets[1].clone(), asset("ETH", 1))],
        Audit::null(),
        T0,
    );
    let now = T0 + 1_000;
    engine.venue.0.set_time(now);
    for coin in ["BTC", "ETH"] {
        engine.on_quote(coin, Quote { bid: dec!(99.9), ask: dec!(100.1), recv_ms: now }, now);
    }
    engine.start(now).await.unwrap();
    for coin in ["BTC", "ETH"] {
        engine.exec.set_target(coin, dec!(1), now);
    }
    // Both quotes are 50 ms old when the tick starts; BTC's order takes 300 ms, after which
    // ETH's quote is 350 ms old: over the 250 ms limit, so ETH must not be placed on it.
    engine.tick(now + 50).await;
    assert_eq!(engine.oms.working_orders("BTC").len(), 1);
    assert!(engine.oms.working_orders("ETH").is_empty(), "placed on a quote older than allowed");
}

/// Every order request takes 300 ms.
struct SlowRequests(SimExchange);

impl ExchangeApi for SlowRequests {
    async fn place(
        &self,
        orders: &[(hl_client::Cloid, hl_oms::OrderIntent)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        self.0.place(orders).await
    }
    async fn cancel(
        &self,
        cancels: &[(u32, hl_client::Cloid)],
    ) -> hl_client::Result<Vec<hl_client::types::exchange::ActionStatus>> {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        self.0.cancel(cancels).await
    }
    async fn schedule_cancel(&self, at_ms: Option<u64>) -> hl_client::Result<()> {
        self.0.schedule_cancel(at_ms).await
    }
    async fn snapshot(&self) -> hl_client::Result<hl_oms::AccountSnapshot> {
        self.0.snapshot().await
    }
    async fn transfers(&self, start_ms: u64, end_ms: u64) -> hl_client::Result<Vec<hl_oms::Transfer>> {
        self.0.transfers(start_ms, end_ms).await
    }
}

impl hl_engine::engine::Venue for SlowRequests {
    fn on_quote(&self, coin: &str, quote: Quote, exch_time: u64) {
        self.0.on_quote(coin, quote, exch_time);
    }
    fn on_time(&self, now: u64) {
        self.0.set_time(now);
    }
}

#[tokio::test]
async fn a_tick_stops_sending_once_over_budget_and_the_next_starts_where_it_stopped() {
    let text = CONFIG
        .replace("[strategy]", "[[markets]]\ncoin = \"ETH\"\ninterval = \"1h\"\nnotional = 1000\n\n[strategy]")
        + "\n[timing]\ntick_budget_ms = 100\n";
    let cfg: Config = toml::from_str(&text).unwrap();
    assert_eq!(cfg.timing.tick_budget_ms, 100);
    let asset = |coin: &str, asset: u32| AssetInfo {
        coin: coin.into(),
        asset,
        sz_decimals: 4,
        max_leverage: 40,
        only_isolated: false,
        is_delisted: false,
        kind: AssetKind::Perp { dex: String::new() },
    };
    let mut engine = Engine::new(
        &cfg,
        SlowRequests(sim()),
        vec![(cfg.markets[0].clone(), asset("BTC", 0)), (cfg.markets[1].clone(), asset("ETH", 1))],
        Audit::null(),
        T0,
    );
    let now = T0 + 1_000;
    engine.venue.0.set_time(now);
    for coin in ["BTC", "ETH"] {
        engine.on_quote(coin, Quote { bid: dec!(99.9), ask: dec!(100.1), recv_ms: now }, now);
    }
    engine.start(now).await.unwrap();
    engine.exec.set_target("BTC", dec!(1), now);
    engine.exec.set_target("ETH", dec!(1), now);
    // BTC's order takes 300 ms, past the 100 ms budget: the tick returns without ETH's.
    engine.tick(now).await;
    assert_eq!(engine.oms.working_orders("BTC").len(), 1);
    assert!(engine.oms.working_orders("ETH").is_empty(), "kept sending past the budget");
    // BTC now wants a (slow) cancel every tick. ETH, left out last time, must go first,
    // or BTC's request would use up every tick and ETH would never be placed.
    let later = now + 5_000;
    engine.venue.0.set_time(later);
    for coin in ["BTC", "ETH"] {
        engine.on_quote(coin, Quote { bid: dec!(99.9), ask: dec!(100.1), recv_ms: later }, later);
    }
    engine.exec.set_target("BTC", dec!(0), later);
    engine.tick(later).await;
    assert_eq!(engine.oms.working_orders("ETH").len(), 1, "the market left out was starved");
}
