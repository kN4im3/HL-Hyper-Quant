//! WebSocket client against a local mock server: subscriptions are re-sent after the
//! server drops the connection, and the consumer sees Connected / Disconnected events.

#![allow(clippy::unwrap_used)]

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use hl_client::ws::{Subscription, WsConfig, WsMessage};
use hl_client::{WsClient, WsEvent};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;

fn book_msg(time: u64) -> String {
    json!({"channel": "l2Book", "data": {"coin": "BTC", "time": time,
        "levels": [[{"px": "100", "sz": "1", "n": 1}], [{"px": "101", "sz": "1", "n": 1}]]}})
    .to_string()
}

async fn next_event(rx: &mut tokio::sync::mpsc::Receiver<WsEvent>) -> WsEvent {
    timeout(Duration::from_secs(5), rx.recv()).await.expect("timed out waiting for event").expect("channel closed")
}

#[tokio::test]
async fn resubscribes_after_server_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());

    let server = tokio::spawn(async move {
        let mut received = Vec::new();
        for conn in 0..2u64 {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
            // The first frame on every connection must be the (re)subscription.
            let first = loop {
                match ws.next().await.unwrap().unwrap() {
                    Message::Text(t) => break serde_json::from_str::<Value>(t.as_str()).unwrap(),
                    _ => continue,
                }
            };
            received.push(first);
            ws.send(Message::text(book_msg(conn + 1))).await.unwrap();
            if conn == 0 {
                ws.close(None).await.unwrap();
            } else {
                // Keep the second connection open until the client shuts down.
                while let Some(Ok(_)) = ws.next().await {}
            }
        }
        received
    });

    let mut cfg = WsConfig::with_url(&url);
    cfg.proxy = None;
    cfg.min_backoff = Duration::from_millis(10);
    let (client, mut events) = WsClient::connect_with(cfg);
    client.subscribe(Subscription::l2_book("BTC")).unwrap();
    // Duplicate subscriptions are ignored.
    client.subscribe(Subscription::l2_book("BTC")).unwrap();

    let mut books = Vec::new();
    let mut connects = 0;
    let mut disconnects = 0;
    while books.len() < 2 {
        match next_event(&mut events).await {
            WsEvent::Connected => connects += 1,
            WsEvent::Disconnected { .. } => disconnects += 1,
            WsEvent::Message { msg: WsMessage::L2Book(b), .. } => books.push(b.time),
            WsEvent::Message { .. } => {}
        }
    }
    assert_eq!(books, vec![1, 2]);
    assert_eq!(connects, 2);
    assert_eq!(disconnects, 1);

    client.shutdown();
    let received = timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
    let expected = json!({"method": "subscribe", "subscription": {"type": "l2Book", "coin": "BTC"}});
    assert_eq!(received, vec![expected.clone(), expected]);
}

/// Minimal CONNECT proxy: reads the request head, answers 200, then pipes bytes both ways.
/// Returns the request line it received.
async fn run_connect_proxy(listener: TcpListener) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut client, _) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        client.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).unwrap();
    let request_line = head.lines().next().unwrap().to_owned();
    let target = request_line.split_whitespace().nth(1).unwrap().to_owned();
    let mut upstream = tokio::net::TcpStream::connect(&target).await.unwrap();
    client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.unwrap();
    tokio::spawn(async move {
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });
    request_line
}

#[tokio::test]
async fn connects_through_http_connect_proxy() {
    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (tcp, _) = ws_listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        while let Some(Ok(msg)) = ws.next().await {
            if msg.is_text() {
                ws.send(Message::text(book_msg(7))).await.unwrap();
            }
        }
    });
    let proxy = tokio::spawn(run_connect_proxy(proxy_listener));

    let mut cfg = WsConfig::with_url(&format!("ws://{ws_addr}"));
    cfg.proxy = Some(hl_client::proxy::HttpProxy { host_port: proxy_addr.to_string(), authorization: None });
    let (client, mut events) = WsClient::connect_with(cfg);
    client.subscribe(Subscription::l2_book("BTC")).unwrap();

    loop {
        if let WsEvent::Message { msg: WsMessage::L2Book(b), .. } = next_event(&mut events).await {
            assert_eq!(b.time, 7);
            break;
        }
    }
    let request_line = timeout(Duration::from_secs(5), proxy).await.unwrap().unwrap();
    assert_eq!(request_line, format!("CONNECT {ws_addr} HTTP/1.1"));
    client.shutdown();
}

/// A peer that accepts TCP connections and never answers (a stuck proxy or server).
async fn silent_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((tcp, _)) = listener.accept().await {
            held.push(tcp);
        }
    });
    (url, task)
}

#[tokio::test]
async fn a_connection_attempt_that_never_completes_times_out_and_is_retried() {
    let (url, _server) = silent_server().await;
    let mut cfg = WsConfig::with_url(&url);
    cfg.proxy = None;
    cfg.connect_timeout = Duration::from_millis(200);
    cfg.min_backoff = Duration::from_millis(10);
    let (_client, mut events) = WsClient::connect_with(cfg);
    for _ in 0..2 {
        match next_event(&mut events).await {
            WsEvent::Disconnected { reason } => assert!(reason.contains("timed out"), "{reason}"),
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[tokio::test]
async fn shutdown_does_not_wait_for_a_hanging_connection_attempt() {
    let (url, _server) = silent_server().await;
    let mut cfg = WsConfig::with_url(&url);
    cfg.proxy = None;
    cfg.connect_timeout = Duration::from_secs(600);
    let (client, mut events) = WsClient::connect_with(cfg);
    tokio::time::sleep(Duration::from_millis(100)).await; // the attempt is now hanging
    client.shutdown();
    let end = timeout(Duration::from_secs(5), events.recv()).await.expect("task still running");
    assert!(end.is_none(), "the task stopped without further events: {end:?}");
}
