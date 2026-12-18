//! Wiring: select markets, open WebSocket connections, poll contexts, write to ClickHouse.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Result;
use hl_client::nonce::now_ms;
use hl_client::ws::{Subscription, WsConfig, WsMessage};
use hl_client::{InfoClient, Network, WsClient, WsEvent};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::clickhouse::ClickHouse;
use crate::config::Config;
use crate::rows::{
    ASSET_CTX, AssetCtxRow, BBO, BOOK, BboRow, BookRow, CtxSource, EVENTS, EventRow, TRADES, TradeRow, to_line,
};
use crate::select::{select_coins, subscriptions};
use crate::writer::{TableSender, TableStats, WriterSettings, spawn_writer};

/// Senders for every table.
#[derive(Debug, Clone)]
pub struct Sinks {
    pub trades: TableSender,
    pub book: TableSender,
    pub bbo: TableSender,
    pub ctx: TableSender,
    pub events: TableSender,
}

static EVENT_SEQ: AtomicU64 = AtomicU64::new(0);

impl Sinks {
    pub async fn event(&self, kind: &str, conn: &str, detail: &str) {
        let seq = EVENT_SEQ.fetch_add(1, Ordering::Relaxed);
        self.events.send(to_line(&EventRow { time: now_ms(), seq, kind, conn, detail })).await;
    }
}

pub struct Writers {
    pub sinks: Sinks,
    pub stats: Vec<(&'static str, Arc<TableStats>)>,
    pub handles: Vec<JoinHandle<()>>,
}

pub fn spawn_writers(ch: &ClickHouse, settings: &WriterSettings) -> Writers {
    let mut stats = Vec::new();
    let mut handles = Vec::new();
    let mut make = |table: &'static str| {
        let (tx, st, h) = spawn_writer(ch.clone(), table, settings.clone());
        stats.push((table, st));
        handles.push(h);
        tx
    };
    let sinks =
        Sinks { trades: make(TRADES), book: make(BOOK), bbo: make(BBO), ctx: make(ASSET_CTX), events: make(EVENTS) };
    Writers { sinks, stats, handles }
}

/// Resolve the configured selections to subscriptions (deduplicated, in config order).
pub async fn plan(info: &InfoClient, cfg: &Config) -> Result<Vec<Subscription>> {
    let mut subs: Vec<Subscription> = Vec::new();
    let mut fetched = std::collections::HashMap::new();
    for sel in &cfg.markets {
        if !fetched.contains_key(&sel.dex) {
            fetched.insert(sel.dex.clone(), info.meta_and_asset_ctxs(&sel.dex).await?);
        }
        let (meta, ctxs) = &fetched[&sel.dex];
        let coins = select_coins(sel, meta, ctxs)?;
        tracing::info!(dex = %sel.dex, count = coins.len(), coins = ?coins, "selected markets");
        for coin in coins {
            for s in subscriptions(&coin, &sel.channels) {
                if !subs.contains(&s) {
                    subs.push(s);
                }
            }
        }
    }
    Ok(subs)
}

pub async fn run(cfg: Config, network: Network) -> Result<()> {
    let info = InfoClient::new(network)?;
    let subs = plan(&info, &cfg).await?;

    let ch = ClickHouse::new(&cfg.clickhouse)?;
    ch.migrate().await?;
    tracing::info!(database = ch.database(), "clickhouse schema ready");

    let Writers { sinks, stats, handles: writer_handles } =
        spawn_writers(&ch, &WriterSettings::from_config(&cfg.clickhouse));
    sinks.event("start", "", &format!("network={network} subscriptions={}", subs.len())).await;

    // WebSocket connections.
    let mut clients = Vec::new();
    let mut tasks = Vec::new();
    for (i, chunk) in subs.chunks(cfg.ws.subscriptions_per_connection).enumerate() {
        let (client, events) = WsClient::connect_with(WsConfig::new(network));
        for s in chunk {
            client.subscribe(s.clone())?;
        }
        let conn = format!("ws-{i}");
        tracing::info!(%conn, subscriptions = chunk.len(), "opening websocket");
        tasks.push(tokio::spawn(record_stream(conn, events, sinks.clone(), cfg.ws.book_depth)));
        clients.push(client);
    }

    // Periodic snapshot of every market's context.
    let poller = (cfg.poll.interval_secs > 0).then(|| {
        tokio::spawn(poll_contexts(
            info.clone(),
            cfg.poll_dexs(),
            Duration::from_secs(cfg.poll.interval_secs),
            sinks.clone(),
        ))
    });
    let stats_task = tokio::spawn(log_stats(stats.clone()));

    shutdown_signal().await;
    tracing::info!("shutting down: closing websockets and flushing buffers");

    for c in &clients {
        c.shutdown();
    }
    if let Some(p) = poller {
        p.abort();
    }
    for t in tasks {
        let _ = t.await;
    }
    sinks.event("stop", "", "").await;
    drop(sinks);
    let flush = async {
        for h in writer_handles {
            let _ = h.await;
        }
    };
    if tokio::time::timeout(Duration::from_secs(60), flush).await.is_err() {
        tracing::error!("timed out flushing to clickhouse; some rows may be lost");
    }
    stats_task.abort();
    log_totals(&stats);
    Ok(())
}

pub async fn record_stream(conn: String, mut events: mpsc::Receiver<WsEvent>, sinks: Sinks, depth: usize) {
    while let Some(ev) = events.recv().await {
        match ev {
            WsEvent::Connected => sinks.event("connected", &conn, "").await,
            WsEvent::Disconnected { reason } => sinks.event("disconnected", &conn, &reason).await,
            // Rows carry the time the frame came off the socket, not when this task got to it.
            WsEvent::Message { msg, recv_ms: now } => match msg {
                WsMessage::Trades(trades) => {
                    for t in &trades {
                        sinks.trades.send(to_line(&TradeRow::new(t, now))).await;
                    }
                }
                WsMessage::L2Book(b) => sinks.book.send(to_line(&BookRow::new(&b, depth, now))).await,
                WsMessage::Bbo(b) => sinks.bbo.send(to_line(&BboRow::new(&b, now))).await,
                WsMessage::ActiveAssetCtx(c) => {
                    sinks.ctx.send(to_line(&AssetCtxRow::new(&c.coin, &c.ctx, CtxSource::Ws, now))).await
                }
                WsMessage::Error(e) => {
                    tracing::warn!(%conn, error = %e, "server error");
                    sinks.event("server_error", &conn, &e).await;
                }
                _ => {}
            },
        }
    }
}

async fn poll_contexts(info: InfoClient, dexs: Vec<String>, every: Duration, sinks: Sinks) {
    const MAX_PENALTY: Duration = Duration::from_secs(300);
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Extra wait after rate limiting (HTTP 429), doubled each time, cleared on success.
    let mut penalty = Duration::ZERO;
    loop {
        tick.tick().await;
        if !penalty.is_zero() {
            tokio::time::sleep(penalty).await;
        }
        let mut rate_limited = false;
        for dex in &dexs {
            match info.meta_and_asset_ctxs(dex).await {
                Ok((meta, ctxs)) => {
                    let now = now_ms();
                    for (m, c) in meta.universe.iter().zip(&ctxs).filter(|(m, _)| !m.is_delisted) {
                        sinks.ctx.send(to_line(&AssetCtxRow::new(&m.name, c, CtxSource::Poll, now))).await;
                    }
                }
                Err(e) => {
                    rate_limited |= matches!(e, hl_client::Error::Api { status: 429, .. });
                    tracing::warn!(%dex, error = %e, "context poll failed");
                    sinks.event("poll_error", dex, &e.to_string()).await;
                }
            }
        }
        penalty = if rate_limited { (penalty * 2).max(every).min(MAX_PENALTY) } else { Duration::ZERO };
        if rate_limited {
            tracing::warn!(backoff = ?penalty, "rate limited; slowing context polling");
        }
    }
}

async fn log_stats(stats: Vec<(&'static str, Arc<TableStats>)>) {
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    tick.tick().await;
    loop {
        tick.tick().await;
        log_totals(&stats);
    }
}

fn log_totals(stats: &[(&'static str, Arc<TableStats>)]) {
    for (table, s) in stats {
        tracing::info!(
            table,
            received = s.received.load(Ordering::Relaxed),
            written = s.written.load(Ordering::Relaxed),
            dropped = s.dropped.load(Ordering::Relaxed),
            insert_errors = s.insert_errors.load(Ordering::Relaxed),
            "rows"
        );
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
