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
            WsEvent::Message(WsMessage::L2Book(b)) => books.push(b.time),
            WsEvent::Message(_) => {}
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
