//! `HlExchange::snapshot` against a local stand-in for the info API, where an order fills
//! between the two requests a snapshot makes.
#![allow(clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use hl_client::{ExchangeClient, InfoClient, Network, PrivateKeySigner};
use hl_oms::exchange::{ExchangeApi, HlExchange};
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
struct Api {
    /// Request types in the order served.
    served: Vec<String>,
}

fn answer(api: &mut Api, kind: &str) -> Value {
    // The resting buy fills right after the first request is answered, whichever it is.
    let filled = !api.served.is_empty();
    api.served.push(kind.to_owned());
    match kind {
        "frontendOpenOrders" if filled => json!([]),
        "frontendOpenOrders" => json!([{
            "coin": "BTC", "side": "B", "limitPx": "100", "sz": "1", "origSz": "1", "oid": 9, "timestamp": 0
        }]),
        "clearinghouseState" => {
            let positions = if filled {
                json!([{"position": {
                    "coin": "BTC", "szi": "1", "entryPx": "100",
                    "leverage": {"type": "cross", "value": 5},
                    "liquidationPx": null, "marginUsed": "20", "positionValue": "100",
                    "unrealizedPnl": "0", "returnOnEquity": "0", "maxLeverage": 40,
                    "cumFunding": {"allTime": "0", "sinceOpen": "0", "sinceChange": "0"}
                }, "type": "oneWay"}])
            } else {
                json!([])
            };
            json!({
                "assetPositions": positions,
                "crossMarginSummary": {"accountValue": "1000", "totalNtlPos": "0", "totalRawUsd": "1000", "totalMarginUsed": "0"},
                "marginSummary": {"accountValue": "1000", "totalNtlPos": "0", "totalRawUsd": "1000", "totalMarginUsed": "0"},
                "crossMaintenanceMarginUsed": "0",
                "withdrawable": "1000",
                "time": 1_700_000_000_000u64
            })
        }
        other => panic!("unexpected request {other}"),
    }
}

/// Minimal HTTP/1.1: answer POSTs on one keep-alive connection until it closes.
async fn serve(mut conn: TcpStream, api: Arc<Mutex<Api>>) {
    let mut buf = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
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
            let out = answer(&mut api.lock().unwrap(), body["type"].as_str().unwrap()).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{out}",
                out.len()
            );
            conn.write_all(resp.as_bytes()).await.unwrap();
        }
    }
}

#[tokio::test]
async fn an_order_filling_between_the_two_reads_is_never_missing_from_both() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let api = Arc::new(Mutex::new(Api::default()));
    let server_api = api.clone();
    tokio::spawn(async move {
        while let Ok((conn, _)) = listener.accept().await {
            tokio::spawn(serve(conn, server_api.clone()));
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
    let snap = venue.snapshot().await.unwrap();

    assert_eq!(api.lock().unwrap().served, ["frontendOpenOrders", "clearinghouseState"], "orders first");
    // Seen twice (resting, and in the position) rather than not at all: reconcile keeps the
    // order's reservation and the position mismatch holds new orders until it is explained.
    assert_eq!(snap.open_orders.len(), 1);
    assert_eq!(snap.positions.get("BTC"), Some(&dec!(1)));
}
