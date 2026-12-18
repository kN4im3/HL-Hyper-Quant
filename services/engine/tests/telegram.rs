//! Telegram delivery against a local stand-in for the Bot API.
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use hl_engine::alert::{Alerts, Level, SendError, Telegram, spawn_sender};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TOKEN: &str = "123456:SECRET-TOKEN";

#[derive(Default)]
struct Bot {
    /// `(path, body)` of every request.
    requests: Vec<(String, Value)>,
    /// Answers to give, in order; then 200.
    script: Vec<(u16, Value)>,
}

async fn serve(mut conn: TcpStream, bot: Arc<Mutex<Bot>>) {
    let mut buf = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
        let n = match conn.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        while let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let len: usize = head
                .to_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse().unwrap()))
                .unwrap_or(0);
            if buf.len() < end + 4 + len {
                break;
            }
            let path = head.split_whitespace().nth(1).unwrap().to_owned();
            let body: Value = serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap();
            buf.drain(..end + 4 + len);
            let (status, answer) = {
                let mut bot = bot.lock().unwrap();
                bot.requests.push((path, body));
                if bot.script.is_empty() { (200, json!({"ok": true, "result": {}})) } else { bot.script.remove(0) }
            };
            let out = answer.to_string();
            let resp = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{out}",
                out.len()
            );
            conn.write_all(resp.as_bytes()).await.unwrap();
        }
    }
}

async fn bot(script: Vec<(u16, Value)>) -> (String, Arc<Mutex<Bot>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let bot = Arc::new(Mutex::new(Bot { script, ..Default::default() }));
    let served = bot.clone();
    tokio::spawn(async move {
        while let Ok((conn, _)) = listener.accept().await {
            tokio::spawn(serve(conn, served.clone()));
        }
    });
    (url, bot)
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn alerts_are_delivered_in_order_after_waiting_out_a_rate_limit() {
    let (url, bot) = bot(vec![(
        429,
        json!({"ok": false, "error_code": 429, "description": "Too Many Requests: retry after 1", "parameters": {"retry_after": 1}}),
    )])
    .await;
    let (alerts, rx) = Alerts::new("test mainnet live", 0);
    let sender = spawn_sender(Telegram::new(TOKEN, "-10042", &url), http(), rx);
    alerts.send(0, Level::Critical, "kill", "KILL SWITCH: daily loss");
    alerts.send(1, Level::Info, "stop", "stopped");
    drop(alerts);
    // The sender ends once every handle is gone and the queue is delivered.
    tokio::time::timeout(std::time::Duration::from_secs(10), sender).await.unwrap().unwrap();

    let bot = bot.lock().unwrap();
    let texts: Vec<&str> = bot.requests.iter().map(|(_, b)| b["text"].as_str().unwrap()).collect();
    assert_eq!(
        texts,
        [
            "🚨 [test mainnet live] KILL SWITCH: daily loss",
            "🚨 [test mainnet live] KILL SWITCH: daily loss",
            "ℹ️ [test mainnet live] stopped"
        ],
        "retried after the rate limit, nothing lost or reordered"
    );
    for (path, body) in &bot.requests {
        assert_eq!(path, &format!("/bot{TOKEN}/sendMessage"));
        assert_eq!(body["chat_id"], "-10042");
    }
}

#[tokio::test]
async fn a_bad_token_or_chat_is_not_retried_and_errors_never_show_the_token() {
    let (url, bot) = bot(vec![(401, json!({"ok": false, "error_code": 401, "description": "Unauthorized"}))]).await;
    let tg = Telegram::new(TOKEN, "42", &url);
    let err = tg.send(&http(), "hi").await.unwrap_err();
    assert_eq!(err, SendError::Permanent("HTTP 401: Unauthorized".into()));
    assert_eq!(bot.lock().unwrap().requests.len(), 1);

    // Nothing listening: the connection error must not include the URL (it holds the token).
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let err = Telegram::new(TOKEN, "42", &dead).send(&http(), "hi").await.unwrap_err();
    assert!(matches!(err, SendError::Transient(_)), "{err:?}");
    assert!(!err.to_string().contains("SECRET"), "{err}");
}
