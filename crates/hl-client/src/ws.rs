//! WebSocket client with automatic reconnect and resubscribe.
//!
//! Consumers get a stream of [`WsEvent`]s. After every [`WsEvent::Connected`] that follows a
//! disconnect, local state built from deltas (order books, open orders) must be rebuilt from a
//! REST snapshot: messages sent while disconnected are lost.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, client_async_tls_with_config, connect_async};

use crate::error::{Error, Result};
use crate::network::Network;
use crate::nonce::now_ms;
use crate::proxy::HttpProxy;
pub use crate::types::ws::*;

#[derive(Debug, Clone, PartialEq)]
pub enum WsEvent {
    /// (Re)connected and all current subscriptions were re-sent.
    Connected,
    Disconnected {
        reason: String,
    },
    /// `recv_ms` is when the frame came off the socket, stamped before the event is queued: a
    /// consumer that falls behind still sees how old the data really is.
    Message {
        msg: WsMessage,
        recv_ms: u64,
    },
}

#[derive(Debug, Clone)]
pub struct WsConfig {
    pub url: String,
    /// The server drops connections that send nothing for 60 s.
    pub ping_interval: Duration,
    /// Reconnect if nothing at all was received for this long.
    pub idle_timeout: Duration,
    /// Give up on a connection attempt (proxy tunnel, TLS, WebSocket handshake) after this
    /// long and try again: a peer that accepts the connection and then never answers must not
    /// hang the client.
    pub connect_timeout: Duration,
    pub min_backoff: Duration,
    pub max_backoff: Duration,
    /// Capacity of the event channel. When the consumer falls behind, reading from the
    /// socket pauses (back-pressure) rather than dropping messages.
    pub event_buffer: usize,
    /// HTTP CONNECT proxy. [`WsConfig::with_url`] fills it from `HTTPS_PROXY` / `NO_PROXY`.
    pub proxy: Option<HttpProxy>,
}

impl WsConfig {
    pub fn new(network: Network) -> Self {
        Self::with_url(network.ws_url())
    }

    pub fn with_url(url: &str) -> Self {
        let proxy = url
            .into_client_request()
            .ok()
            .and_then(|r| r.uri().host().map(str::to_owned))
            .and_then(|host| HttpProxy::from_env(&host));
        Self {
            url: url.to_owned(),
            ping_interval: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(75),
            connect_timeout: Duration::from_secs(15),
            min_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(30),
            event_buffer: 10_000,
            proxy,
        }
    }
}

enum Command {
    Subscribe(Subscription),
    Unsubscribe(Subscription),
    Shutdown,
}

/// Handle to a background connection task. Cloneable; the task stops when every handle is
/// dropped, on [`WsClient::shutdown`], or when the event receiver is dropped.
#[derive(Debug, Clone)]
pub struct WsClient {
    cmd_tx: mpsc::UnboundedSender<Command>,
}

impl WsClient {
    /// Spawn the connection task on the current Tokio runtime.
    pub fn connect(network: Network) -> (Self, mpsc::Receiver<WsEvent>) {
        Self::connect_with(WsConfig::new(network))
    }

    pub fn connect_with(config: WsConfig) -> (Self, mpsc::Receiver<WsEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::channel(config.event_buffer);
        tokio::spawn(run(config, cmd_rx, ev_tx));
        (Self { cmd_tx }, ev_rx)
    }

    /// Subscribe now (or on the next connect). Duplicate subscriptions are ignored.
    pub fn subscribe(&self, sub: Subscription) -> Result<()> {
        self.send(Command::Subscribe(sub))
    }

    pub fn unsubscribe(&self, sub: Subscription) -> Result<()> {
        self.send(Command::Unsubscribe(sub))
    }

    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(Command::Shutdown);
    }

    fn send(&self, cmd: Command) -> Result<()> {
        self.cmd_tx.send(cmd).map_err(|_| Error::Ws("connection task has stopped".into()))
    }
}

enum Exit {
    /// Stop the task for good.
    Stop,
    /// Reconnect after a backoff.
    Reconnect(String),
}

async fn run(cfg: WsConfig, mut cmd_rx: mpsc::UnboundedReceiver<Command>, ev_tx: mpsc::Sender<WsEvent>) {
    let mut subs: Vec<Subscription> = Vec::new();
    let mut backoff = cfg.min_backoff;

    loop {
        let started = Instant::now();
        let reason = match session(&cfg, &mut subs, &mut cmd_rx, &ev_tx).await {
            Exit::Stop => return,
            Exit::Reconnect(reason) => reason,
        };
        tracing::warn!(url = %cfg.url, %reason, "websocket disconnected");
        if ev_tx.send(WsEvent::Disconnected { reason }).await.is_err() {
            return;
        }
        // A connection that stayed up for a while resets the backoff; a flapping one does not.
        if started.elapsed() > Duration::from_secs(30) {
            backoff = cfg.min_backoff;
        }

        // Keep accepting commands while waiting to reconnect.
        let wake = tokio::time::sleep(backoff);
        tokio::pin!(wake);
        loop {
            tokio::select! {
                _ = &mut wake => break,
                cmd = cmd_rx.recv() => match cmd {
                    Some(Command::Subscribe(s)) => { if !subs.contains(&s) { subs.push(s); } }
                    Some(Command::Unsubscribe(s)) => subs.retain(|x| x != &s),
                    Some(Command::Shutdown) | None => return,
                },
            }
        }
        backoff = (backoff * 2).min(cfg.max_backoff);
    }
}

async fn session(
    cfg: &WsConfig,
    subs: &mut Vec<Subscription>,
    cmd_rx: &mut mpsc::UnboundedReceiver<Command>,
    ev_tx: &mpsc::Sender<WsEvent>,
) -> Exit {
    // Keep taking commands while connecting, so a shutdown does not wait for the attempt.
    let connecting = tokio::time::timeout(cfg.connect_timeout, open(cfg));
    tokio::pin!(connecting);
    let stream = loop {
        tokio::select! {
            r = &mut connecting => match r {
                Ok(Ok(stream)) => break stream,
                Ok(Err(e)) => return Exit::Reconnect(format!("connect failed: {e}")),
                Err(_) => return Exit::Reconnect(format!("connect timed out after {:?}", cfg.connect_timeout)),
            },
            cmd = cmd_rx.recv() => match cmd {
                Some(Command::Subscribe(s)) => { if !subs.contains(&s) { subs.push(s); } }
                Some(Command::Unsubscribe(s)) => subs.retain(|x| x != &s),
                Some(Command::Shutdown) | None => return Exit::Stop,
            },
        }
    };
    let (mut write, mut read) = stream.split();

    for s in subs.iter() {
        if let Err(e) = write.send(sub_msg("subscribe", s)).await {
            return Exit::Reconnect(format!("resubscribe failed: {e}"));
        }
    }
    tracing::info!(url = %cfg.url, subscriptions = subs.len(), "websocket connected");
    if ev_tx.send(WsEvent::Connected).await.is_err() {
        return Exit::Stop;
    }

    let mut ping = tokio::time::interval_at(Instant::now() + cfg.ping_interval, cfg.ping_interval);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_rx = Instant::now();

    loop {
        tokio::select! {
            msg = read.next() => {
                last_rx = Instant::now();
                match msg {
                    Some(Ok(Message::Text(text))) => match WsMessage::parse(text.as_str()) {
                        Ok(msg) => {
                            if ev_tx.send(WsEvent::Message { msg, recv_ms: now_ms() }).await.is_err() {
                                return Exit::Stop;
                            }
                        }
                        Err(e) => tracing::warn!(error = %e, "unparseable ws frame"),
                    },
                    Some(Ok(Message::Ping(p))) => {
                        if let Err(e) = write.send(Message::Pong(p)).await {
                            return Exit::Reconnect(format!("pong failed: {e}"));
                        }
                    }
                    Some(Ok(Message::Close(frame))) => return Exit::Reconnect(format!("closed by server: {frame:?}")),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => return Exit::Reconnect(format!("read error: {e}")),
                    None => return Exit::Reconnect("stream ended".into()),
                }
            }
            cmd = cmd_rx.recv() => {
                let res = match cmd {
                    Some(Command::Subscribe(s)) => {
                        if subs.contains(&s) {
                            Ok(())
                        } else {
                            let r = write.send(sub_msg("subscribe", &s)).await;
                            subs.push(s);
                            r
                        }
                    }
                    Some(Command::Unsubscribe(s)) => {
                        subs.retain(|x| x != &s);
                        write.send(sub_msg("unsubscribe", &s)).await
                    }
                    Some(Command::Shutdown) | None => {
                        let _ = write.close().await;
                        return Exit::Stop;
                    }
                };
                if let Err(e) = res {
                    return Exit::Reconnect(format!("send failed: {e}"));
                }
            }
            _ = ping.tick() => {
                if last_rx.elapsed() > cfg.idle_timeout {
                    return Exit::Reconnect(format!("no data for {:?}", cfg.idle_timeout));
                }
                if let Err(e) = write.send(Message::text(json!({"method": "ping"}).to_string())).await {
                    return Exit::Reconnect(format!("ping failed: {e}"));
                }
            }
        }
    }
}

async fn open(cfg: &WsConfig) -> std::result::Result<WebSocketStream<MaybeTlsStream<TcpStream>>, String> {
    let Some(proxy) = &cfg.proxy else {
        return connect_async(cfg.url.as_str()).await.map(|(s, _)| s).map_err(|e| e.to_string());
    };
    let request = cfg.url.as_str().into_client_request().map_err(|e| e.to_string())?;
    let uri = request.uri();
    let host = uri.host().ok_or("websocket url has no host")?;
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("wss") { 443 } else { 80 });
    let tunnel = proxy.connect(&format!("{host}:{port}")).await.map_err(|e| e.to_string())?;
    client_async_tls_with_config(request, tunnel, None, None).await.map(|(s, _)| s).map_err(|e| e.to_string())
}

fn sub_msg(method: &str, sub: &Subscription) -> Message {
    Message::text(json!({"method": method, "subscription": sub}).to_string())
}
