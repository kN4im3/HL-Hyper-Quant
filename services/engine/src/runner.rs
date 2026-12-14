//! The live loop: market data over WebSocket, bars over REST, timers and shutdown.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use hl_client::nonce::now_ms;
use hl_client::types::ws::{Subscription, WsMessage};
use hl_client::{Address, ExchangeClient, InfoClient, Network, PrivateKeySigner, Universe, WsClient, WsEvent};
use hl_oms::Quote;
use hl_oms::exchange::{ExchangeEvent, HlExchange, events_from_ws};
use hl_oms::sim::{SimConfig, SimExchange};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{MissedTickBehavior, interval};
use tracing::{info, warn};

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

pub async fn run(cfg: Config, opts: RunOptions) -> Result<()> {
    let network = cfg.network()?;
    if cfg.mode == Mode::Live && network.is_mainnet() && !opts.confirm_mainnet {
        bail!("refusing to trade live on mainnet without --confirm-mainnet");
    }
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
            let engine = Engine::new(&cfg, sim, markets, audit, now);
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
            let engine = Engine::new(&cfg, hl, markets, audit, now);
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

async fn refresh_quote<V: Venue>(info: &InfoClient, engine: &mut Engine<V>, coin: &str) {
    match info.l2_book(coin).await {
        Ok(book) => {
            if let (Some(b), Some(a)) = (book.best_bid(), book.best_ask()) {
                engine.on_quote(coin, Quote { bid: b.px, ask: a.px, recv_ms: now_ms() }, book.time);
            }
        }
        Err(e) => warn!(coin, error = %e, "REST book refresh failed"),
    }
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

    // Warm up the strategies with history, so the first live bar already has full channels.
    let mut next_poll = Vec::with_capacity(engine.markets.len());
    for i in 0..engine.markets.len() {
        let (coin, iv, interval, need) = {
            let m = &engine.markets[i];
            (m.coin().to_owned(), m.interval_ms, m.cfg.interval.clone(), m.strategy.warmup_bars() as u64 + 5)
        };
        let now = now_ms();
        let bars = fetch_bars(&info, &coin, &interval, now.saturating_sub(need * iv), now).await?;
        let closed: Vec<_> = bars.iter().filter(|b| b.is_closed(now)).collect();
        for b in &closed {
            engine.on_bar(&coin, b, now);
        }
        let m = &engine.markets[i];
        info!(%coin, %interval, bars = closed.len(), exposure = %m.exposure, last_close = ?closed.last().map(|b| b.close), "warmup done");
        next_poll.push(next_boundary(now, iv, t.bar_delay_ms));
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

    loop {
        tokio::select! {
            _ = &mut shutdown => { info!("shutdown requested"); break; }
            _ = &mut stop_at => { info!("run duration reached"); break; }
            ev = ws_rx.recv() => {
                let Some(ev) = ev else { warn!("websocket task ended"); break };
                match ev {
                    WsEvent::Message(msg) => on_ws_message(&mut engine, &msg, started_at),
                    WsEvent::Connected => info!("websocket connected"),
                    WsEvent::Disconnected { reason } => warn!(%reason, "websocket disconnected; reconnecting"),
                }
            }
            ev = recv_opt(&mut sim_rx) => {
                if let Some(ev) = ev { engine.on_event(ev, now_ms()); }
            }
            _ = tick.tick() => {
                let now = now_ms();
                engine.check_kill_file(&kill_file, now);
                for (i, due) in next_poll.iter_mut().enumerate() {
                    if now < *due { continue; }
                    let (coin, iv, interval, last) = {
                        let m = &engine.markets[i];
                        (m.coin().to_owned(), m.interval_ms, m.cfg.interval.clone(), m.last_bar_open)
                    };
                    let from = last.map_or(now.saturating_sub(3 * iv), |l| l + iv);
                    match fetch_bars(&info, &coin, &interval, from, now).await {
                        Ok(bars) => {
                            let mut fresh = false;
                            for b in bars.iter().filter(|b| b.is_closed(now)) {
                                fresh |= engine.on_bar(&coin, b, now);
                            }
                            *due = if fresh { next_boundary(now, iv, t.bar_delay_ms) } else { now + 5_000 };
                        }
                        Err(e) => {
                            warn!(%coin, error = %e, "bar fetch failed; retrying");
                            *due = now + 10_000;
                        }
                    }
                }
                for coin in engine.stale_quotes(now, cfg.risk.max_quote_age_ms / 2) {
                    refresh_quote(&info, &mut engine, &coin).await;
                }
                engine.tick(now_ms()).await;
            }
            _ = reconcile.tick() => engine.reconcile(now_ms()).await,
            _ = heartbeat.tick() => engine.heartbeat(now_ms()).await,
            _ = status.tick() => info!(status = %engine.status(now_ms()), "status"),
        }
    }
    engine.shutdown(now_ms()).await;
    ws.shutdown();
    Ok(())
}

fn on_ws_message<V: Venue>(engine: &mut Engine<V>, msg: &WsMessage, started_at: u64) {
    match msg {
        WsMessage::Bbo(b) => {
            if let [Some(bid), Some(ask)] = &b.bbo {
                engine.on_quote(&b.coin, Quote { bid: bid.px, ask: ask.px, recv_ms: now_ms() }, b.time);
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
