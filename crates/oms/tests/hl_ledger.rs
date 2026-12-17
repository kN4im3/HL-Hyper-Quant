//! `HlExchange::transfers` against a local stand-in for the info API: paging past the
//! 2000-entry limit without counting the entries at the page edge twice.
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use hl_client::{ExchangeClient, InfoClient, Network, PrivateKeySigner};
use hl_oms::exchange::{ExchangeApi, HlExchange};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// `(startTime, endTime)` of every ledger request.
type Requests = Arc<Mutex<Vec<(u64, u64)>>>;

fn entry(time: u64, delta: Value) -> Value {
    json!({"time": time, "hash": format!("0x{time:x}"), "delta": delta})
}

fn answer(start: u64, end: u64) -> Value {
    // 2000 deposits of 1 USD at t = 1..=2000, then a 5 USD withdrawal at t = 2000 and a
    // transfer to spot at t = 2001. The first page is full; the second starts at t = 2000.
    let mut all: Vec<Value> = (1..=2000).map(|t| entry(t, json!({"type": "deposit", "usdc": "1"}))).collect();
    all.push(entry(2000, json!({"type": "withdraw", "usdc": "5", "nonce": 1, "fee": "1"})));
    all.push(entry(2001, json!({"type": "accountClassTransfer", "usdc": "10", "toPerp": false})));
    let page: Vec<Value> =
        all.into_iter().filter(|e| (start..=end).contains(&e["time"].as_u64().unwrap())).take(2000).collect();
    Value::Array(page)
}

async fn serve(mut conn: TcpStream, requests: Requests) {
    let mut buf = Vec::new();
    loop {
        let mut chunk = [0u8; 65536];
        let n = match conn.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        while let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
            let len: usize =
                head.lines().find_map(|l| l.strip_prefix("content-length:")).map_or(0, |v| v.trim().parse().unwrap());
            if buf.len() < end + 4 + len {
                break;
            }
            let body: Value = serde_json::from_slice(&buf[end + 4..end + 4 + len]).unwrap();
            buf.drain(..end + 4 + len);
            assert_eq!(body["type"], "userNonFundingLedgerUpdates");
            let (start, stop) = (body["startTime"].as_u64().unwrap(), body["endTime"].as_u64().unwrap());
            requests.lock().unwrap().push((start, stop));
            let out = answer(start, stop).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{out}",
                out.len()
            );
            conn.write_all(resp.as_bytes()).await.unwrap();
        }
    }
}

#[tokio::test]
async fn pages_past_the_limit_and_counts_each_entry_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Requests::default();
    let served = requests.clone();
    tokio::spawn(async move {
        while let Ok((conn, _)) = listener.accept().await {
            tokio::spawn(serve(conn, served.clone()));
        }
    });

    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let signer = PrivateKeySigner::random();
    let venue = HlExchange {
        exchange: ExchangeClient::with_base_url(http.clone(), Network::Testnet, &url, signer.clone(), None),
        info: InfoClient::with_base_url(http, &url),
        user: signer.address(),
        dexs: vec![String::new()],
    };
    let transfers = venue.transfers(1, 5000).await.unwrap();

    assert_eq!(*requests.lock().unwrap(), [(1, 5000), (2000, 5000)]);
    assert_eq!(transfers.len(), 2002, "every entry once, the one at the page edge included");
    let total: Decimal = transfers.iter().map(|t| t.amount.unwrap()).sum();
    assert_eq!(total, dec!(2000) - dec!(5) - dec!(10));
    assert!(transfers.windows(2).all(|w| w[0].time <= w[1].time), "oldest first");
}
