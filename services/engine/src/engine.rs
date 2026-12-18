//! The engine core: strategy signals → target positions → risk-checked orders, plus
//! reconciliation, the kill switch and the dead-man switch.
//!
//! It does no IO of its own except through the [`Venue`] (the exchange or the simulator), and
//! takes the current time as an argument, so the integration tests drive it step by step with
//! the simulator exactly as the live loop does with real data.

use std::collections::HashMap;
use std::path::Path;

use hl_client::types::exchange::ActionStatus;
use hl_client::{AssetInfo, Cloid};
use hl_oms::exchange::{ExchangeApi, ExchangeEvent, HlExchange};
use hl_oms::executor::{ExecAction, Executor};
use hl_oms::risk::{OrderCheck, RiskEngine, RiskReject};
use hl_oms::sim::{SimExchange, SimStats};
use hl_oms::{AccountSnapshot, CloidGen, Oms, OrderIntent, OrderStatus, Quote, Transfer};
use hl_strategy::{Bar, Strategy};
use rust_decimal::Decimal;
use serde_json::json;
use tracing::{error, info, warn};

use crate::alert::{Alerts, Level};
use crate::audit::Audit;
use crate::config::{Config, KillPolicy, MarketConfig, Timing};

/// Rounds of cancel-and-check for leftover orders before `start` gives up.
const START_CANCEL_ATTEMPTS: usize = 3;
/// Alert once this many reconciles in a row could not read the account.
const ACCOUNT_FAILURES_ALERT: u32 = 3;

/// The exchange plus the hooks the simulator needs to follow the market.
pub trait Venue: ExchangeApi {
    fn on_quote(&self, _coin: &str, _quote: Quote, _exch_time: u64) {}
    fn on_time(&self, _now: u64) {}
    fn on_funding(&self, _coin: &str, _rate: Decimal, _mark: Decimal) {}
    fn sim_stats(&self) -> Option<SimStats> {
        None
    }
}

impl Venue for HlExchange {}

impl Venue for SimExchange {
    fn on_quote(&self, coin: &str, quote: Quote, exch_time: u64) {
        SimExchange::on_quote(self, coin, quote, exch_time);
    }
    fn on_time(&self, now: u64) {
        self.set_time(now);
    }
    fn on_funding(&self, coin: &str, rate: Decimal, mark: Decimal) {
        self.apply_funding(coin, rate, mark);
    }
    fn sim_stats(&self) -> Option<SimStats> {
        Some(self.stats())
    }
}

pub struct Market {
    pub cfg: MarketConfig,
    pub asset: AssetInfo,
    pub interval_ms: u64,
    pub strategy: Box<dyn Strategy>,
    pub last_bar_open: Option<u64>,
    pub quote: Option<Quote>,
    /// Exchange timestamp of `quote`: WebSocket and REST quotes can arrive out of order.
    pub quote_time: u64,
    /// Hourly funding rate and mark price from the asset context.
    pub funding: Option<Decimal>,
    pub mark: Option<Decimal>,
    pub exposure: Decimal,
    /// Replayed exposure held back at startup until the strategy's next signal (see
    /// `Config::enter_mid_trend`). While set, the market targets flat.
    pub waiting_for_signal: Option<Decimal>,
    blocked_until: u64,
}

impl Market {
    pub fn coin(&self) -> &str {
        &self.asset.coin
    }

    /// The exposure to trade: the strategy's, unless it is held back until its next signal.
    pub fn target_exposure(&self) -> Decimal {
        if self.waiting_for_signal.is_some() { Decimal::ZERO } else { self.exposure }
    }

    /// Best available price: quote mid, else mark.
    pub fn price(&self) -> Option<Decimal> {
        self.quote.map(|q| q.mid()).or(self.mark)
    }
}

pub struct Engine<V: Venue> {
    pub venue: V,
    pub oms: Oms,
    pub risk: RiskEngine,
    pub exec: Executor,
    pub markets: Vec<Market>,
    pub equity: Option<Decimal>,
    /// Asset ids of every coin the snapshot can contain, not only the configured markets, so
    /// our own leftover orders in a market removed from the config can still be cancelled.
    asset_ids: HashMap<String, u32>,
    /// Exchange marks from the latest account snapshot: values positions in coins without a
    /// configured market (manual trades, markets removed from the config).
    account_marks: HashMap<String, Decimal>,
    audit: Audit,
    kill_policy: KillPolicy,
    enter_mid_trend: bool,
    timing: Timing,
    started: bool,
    funding_hour: Option<u64>,
    /// The market a tick starts at: where the last tick ran out of time, so none is starved.
    tick_cursor: usize,
    dead_man_ok: bool,
    alerts: Alerts,
    /// Transfers are counted up to this exchange time (the latest snapshot's)…
    ledger_through: u64,
    /// …including these, at exactly that time (the next window starts there again).
    ledger_seen: Vec<String>,
    /// Reconciles in a row that could not read the account (snapshot or ledger).
    account_failures: u32,
}

/// Exchange time up to which a snapshot includes everything: its oldest DEX read.
fn snapshot_through(snap: &AccountSnapshot) -> u64 {
    snap.as_of.values().copied().min().unwrap_or(snap.time)
}

fn signed(d: Decimal) -> String {
    if d > Decimal::ZERO { format!("+{d}") } else { d.to_string() }
}

impl<V: Venue> Engine<V> {
    pub fn new(cfg: &Config, venue: V, markets: Vec<(MarketConfig, AssetInfo)>, audit: Audit, now: u64) -> Self {
        let asset_ids = markets.iter().map(|(_, a)| (a.coin.clone(), a.asset)).collect();
        let markets = markets
            .into_iter()
            .map(|(m, asset)| Market {
                interval_ms: hl_strategy::bar::interval_ms(&m.interval).unwrap_or(3_600_000),
                strategy: cfg.strategy.build(&format!("{}:{}", cfg.name, asset.coin)),
                cfg: m,
                asset,
                last_bar_open: None,
                quote: None,
                quote_time: 0,
                funding: None,
                mark: None,
                exposure: Decimal::ZERO,
                waiting_for_signal: None,
                blocked_until: 0,
            })
            .collect();
        Self {
            venue,
            oms: Oms::new(CloidGen::new(&cfg.name, now)),
            risk: RiskEngine::new(cfg.risk.clone()),
            exec: Executor::new(cfg.exec.clone()),
            markets,
            equity: None,
            asset_ids,
            account_marks: HashMap::new(),
            audit,
            kill_policy: cfg.kill_policy,
            enter_mid_trend: cfg.enter_mid_trend,
            timing: cfg.timing,
            started: false,
            funding_hour: None,
            tick_cursor: 0,
            dead_man_ok: true,
            alerts: Alerts::disabled(),
            ledger_through: 0,
            ledger_seen: Vec::new(),
            account_failures: 0,
        }
    }

    /// Send alerts here (Telegram); without this they are only logged.
    pub fn set_alerts(&mut self, alerts: Alerts) {
        self.alerts = alerts;
    }

    pub fn alerts(&self) -> &Alerts {
        &self.alerts
    }

    /// Register asset ids beyond the configured markets (the runner passes the whole universe).
    pub fn add_asset_ids(&mut self, ids: impl IntoIterator<Item = (String, u32)>) {
        self.asset_ids.extend(ids);
    }

    /// `(asset, cloid)` for each of our own orders in `orders`. Orders whose asset id is
    /// unknown cannot be cancelled by cloid and are reported.
    fn own_cancels(&self, orders: &[hl_oms::ExchangeOrder]) -> Vec<(u32, Cloid)> {
        orders
            .iter()
            .filter_map(|o| o.cloid.filter(|c| self.oms.is_ours(c)).map(|c| (o, c)))
            .filter_map(|(o, c)| match self.asset_ids.get(&o.coin) {
                Some(a) => Some((*a, c)),
                None => {
                    error!(coin = %o.coin, oid = o.oid, "own order in an unknown market; cancel it manually");
                    None
                }
            })
            .collect()
    }

    fn index(&self, coin: &str) -> Option<usize> {
        self.markets.iter().position(|m| m.asset.coin == coin)
    }

    pub fn is_started(&self) -> bool {
        self.started
    }

    // ---- inputs -------------------------------------------------------------------------

    /// Feed a closed bar. Returns true if it was new.
    pub fn on_bar(&mut self, coin: &str, bar: &Bar, now: u64) -> bool {
        let Some(i) = self.index(coin) else { return false };
        let m = &mut self.markets[i];
        if m.last_bar_open.is_some_and(|t| bar.open_time <= t) {
            return false;
        }
        let prev = m.exposure;
        m.exposure = m.strategy.on_bar(bar).clamp(Decimal::NEGATIVE_ONE, Decimal::ONE);
        m.last_bar_open = Some(bar.open_time);
        if m.waiting_for_signal.is_some_and(|held| held != m.exposure) {
            // The strategy moved on from the direction held back at startup: a fresh signal.
            m.waiting_for_signal = None;
        }
        let exposure = m.exposure;
        if self.started {
            self.audit.log(
                now,
                "bar",
                json!({"coin": coin, "open_time": bar.open_time, "close": bar.close, "exposure": exposure}),
            );
        }
        if exposure != prev || self.exec.target(coin).is_none() {
            if self.started {
                info!(coin, %prev, %exposure, close = %bar.close, "signal");
            }
            self.update_target(i, bar.close, now);
        }
        true
    }

    /// Size the target from the current exposure. Called on signal changes only, so the size
    /// is fixed when the signal fires instead of drifting with every price move.
    fn update_target(&mut self, i: usize, fallback_px: Decimal, now: u64) {
        if self.risk.killed().is_some() {
            return;
        }
        let m = &self.markets[i];
        let px = m.price().unwrap_or(fallback_px);
        if px <= Decimal::ZERO {
            return;
        }
        let exposure = m.target_exposure();
        let qty = m.asset.round_sz((exposure * m.cfg.notional / px).abs());
        let target = if exposure < Decimal::ZERO { -qty } else { qty };
        let coin = m.asset.coin.clone();
        if self.exec.target(&coin) != Some(target) {
            self.exec.set_target(&coin, target, now);
            if self.started {
                self.audit.log(now, "target", json!({"coin": coin, "target": target, "px": px}));
            }
        }
    }

    /// Feed best bid / ask. `exch_time` is the exchange's timestamp; a quote older than the
    /// one already held is dropped (a queued WebSocket message must not overwrite a newer REST
    /// snapshot), but an equally old one still refreshes the receive time.
    pub fn on_quote(&mut self, coin: &str, quote: Quote, exch_time: u64) {
        let Some(i) = self.index(coin) else { return };
        let m = &mut self.markets[i];
        if exch_time < m.quote_time {
            return;
        }
        m.quote_time = exch_time;
        m.quote = Some(quote);
        self.venue.on_quote(coin, quote, exch_time);
    }

    pub fn on_ctx(&mut self, coin: &str, funding: Decimal, mark: Decimal) {
        if let Some(i) = self.index(coin) {
            self.markets[i].funding = Some(funding);
            self.markets[i].mark = Some(mark);
        }
    }

    pub fn on_event(&mut self, ev: ExchangeEvent, now: u64) {
        match ev {
            ExchangeEvent::Fill(f) => {
                if self.oms.on_fill(&f, now) {
                    info!(coin = %f.coin, side = ?f.side, px = %f.px, sz = %f.sz, fee = %f.fee, crossed = f.crossed,
                        position = %self.oms.position(&f.coin), "fill");
                    self.audit.log(now, "fill", json!(f));
                }
            }
            ExchangeEvent::OrderUpdate(u) => {
                self.oms.on_order_update(&u, now);
                self.audit.log(now, "order_update", json!(u));
            }
        }
    }

    // ---- lifecycle ----------------------------------------------------------------------

    /// Clean up our leftover orders, take over the account's positions, then trade.
    ///
    /// The OMS does not know leftover orders, so risk checks could not count them: trading
    /// starts only once a snapshot shows none of ours open. Positions are adopted from that
    /// snapshot, so a leftover that filled before its cancel is included.
    pub async fn start(&mut self, now: u64) -> anyhow::Result<()> {
        let mut snap = self.venue.snapshot().await?;
        let mut cancelled = 0;
        for _ in 0..START_CANCEL_ATTEMPTS {
            let leftovers = self.own_cancels(&snap.open_orders);
            if leftovers.is_empty() {
                break;
            }
            warn!(count = leftovers.len(), "cancelling orders left by a previous run");
            cancelled += leftovers.len();
            match self.venue.cancel(&leftovers).await {
                Ok(statuses) => {
                    for st in statuses.iter().filter(|s| matches!(s, ActionStatus::Error(_) | ActionStatus::Unknown(_)))
                    {
                        warn!(status = ?st, "leftover cancel not confirmed");
                    }
                }
                Err(e) => warn!(error = %e, "cancelling leftover orders failed"),
            }
            snap = self.venue.snapshot().await?;
        }
        let left = snap.open_orders.iter().filter(|o| o.cloid.is_some_and(|c| self.oms.is_ours(&c))).count();
        if left > 0 {
            self.audit.log(now, "start_orders_left", json!({"orders": left}));
            anyhow::bail!(
                "{left} order(s) of ours from a previous run are still open after cancelling; not trading \
                 (cancel them by hand, then restart)"
            );
        }
        self.oms.adopt_snapshot(&snap);
        self.account_marks.extend(snap.marks.clone());
        // Transfers before this are part of the starting equity.
        self.ledger_through = snapshot_through(&snap);
        self.risk.on_account(snap.equity, now);
        self.equity = Some(snap.equity);
        if !self.enter_mid_trend {
            // The replay may leave a strategy mid-trend. Keep a position the account already
            // holds in that direction (a restart); otherwise wait for the next signal rather
            // than enter (or reverse into) a trend that started before this run.
            for m in &mut self.markets {
                let pos = self.oms.position(&m.asset.coin);
                let holding = !pos.is_zero() && (pos > Decimal::ZERO) == (m.exposure > Decimal::ZERO);
                if !m.exposure.is_zero() && !holding {
                    info!(coin = %m.asset.coin, exposure = %m.exposure, "mid-trend at start; waiting for the next signal");
                    m.waiting_for_signal = Some(m.exposure);
                    // Replaces the target the replay set, even if no price is known yet.
                    self.exec.set_target(&m.asset.coin, Decimal::ZERO, now);
                }
            }
        }
        let positions: Vec<_> =
            self.markets.iter().map(|m| (m.coin().to_owned(), self.oms.position(m.coin()))).collect();
        info!(equity = %snap.equity, ?positions, "engine started");
        let waiting: Vec<&str> =
            self.markets.iter().filter(|m| m.waiting_for_signal.is_some()).map(|m| m.coin()).collect();
        let mut text =
            format!("Engine started. Equity {} USD; positions {:?}", snap.equity.round_dp(2), snap.positions);
        if !waiting.is_empty() {
            text += &format!("; waiting for the next signal in {waiting:?}");
        }
        self.alerts.send(now, Level::Info, "start", &text);
        self.audit.log(
            now,
            "start",
            json!({"equity": snap.equity, "positions": snap.positions, "leftover_orders": cancelled}),
        );
        // Size targets now that prices are known.
        for i in 0..self.markets.len() {
            if let Some(px) = self.markets[i].price() {
                self.update_target(i, px, now);
            }
        }
        self.started = true;
        Ok(())
    }

    /// Run the executor for every market; send at most one action per market.
    pub async fn tick(&mut self, now: u64) {
        self.venue.on_time(now);
        self.charge_funding(now);
        if !self.started {
            return;
        }
        if self.risk.killed().is_some() && self.kill_policy == KillPolicy::CancelOnly {
            self.cancel_all_working("kill switch (cancel only)", now).await;
            return;
        }
        // Each market's actions await the exchange: a slow request for one must not make the
        // next market's quote look fresher than it is. Advance `now` by the time spent. Nor may
        // slow requests hold the run loop (heartbeats, fills, shutdown) for long: past the
        // budget, stop and leave the remaining markets to go first next tick.
        let started = std::time::Instant::now();
        let elapsed = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX / 2);
        let tick_start = now;
        let n = self.markets.len();
        for k in 0..n {
            let i = (self.tick_cursor + k) % n;
            let spent = elapsed();
            if k > 0 && spent >= self.timing.tick_budget_ms {
                self.tick_cursor = i;
                return;
            }
            let now = tick_start + spent;
            let m = &self.markets[i];
            if m.blocked_until > now {
                continue;
            }
            let pos = self.oms.effective_position(m.coin());
            let working = self.oms.working_orders(m.coin());
            let action = self.exec.plan(&m.asset, pos, &working, m.quote, now);
            match action {
                // Our position may be stale (a fill the exchange reports but we have not seen):
                // placing now could repeat an order that already filled. Wait for it to settle.
                Some(ExecAction::Place { .. }) if self.oms.position_unsettled(m.coin()) => {}
                Some(ExecAction::Place { intent, reason }) => self.place(i, intent, reason, now).await,
                Some(ExecAction::Cancel { cloid, coin, asset, reason }) => {
                    self.cancel(cloid, asset, &coin, reason, now).await;
                }
                None => {}
            }
        }
    }

    /// Cancel every working order of ours that is not already being cancelled. Never places.
    async fn cancel_all_working(&mut self, reason: &str, now: u64) {
        let open: Vec<(Cloid, u32, String)> = self
            .markets
            .iter()
            .flat_map(|m| self.oms.working_orders(m.coin()))
            .filter(|o| o.status != OrderStatus::PendingCancel)
            .map(|o| (o.cloid, o.intent.asset, o.intent.coin.clone()))
            .collect();
        // Like `tick`, stay within the budget; the next tick sends the rest.
        let started = std::time::Instant::now();
        for (k, (cloid, asset, coin)) in open.into_iter().enumerate() {
            if k > 0 && started.elapsed().as_millis() >= u128::from(self.timing.tick_budget_ms) {
                return;
            }
            self.cancel(cloid, asset, &coin, reason, now).await;
        }
    }

    /// Paper mode: charge funding at each hour boundary, as the exchange does.
    fn charge_funding(&mut self, now: u64) {
        let hour = now / 3_600_000;
        if self.funding_hour.is_some_and(|h| h < hour) {
            for m in &self.markets {
                if let (Some(rate), Some(mark)) = (m.funding, m.mark) {
                    self.venue.on_funding(m.coin(), rate, mark);
                }
            }
        }
        self.funding_hour = Some(hour);
    }

    /// Worst-case exposure in every coin of the account other than market `i`'s, USD: the gross
    /// limit is account-wide, so positions the engine does not trade (manual trades, markets
    /// removed from the config) and open orders it does not manage count too. Configured markets
    /// are valued at the live price, others at the exchange mark from the latest snapshot, or
    /// else at the highest limit price of their open orders. `Err(coin)` if one cannot be valued.
    fn gross_other(&self, i: usize) -> Result<Decimal, String> {
        let own = self.markets[i].coin();
        let mut total = Decimal::ZERO;
        for coin in self.oms.exposed_coins() {
            let qty = self.oms.worst_case_exposure(&coin);
            if coin == own || qty.is_zero() {
                continue;
            }
            let px = self
                .markets
                .iter()
                .find(|m| m.coin() == coin)
                .and_then(Market::price)
                .or_else(|| self.account_marks.get(&coin).copied())
                .or_else(|| Some(self.oms.external_orders(&coin).max_px).filter(|p| *p > Decimal::ZERO));
            match px {
                Some(px) => total += qty * px,
                None => return Err(coin),
            }
        }
        Ok(total)
    }

    async fn place(&mut self, i: usize, intent: OrderIntent, reason: &str, now: u64) {
        let m = &self.markets[i];
        let coin = m.coin().to_owned();
        let (buys, sells) = self.oms.working_by_side(&coin);
        // Unmanaged orders in this coin may fill too: count them like ours.
        let ext = self.oms.external_orders(&coin);
        let check = OrderCheck {
            quote: m.quote,
            position: self.oms.effective_position(&coin),
            working: if intent.side.is_buy() { buys + ext.buy } else { -(sells + ext.sell) },
            gross_other: self.gross_other(i),
            funding_rate: m.funding,
            now,
        };
        if let Err(r) = self.risk.check_order(&intent, &check) {
            warn!(%coin, reject = %r, "risk rejected order");
            if !matches!(r, RiskReject::Killed(_)) {
                let kind = format!("{r:?}");
                let kind = kind.split(|c: char| !c.is_alphanumeric()).next().unwrap_or_default();
                self.alerts.send(
                    now,
                    Level::Warn,
                    &format!("reject:{coin}:{kind}"),
                    &format!(
                        "{coin}: risk check rejected an order ({r}); retrying after {} s",
                        self.timing.reject_backoff_ms / 1000
                    ),
                );
            }
            self.audit.log(now, "risk_reject", json!({"coin": coin, "intent": intent, "reject": r}));
            self.markets[i].blocked_until = now + self.timing.reject_backoff_ms;
            return;
        }
        let order = self.oms.create(intent.clone(), now);
        self.audit.log(now, "place", json!({"cloid": order.cloid, "intent": intent, "reason": reason}));
        match self.venue.place(&[(order.cloid, intent.clone())]).await {
            Ok(statuses) => {
                let st = statuses.into_iter().next().unwrap_or(ActionStatus::Unknown(serde_json::Value::Null));
                if let ActionStatus::Error(e) = &st {
                    info!(%coin, error = %e, "order rejected by exchange");
                    // Post-only orders that would cross are rejected routinely as prices move.
                    if !e.to_lowercase().contains("post only") {
                        self.alerts.send(
                            now,
                            Level::Warn,
                            &format!("exchange_reject:{coin}"),
                            &format!("{coin}: order rejected by the exchange: {e}"),
                        );
                    }
                } else {
                    info!(%coin, side = ?intent.side, px = %intent.px, sz = %intent.sz, tif = ?intent.tif, reason, "order placed");
                }
                self.audit.log(now, "place_result", json!({"cloid": order.cloid, "status": format!("{st:?}")}));
                self.oms.on_place_result(order.cloid, &st, now);
            }
            Err(e) => {
                warn!(%coin, error = %e, "place request failed; outcome unknown until reconcile");
                self.alerts.send(
                    now,
                    Level::Warn,
                    &format!("place_error:{coin}"),
                    &format!("{coin}: order request failed ({e}); its outcome is checked at the next reconcile"),
                );
                self.audit.log(now, "place_error", json!({"cloid": order.cloid, "error": e.to_string()}));
                self.oms.on_place_unknown(order.cloid, &e.to_string(), now);
            }
        }
    }

    async fn cancel(&mut self, cloid: Cloid, asset: u32, coin: &str, reason: &str, now: u64) {
        self.oms.mark_cancel_requested(cloid, now);
        self.audit.log(now, "cancel", json!({"cloid": cloid, "coin": coin, "reason": reason}));
        match self.venue.cancel(&[(asset, cloid)]).await {
            Ok(statuses) => {
                if let Some(st) = statuses.first() {
                    self.audit.log(now, "cancel_result", json!({"cloid": cloid, "status": format!("{st:?}")}));
                    self.oms.on_cancel_result(cloid, st, now);
                }
            }
            Err(e) => {
                warn!(coin, error = %e, "cancel request failed");
                self.alerts.send(
                    now,
                    Level::Warn,
                    &format!("cancel_error:{coin}"),
                    &format!("{coin}: cancel request failed: {e}"),
                );
                self.audit.log(now, "cancel_error", json!({"cloid": cloid, "error": e.to_string()}));
            }
        }
    }

    /// Compare with the exchange, repair local state, cancel our orphans, count transfers, and
    /// feed equity to the kill switch.
    pub async fn reconcile(&mut self, now: u64) {
        let snap = match self.venue.snapshot().await {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "snapshot failed; skipping reconcile");
                self.account_read_failed(&format!("account snapshot failed: {e}"), now);
                return;
            }
        };
        let report = self.oms.reconcile(&snap, now, self.timing.reconcile_grace_ms);
        self.account_marks.extend(snap.marks.clone());
        let orphans = self.own_cancels(&report.orphan_orders);
        if !orphans.is_empty() {
            if let Err(e) = self.venue.cancel(&orphans).await {
                warn!(error = %e, "cancelling orphan orders failed");
            }
        }
        if !report.is_clean() {
            warn!(?report, "reconcile found differences");
            self.audit.log(now, "reconcile", json!(report));
            // First sightings of a position difference are usually fills in flight: alert only
            // once they are resolved by adoption.
            let mut notes = Vec::new();
            for (coin, ours, theirs) in &report.adopted_positions {
                notes.push(format!("{coin} position taken from the exchange: {theirs} (we had {ours})"));
            }
            if !report.orphan_orders.is_empty() {
                notes.push(format!("{} order(s) of ours we did not know about, cancelled", report.orphan_orders.len()));
            }
            if !report.missing_orders.is_empty() {
                notes.push(format!("{} order(s) we thought open were gone", report.missing_orders.len()));
            }
            if !notes.is_empty() {
                self.alerts.send(now, Level::Warn, "reconcile", &format!("Reconcile: {}", notes.join("; ")));
            }
        }
        self.equity = Some(snap.equity);
        // Equity is judged only together with the transfers it may include.
        let through = snapshot_through(&snap);
        if let Err(e) = self.count_transfers(through, now).await {
            warn!(error = %e, "reading the transfer ledger failed; loss limits not checked this round");
            self.account_read_failed(&format!("transfer ledger read failed: {e}"), now);
            return;
        }
        if self.account_failures >= ACCOUNT_FAILURES_ALERT {
            info!("account reads work again");
            self.alerts.send(
                now,
                Level::Info,
                "account_ok",
                "Account reads work again; loss limits are checked again.",
            );
        }
        self.account_failures = 0;
        if let Some(reason) = self.risk.on_account(snap.equity, now) {
            self.on_kill(&reason, now);
        }
    }

    /// Feed transfers up to exchange time `through` to the kill switch, each once.
    async fn count_transfers(&mut self, through: u64, now: u64) -> hl_client::Result<()> {
        if through < self.ledger_through {
            return Ok(());
        }
        let transfers = self.venue.transfers(self.ledger_through, through).await?;
        let mut seen_at_end = Vec::new();
        for t in transfers {
            if t.time > through {
                continue; // counted with the snapshot that includes it
            }
            if t.time == through {
                seen_at_end.push(t.id.clone());
            }
            if !self.ledger_seen.contains(&t.id) {
                self.on_transfer(t, now);
            }
        }
        if through > self.ledger_through {
            self.ledger_seen.clear();
        }
        self.ledger_seen.extend(seen_at_end);
        self.ledger_seen.sort();
        self.ledger_seen.dedup();
        self.ledger_through = through;
        Ok(())
    }

    fn on_transfer(&mut self, t: Transfer, now: u64) {
        self.audit.log(now, "transfer", json!(t));
        match t.amount {
            Some(a) if a.is_zero() => {}
            Some(a) => {
                self.risk.on_transfer(a);
                info!(kind = %t.kind, amount = %a, "transfer; not counted as profit or loss");
                self.alerts.send(
                    now,
                    Level::Info,
                    &format!("transfer:{}", t.id),
                    &format!(
                        "{} {} USD seen. The loss limits do not count it as profit or loss (net moved since start: {} USD).",
                        t.kind,
                        signed(a),
                        signed(self.risk.transfers())
                    ),
                );
            }
            None => {
                warn!(kind = %t.kind, "ledger entry of an unknown kind; any money it moved counts as profit or loss");
                self.alerts.send(
                    now,
                    Level::Warn,
                    &format!("ledger:{}", t.kind),
                    &format!(
                        "Ledger entry of a kind the engine cannot value ({}). If it moved money, the loss limits count that as profit or loss.",
                        t.kind
                    ),
                );
            }
        }
    }

    fn account_read_failed(&mut self, error: &str, now: u64) {
        self.account_failures += 1;
        if self.account_failures == ACCOUNT_FAILURES_ALERT {
            self.alerts.send(
                now,
                Level::Warn,
                "account",
                &format!(
                    "Cannot read the account ({ACCOUNT_FAILURES_ALERT} reconciles in a row): {error}. \
                     Positions are not reconciled and the loss limits are not checked until it works."
                ),
            );
        }
    }

    /// Trip the kill switch from outside (kill file, operator).
    pub fn kill(&mut self, reason: &str, now: u64) {
        if self.risk.kill(reason, now) {
            self.on_kill(reason, now);
        }
    }

    fn on_kill(&mut self, reason: &str, now: u64) {
        error!(reason, policy = ?self.kill_policy, "KILL SWITCH: no new risk until restart");
        let action = match self.kill_policy {
            KillPolicy::Flatten => "Closing all positions with reduce-only orders",
            KillPolicy::CancelOnly => "Cancelling orders; positions are left as they are",
        };
        self.alerts.send(
            now,
            Level::Critical,
            "kill",
            &format!("KILL SWITCH: {reason}. {action}. No new positions until restarted by hand."),
        );
        self.audit.log(now, "kill", json!({"reason": reason, "policy": format!("{:?}", self.kill_policy)}));
        // Flatten: drive every target to zero with reduce-only orders (the only ones risk now
        // allows). Cancel only: `tick` cancels working orders and places nothing at all, so a
        // fill racing the cancel is kept rather than traded back.
        if self.kill_policy == KillPolicy::Flatten {
            for m in &self.markets {
                self.exec.set_target(m.coin(), Decimal::ZERO, now);
            }
        }
    }

    pub fn check_kill_file(&mut self, path: &Path, now: u64) {
        if self.risk.killed().is_none() && path.exists() {
            self.kill(&format!("kill file {} present", path.display()), now);
        }
    }

    /// Push the dead-man switch forward: if we stop doing this, the exchange cancels our orders.
    pub async fn heartbeat(&mut self, now: u64) {
        match self.venue.schedule_cancel(Some(now + self.timing.dead_man_secs * 1000)).await {
            Ok(()) => {
                if !self.dead_man_ok {
                    info!("dead-man switch working again");
                    self.alerts.send(
                        now,
                        Level::Info,
                        "dead_man_ok",
                        "Dead-man switch (scheduleCancel) working again.",
                    );
                }
                self.dead_man_ok = true;
            }
            Err(e) => {
                if self.dead_man_ok {
                    warn!(error = %e, "dead-man switch (scheduleCancel) failed; orders will NOT auto-cancel if the engine dies");
                    self.audit.log(now, "dead_man_error", json!({"error": e.to_string()}));
                    self.alerts.send(
                        now,
                        Level::Warn,
                        "dead_man",
                        &format!(
                            "Dead-man switch (scheduleCancel) failed: {e}. If the engine dies now, its orders stay on the book."
                        ),
                    );
                }
                self.dead_man_ok = false;
            }
        }
    }

    /// Markets about to trade whose quote is missing or older than `max_age_ms`: the caller
    /// refreshes these over REST (the `bbo` stream only pushes on change).
    pub fn stale_quotes(&self, now: u64, max_age_ms: u64) -> Vec<String> {
        self.markets
            .iter()
            .filter(|m| {
                let busy = self.exec.target(m.coin()).is_some_and(|t| t != self.oms.effective_position(m.coin()))
                    || !self.oms.working_orders(m.coin()).is_empty();
                busy && m.quote.is_none_or(|q| q.age_ms(now) > max_age_ms)
            })
            .map(|m| m.coin().to_owned())
            .collect()
    }

    /// Cancel our working orders and clear the dead-man switch. Positions are left as they are.
    pub async fn shutdown(&mut self, now: u64) {
        let working: Vec<(Cloid, u32, String)> = self
            .markets
            .iter()
            .flat_map(|m| {
                self.oms.working_orders(m.coin()).into_iter().map(|o| (o.cloid, o.intent.asset, o.intent.coin.clone()))
            })
            .collect();
        for (cloid, asset, coin) in working {
            self.cancel(cloid, asset, &coin, "shutdown", now).await;
        }
        // Disarm the dead-man switch only once the exchange confirms none of our orders rest.
        // Otherwise leave it armed: the exchange then cancels them (and any other open orders on
        // the account) at the deadline, instead of leaving them on the book unattended.
        match self.venue.snapshot().await {
            Ok(snap) => {
                let ours = snap.open_orders.iter().filter(|o| o.cloid.is_some_and(|c| self.oms.is_ours(&c))).count();
                if ours == 0 {
                    if let Err(e) = self.venue.schedule_cancel(None).await {
                        warn!(error = %e, "clearing dead-man switch failed");
                    }
                } else {
                    error!(
                        orders = ours,
                        "our orders are still open after shutdown cancels; leaving the dead-man switch armed so the exchange cancels them"
                    );
                    self.audit.log(now, "shutdown_orders_left", json!({"orders": ours}));
                    self.alerts.send(
                        now,
                        Level::Critical,
                        "shutdown_orders",
                        &format!(
                            "{ours} order(s) still open after the shutdown cancels. The dead-man switch stays armed and cancels them within {} s.",
                            self.timing.dead_man_secs
                        ),
                    );
                }
            }
            Err(e) => {
                error!(error = %e, "cannot confirm orders are gone; leaving the dead-man switch armed");
                self.alerts.send(
                    now,
                    Level::Critical,
                    "shutdown_orders",
                    &format!(
                        "Cannot confirm our orders are gone ({e}). The dead-man switch stays armed and cancels all orders within {} s.",
                        self.timing.dead_man_secs
                    ),
                );
            }
        }
        let status = self.status(now);
        info!(%status, "engine stopped (positions are kept)");
        let positions: Vec<String> =
            self.markets.iter().map(|m| format!("{} {}", m.coin(), self.oms.effective_position(m.coin()))).collect();
        let equity = self.equity.map_or("unknown".into(), |e| e.round_dp(2).to_string());
        self.alerts.send(
            now,
            Level::Info,
            "stop",
            &format!("Engine stopped; positions are kept: {}. Equity {equity} USD.", positions.join(", ")),
        );
        self.audit.log(now, "stop", status);
    }

    pub fn status(&self, _now: u64) -> serde_json::Value {
        let markets: Vec<_> = self
            .markets
            .iter()
            .map(|m| {
                json!({
                    "coin": m.coin(),
                    "exposure": m.exposure,
                    "waiting_for_signal": m.waiting_for_signal.is_some(),
                    "target": self.exec.target(m.coin()),
                    "position": self.oms.effective_position(m.coin()),
                    "working": self.oms.working_qty(m.coin()),
                    "mid": m.quote.map(|q| q.mid()),
                    "funding": m.funding,
                })
            })
            .collect();
        json!({
            "equity": self.equity,
            "killed": self.risk.killed(),
            "markets": markets,
            "sim": self.venue.sim_stats(),
        })
    }
}
