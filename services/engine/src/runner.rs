//! The live loop: market data over WebSocket, bars over REST, timers and shutdown.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use hl_client::nonce::now_ms;
use hl_client::types::ws::{Subscription, WsMessage};
use hl_client::{Address, ExchangeClient, InfoClient, Network, PrivateKeySigner, Universe, WsClient, WsEvent};
use hl_oms::Quote;
use hl_oms::exchange::{ExchangeEvent, HlExchange, events_from_ws};
use hl_oms::sim::{SimConfig, SimExchange};
use hl_strategy::Bar;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::time::{MissedTickBehavior, interval};
use tracing::{info, warn};

use crate::alert::{self, Alerts, Level};
use crate::audit::Audit;
use crate::config::{Config, Mode};
use crate::data::fetch_bars;
use crate::engine::{Engine, Venue};

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Required to place real orders on mainnet.
    pub confirm_mainnet: bool,
    /// Stop by itself after this long (paper smoke tests).
    pub duration: Option<Duration>,
}

/// The market data WebSocket being down this long is alerted.
const WS_DOWN_ALERT_MS: u64 = 60_000;

pub async fn run(cfg: Config, opts: RunOptions) -> Result<()> {
    let network = cfg.network()?;
    if cfg.mode == Mode::Live && network.is_mainnet() && !opts.confirm_mainnet {
        bail!("refusing to trade live on mainnet without --confirm-mainnet");
    }
    let mode = format!("{:?}", cfg.mode).to_lowercase();
    let (alerts, sender) = alert::from_config(&cfg.alerts, format!("{} {network} {mode}", cfg.name))?;
    if !alerts.is_enabled() && cfg.mode == Mode::Live {
        warn!("alerts are off: a kill switch or failure is only in the log (set alerts.telegram = true)");
    }
    let result = run_engine(cfg, opts, alerts.clone()).await;
    if let Err(e) = &result {
        alerts.send(now_ms(), Level::Critical, "fatal", &format!("Engine stopped with an error: {e:#}"));
    }
    // Let queued alerts go out (the sender stops once every handle is dropped).
    drop(alerts);
    if let Some(sender) = sender {
        if tokio::time::timeout(Duration::from_secs(20), sender).await.is_err() {
            warn!("gave up waiting for alerts to be delivered");
        }
    }
    result
}

async fn run_engine(cfg: Config, opts: RunOptions, alerts: Alerts) -> Result<()> {
    let network = cfg.network()?;
    let info = InfoClient::new(network)?;
    let dexs = cfg.hip3_dexs();
    let dex_refs: Vec<&str> = dexs.iter().map(String::as_str).collect();
    let universe = Universe::load(&info, &dex_refs, false).await.context("loading markets")?;
    let markets = cfg
        .markets
        .iter()
        .map(|m| {
            let a = universe.get(&m.coin).with_context(|| format!("unknown market {}", m.coin))?;
            if a.is_delisted {
                bail!("{} is delisted", m.coin);
            }
            Ok((m.clone(), a.clone()))
        })
        .collect::<Result<Vec<_>>>()?;
    let audit = Audit::open(&cfg.state_dir.join("audit.jsonl"))?;
    let now = now_ms();
    info!(name = %cfg.name, mode = ?cfg.mode, %network, markets = markets.len(), "starting engine");

    match cfg.mode {
        Mode::Paper => {
            let p = cfg.paper;
            let (sim, rx) = SimExchange::new(SimConfig {
                initial_equity: p.initial_equity,
                maker_fee: p.maker_fee,
                taker_fee: p.taker_fee,
            });
            let mut engine = Engine::new(&cfg, sim, markets, audit, now);
            engine.set_alerts(alerts);
            engine.add_asset_ids(universe.iter().map(|a| (a.coin.clone(), a.asset)));
            run_loop(&cfg, network, info, engine, Some(rx), None, &opts).await
        }
        Mode::Live => {
            let key = std::env::var("HL_SECRET_KEY").context("HL_SECRET_KEY (agent key) is not set")?;
            let signer = PrivateKeySigner::from_hex(&key)?;
            let vault = match std::env::var("HL_VAULT_ADDRESS") {
                Ok(v) if !v.is_empty() => Some(v.parse::<Address>()?),
                _ => None,
            };
            let user = match (vault, std::env::var("HL_ACCOUNT_ADDRESS")) {
                (Some(v), _) => v,
                (None, Ok(a)) if !a.is_empty() => a.parse::<Address>()?,
                _ => signer.address(),
            };
            let exchange = ExchangeClient::new(network, signer, vault)?;
            for (m, a) in &markets {
                if let Some(lev) = m.leverage {
                    exchange
                        .update_leverage(a.asset, !a.only_isolated, lev)
                        .await
                        .with_context(|| format!("setting leverage for {}", a.coin))?;
                    info!(coin = %a.coin, leverage = lev, cross = !a.only_isolated, "leverage set");
                }
            }
            let mut perp_dexs = vec![String::new()];
            perp_dexs.extend(dexs);
            let hl = HlExchange { exchange, info: InfoClient::new(network)?, user, dexs: perp_dexs };
            let mut engine = Engine::new(&cfg, hl, markets, audit, now);
            engine.set_alerts(alerts);
            engine.add_asset_ids(universe.iter().map(|a| (a.coin.clone(), a.asset)));
            run_loop(&cfg, network, info, engine, None, Some(user), &opts).await
        }
    }
}

async fn recv_opt(rx: &mut Option<UnboundedReceiver<ExchangeEvent>>) -> Option<ExchangeEvent> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

fn next_boundary(now: u64, step: u64, delay: u64) -> u64 {
    (now / step + 1) * step + delay
}

/// When to first ask for new bars: once the bar after the last one processed has closed. That
/// can already be past (warmup ran across a bar boundary), so ask at once rather than wait for
/// the next boundary, which would hold the signal back a whole bar.
fn first_poll(last_open: Option<u64>, now: u64, iv: u64, delay: u64) -> u64 {
    last_open.map_or_else(|| next_boundary(now, iv, delay), |l| l + 2 * iv + delay)
}

async fn refresh_quote<V: Venue>(info: &InfoClient, engine: &mut Engine<V>, coin: &str) {
    if let Some((quote, exch_time)) = book_quote(info, coin).await {
        engine.on_quote(coin, quote, exch_time);
    }
}

/// Best bid / ask over REST, with the book's exchange time.
async fn book_quote(info: &InfoClient, coin: &str) -> Option<(Quote, u64)> {
    match info.l2_book(coin).await {
        Ok(book) => match (book.best_bid(), book.best_ask()) {
            (Some(b), Some(a)) => Some((Quote { bid: b.px, ask: a.px, recv_ms: now_ms() }, book.time)),
            _ => None,
        },
        Err(e) => {
            warn!(coin, error = %e, "REST book refresh failed");
            None
        }
    }
}

/// [`book_quote`] as a task: always reports back, so the coin can be refreshed again.
async fn fetch_quote(info: InfoClient, coin: String, tx: mpsc::UnboundedSender<(String, Option<(Quote, u64)>)>) {
    let quote = book_quote(&info, &coin).await;
    let _ = tx.send((coin, quote));
}

#[allow(clippy::too_many_arguments)]
async fn run_loop<V: Venue>(
    cfg: &Config,
    network: Network,
    info: InfoClient,
    mut engine: Engine<V>,
    mut sim_rx: Option<UnboundedReceiver<ExchangeEvent>>,
    user: Option<Address>,
    opts: &RunOptions,
) -> Result<()> {
    let t = cfg.timing;
    let (ws, mut ws_rx) = WsClient::connect(network);
    for m in &cfg.markets {
        ws.subscribe(Subscription::bbo(m.coin.clone()))?;
        ws.subscribe(Subscription::active_asset_ctx(m.coin.clone()))?;
    }
    if let Some(user) = user {
        ws.subscribe(Subscription::OrderUpdates { user })?;
        ws.subscribe(Subscription::UserFills { user })?;
    }
    let started_at = now_ms();

    // Replay history through the strategies, so the first live bar already has full channels and
    // each strategy is back in the direction its last entry or exit left it (see `history_bars`).
    // After that each market's bars are polled by its own task: a slow or retrying candle
    // request must never hold up heartbeats, fills or shutdown in the loop below.
    let (bar_tx, mut bar_rx) = mpsc::channel::<(String, Bar)>(64);
    let mut pollers = Vec::with_capacity(engine.markets.len());
    for i in 0..engine.markets.len() {
        let (coin, iv, interval, need) = {
            let m = &engine.markets[i];
            (
                m.coin().to_owned(),
                m.interval_ms,
                m.cfg.interval.clone(),
                (m.strategy.warmup_bars() as u64 + 5).max(t.history_bars),
            )
        };
        let now = now_ms();
        let bars = fetch_bars(&info, &coin, &interval, now.saturating_sub(need * iv), now).await?;
        let closed: Vec<_> = bars.iter().filter(|b| b.is_closed(now)).collect();
        for b in &closed {
            engine.on_bar(&coin, b, now);
        }
        let m = &engine.markets[i];
        info!(%coin, %interval, bars = closed.len(), exposure = %m.exposure, last_close = ?closed.last().map(|b| b.close), "warmup done");
        pollers.push(tokio::spawn(poll_bars(
            info.clone(),
            coin.clone(),
            interval,
            iv,
            t.bar_delay_ms,
            m.last_bar_open,
            bar_tx.clone(),
        )));
        refresh_quote(&info, &mut engine, &coin).await;
    }

    engine.start(now_ms()).await.context("initial account snapshot")?;
    engine.heartbeat(now_ms()).await;

    let mut tick = interval(Duration::from_millis(t.tick_ms));
    let mut reconcile = interval(Duration::from_secs(t.reconcile_secs));
    let mut heartbeat = interval(Duration::from_secs(t.heartbeat_secs));
    let mut status = interval(Duration::from_secs(t.status_secs));
    for i in [&mut tick, &mut reconcile, &mut heartbeat, &mut status] {
        i.set_missed_tick_behavior(MissedTickBehavior::Delay);
    }
    let kill_file = cfg.state_dir.join("KILL");
    let deadline = opts.duration.map(|d| tokio::time::Instant::now() + d);
    let stop_at = async move {
        match deadline {
            Some(d) => tokio::time::sleep_until(d).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(stop_at);
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    // Since when the market data WebSocket is down, and whether that was alerted.
    let mut ws_down: Option<(u64, String, bool)> = None;
    // REST quote refreshes run as tasks: a slow book request must not hold up heartbeats,
    // fills or shutdown. At most one per coin at a time.
    let (quote_tx, mut quote_rx) = mpsc::unbounded_channel::<(String, Option<(Quote, u64)>)>();
    let mut refreshing: HashSet<String> = HashSet::new();

    loop {
        tokio::select! {
            _ = &mut shutdown => { info!("shutdown requested"); break; }
            _ = &mut stop_at => { info!("run duration reached"); break; }
            ev = ws_rx.recv() => {
                let Some(ev) = ev else { warn!("websocket task ended"); break };
                match ev {
                    WsEvent::Message { msg, recv_ms } => on_ws_message(&mut engine, &msg, recv_ms, started_at),
                    WsEvent::Connected => {
                        info!("websocket connected");
                        if let Some((since, _, true)) = ws_down.take() {
                            let secs = now_ms().saturating_sub(since) / 1000;
                            engine.alerts().send(now_ms(), Level::Info, "ws_up", &format!("Market data WebSocket back after {secs} s."));
                        }
                    }
                    WsEvent::Disconnected { reason } => {
                        warn!(%reason, "websocket disconnected; reconnecting");
                        ws_down.get_or_insert((now_ms(), reason, false));
                    }
                }
            }
            ev = recv_opt(&mut sim_rx) => {
                if let Some(ev) = ev { engine.on_event(ev, now_ms()); }
            }
            Some((coin, fetched)) = quote_rx.recv() => {
                refreshing.remove(&coin);
                if let Some((quote, exch_time)) = fetched {
                    engine.on_quote(&coin, quote, exch_time);
                }
            }
            Some((coin, bar)) = bar_rx.recv() => {
                engine.on_bar(&coin, &bar, now_ms());
            }
            _ = tick.tick() => {
                let now = now_ms();
                if let Some((since, reason, alerted @ false)) = &mut ws_down {
                    if now.saturating_sub(*since) >= WS_DOWN_ALERT_MS {
                        *alerted = true;
                        engine.alerts().send(now, Level::Warn, "ws_down", &format!(
                            "Market data WebSocket down for {} s ({reason}); still reconnecting. No fresh quotes or fills meanwhile.",
                            WS_DOWN_ALERT_MS / 1000
                        ));
                    }
                }
                engine.check_kill_file(&kill_file, now);
                for coin in engine.stale_quotes(now, cfg.risk.max_quote_age_ms / 2) {
                    if refreshing.insert(coin.clone()) {
                        tokio::spawn(fetch_quote(info.clone(), coin, quote_tx.clone()));
                    }
                }
                engine.tick(now_ms()).await;
            }
            _ = reconcile.tick() => engine.reconcile(now_ms()).await,
            _ = heartbeat.tick() => engine.heartbeat(now_ms()).await,
            _ = status.tick() => info!(status = %engine.status(now_ms()), "status"),
        }
    }
    for p in &pollers {
        p.abort();
    }
    engine.shutdown(now_ms()).await;
    ws.shutdown();
    Ok(())
}

/// Fetch each newly closed bar shortly after its interval ends and send it to the loop.
async fn poll_bars(
    info: InfoClient,
    coin: String,
    interval: String,
    iv: u64,
    delay_ms: u64,
    mut last_open: Option<u64>,
    tx: mpsc::Sender<(String, Bar)>,
) {
    let mut due = first_poll(last_open, now_ms(), iv, delay_ms);
    loop {
        let wait = due.saturating_sub(now_ms());
        if wait > 0 {
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
        let now = now_ms();
        let from = last_open.map_or(now.saturating_sub(3 * iv), |l| l + iv);
        match fetch_bars(&info, &coin, &interval, from, now).await {
            Ok(bars) => {
                let mut fresh = false;
                for b in bars.into_iter().filter(|b| b.is_closed(now)) {
                    if last_open.is_some_and(|l| b.open_time <= l) {
                        continue;
                    }
                    last_open = Some(b.open_time);
                    fresh = true;
                    if tx.send((coin.clone(), b)).await.is_err() {
                        return; // engine loop has stopped
                    }
                }
                // Not published yet: try again shortly.
                due = if fresh { next_boundary(now, iv, delay_ms) } else { now + 5_000 };
            }
            Err(e) => {
                warn!(%coin, error = %e, "bar fetch failed; retrying");
                due = now_ms() + 10_000;
            }
        }
    }
}

/// `recv_ms` is when the frame came off the socket. A quote keeps it as its age: if this loop
/// was busy (a slow REST call) while BBO frames queued up, the quote must not look fresher than it
/// is, or a stale price could pass the max quote age check.
fn on_ws_message<V: Venue>(engine: &mut Engine<V>, msg: &WsMessage, recv_ms: u64, started_at: u64) {
    match msg {
        WsMessage::Bbo(b) => {
            if let [Some(bid), Some(ask)] = &b.bbo {
                engine.on_quote(&b.coin, Quote { bid: bid.px, ask: ask.px, recv_ms }, b.time);
            }
        }
        WsMessage::ActiveAssetCtx(c) => engine.on_ctx(&c.coin, c.ctx.funding, c.ctx.mark_px),
        WsMessage::Error(e) => warn!(error = %e, "websocket error message"),
        other => {
            let now = now_ms();
            for ev in events_from_ws(other, started_at) {
                engine.on_event(ev, now);
            }
        }
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use hl_client::{AssetInfo, AssetKind};
    use rust_decimal_macros::dec;

    use super::*;

    const CONFIG: &str = r#"
name = "test"
network = "mainnet"
mode = "paper"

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
"#;

    #[test]
    fn the_first_poll_catches_up_a_bar_that_closed_during_warmup() {
        const H: u64 = 3_600_000;
        let t13 = 1_700_002_800_000 / H * H; // a 13:00 boundary
        // Warmup saw bars up to the one opening at 11:00; it ended at 13:00:01, after the
        // 12:00 bar closed: fetch it now, not at 14:00.
        assert_eq!(first_poll(Some(t13 - 2 * H), t13 + 1_000, H, 3_000), t13 + 3_000);
        // Up to date (last bar 12:00): wait for the 13:00 bar to close.
        assert_eq!(first_poll(Some(t13 - H), t13 + 1_000, H, 3_000), t13 + H + 3_000);
        // No history at all: next boundary.
        assert_eq!(first_poll(None, t13 + 1_000, H, 3_000), t13 + H + 3_000);
    }

    #[test]
    fn a_quote_handled_late_keeps_the_time_it_was_received() {
        let cfg: Config = toml::from_str(CONFIG).unwrap();
        let (sim, _events) = SimExchange::new(SimConfig {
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
        let mut engine = Engine::new(&cfg, sim, vec![(cfg.markets[0].clone(), asset)], Audit::null(), 0);
        let frame = WsMessage::parse(
            r#"{"channel":"bbo","data":{"coin":"BTC","time":1000,"bbo":[
                {"px":"100","sz":"1","n":1},{"px":"101","sz":"1","n":1}]}}"#,
        )
        .unwrap();
        // Received at 5000, but the loop only got to it 20 s later (it was busy).
        on_ws_message(&mut engine, &frame, 5_000, 0);
        let quote = engine.markets[0].quote.unwrap();
        assert_eq!((quote.bid, quote.ask), (dec!(100), dec!(101)));
        assert_eq!(quote.age_ms(25_000), 20_000, "the queue delay counts toward the quote's age");
    }
}
