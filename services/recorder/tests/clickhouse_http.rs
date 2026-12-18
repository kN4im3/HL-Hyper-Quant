//! Insert acknowledgement against a local stand-in for ClickHouse's HTTP interface: a batch
//! counts as written only when the whole response says so.
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use hl_recorder::clickhouse::ClickHouse;
use hl_recorder::config::ClickHouseConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Answer one request with `response` (raw HTTP) and record its request line.
async fn stand_in(response: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut conn, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // Read the headers and the body (Content-Length).
            loop {
                let n = conn.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .map_or(0, |v| v.trim().parse().unwrap());
                    if buf.len() >= end + 4 + len {
                        log.lock().unwrap().push(head.lines().next().unwrap().to_owned());
                        break;
                    }
                }
            }
            conn.write_all(response.as_bytes()).await.unwrap();
            // Closing ends a response whose body is shorter than announced.
        }
    });
    (url, seen)
}

fn client(url: String) -> ClickHouse {
    ClickHouse::new(&ClickHouseConfig {
        url,
        database: "hl".into(),
        user: "default".into(),
        password: None,
        batch_rows: 100,
        flush_interval_ms: 50,
        max_buffer_rows: 10_000,
    })
    .unwrap()
}

async fn insert(response: &'static str) -> (anyhow::Result<()>, Vec<String>) {
    let (url, seen) = stand_in(response).await;
    let r = client(url).insert_json("trades", &["{\"a\":1}".into()], "token-1").await;
    let seen = seen.lock().unwrap().clone();
    (r, seen)
}

#[tokio::test]
async fn an_insert_is_acknowledged_only_by_a_complete_clean_response() {
    let (ok, seen) = insert("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
    ok.unwrap();
    assert!(seen[0].contains("wait_end_of_query=1"), "{seen:?}");

    // The error came after the status line was sent: only the body tells.
    let (r, _) = insert(
        "HTTP/1.1 200 OK\r\ncontent-length: 62\r\n\r\nCode: 241. DB::Exception: Memory limit (total) exceeded. (MEM)",
    )
    .await;
    let e = r.unwrap_err().to_string();
    assert!(e.contains("Memory limit"), "{e}");

    // The connection dropped before the body was complete.
    let (r, _) = insert("HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\npartial").await;
    assert!(r.is_err(), "a cut-off response is not an acknowledgement");

    let (r, _) = insert("HTTP/1.1 500 Internal Server Error\r\ncontent-length: 4\r\n\r\nboom").await;
    assert!(r.unwrap_err().to_string().contains("boom"));
}
