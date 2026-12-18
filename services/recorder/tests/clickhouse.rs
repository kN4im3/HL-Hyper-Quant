//! Integration tests against a real ClickHouse.
//!
//! Skipped unless `HL_TEST_CLICKHOUSE_URL` is set, e.g.
//!   HL_TEST_CLICKHOUSE_URL=http://127.0.0.1:8123 HL_TEST_CLICKHOUSE_PASSWORD=... cargo test -p hl-recorder
//! Each test uses its own throwaway database and drops it afterwards.

#![allow(clippy::unwrap_used)]

use std::time::Duration;

use hl_client::ws::WsMessage;
use hl_client::{WsEvent, types::info::PerpAssetCtx};
use hl_recorder::app::{Writers, record_stream, spawn_writers};
use hl_recorder::clickhouse::ClickHouse;
use hl_recorder::config::ClickHouseConfig;
use hl_recorder::rows::{AssetCtxRow, CtxSource, TRADES, to_line};
use hl_recorder::writer::{WriterSettings, spawn_writer};
use tokio::sync::mpsc;

fn client() -> Option<ClickHouse> {
    let url = std::env::var("HL_TEST_CLICKHOUSE_URL").ok()?;
    let cfg = ClickHouseConfig {
        url,
        database: format!("hl_test_{:016x}", rand::random::<u64>()),
        user: std::env::var("HL_TEST_CLICKHOUSE_USER").unwrap_or_else(|_| "default".into()),
        password: std::env::var("HL_TEST_CLICKHOUSE_PASSWORD").ok(),
        batch_rows: 100,
        flush_interval_ms: 50,
        max_buffer_rows: 10_000,
    };
    Some(ClickHouse::new(&cfg).unwrap())
}

fn settings() -> WriterSettings {
    WriterSettings {
        batch_rows: 100,
        flush_interval: Duration::from_millis(50),
        max_buffer_rows: 10_000,
        min_backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
        final_attempts: 3,
    }
}

async fn query(ch: &ClickHouse, sql: &str) -> String {
    ch.execute(&format!("{sql} FORMAT TSV")).await.unwrap().trim().to_owned()
}

async fn drop_db(ch: &ClickHouse) {
    ch.execute(&format!("DROP DATABASE IF EXISTS {}", ch.database())).await.unwrap();
}

#[tokio::test]
async fn records_stream_into_all_tables() {
    let Some(ch) = client() else {
        eprintln!("skipped: HL_TEST_CLICKHOUSE_URL not set");
        return;
    };
    ch.migrate().await.unwrap();
    ch.migrate().await.unwrap(); // idempotent

    let Writers { sinks, handles, .. } = spawn_writers(&ch, &settings());
    let (tx, rx) = mpsc::channel(100);
    let task = tokio::spawn(record_stream("ws-test".into(), rx, sinks.clone(), 2));

    let msg = |s: &str| WsEvent::Message { msg: WsMessage::parse(s).unwrap(), recv_ms: 1797262961500 };
    let trades = r#"{"channel":"trades","data":[
        {"coin":"xyz:NVDA","side":"B","px":"127.95","sz":"3","time":1797262961087,"hash":"0x01","tid":1},
        {"coin":"xyz:NVDA","side":"A","px":"127.94","sz":"0.5","time":1797262961090,"hash":"0x02","tid":2}]}"#;
    tx.send(WsEvent::Connected).await.unwrap();
    tx.send(msg(trades)).await.unwrap();
    // After a reconnect the exchange re-sends recent trades: must collapse to one copy.
    tx.send(WsEvent::Disconnected { reason: "test".into() }).await.unwrap();
    tx.send(WsEvent::Connected).await.unwrap();
    tx.send(msg(trades)).await.unwrap();
    tx.send(msg(r#"{"channel":"l2Book","data":{"coin":"BTC","time":1797262961000,"levels":[
        [{"px":"47122","sz":"1.5","n":3},{"px":"47121","sz":"2","n":1},{"px":"47120","sz":"9","n":9}],
        [{"px":"47123","sz":"0.25","n":1}]]}}"#))
        .await
        .unwrap();
    tx.send(msg(
        r#"{"channel":"bbo","data":{"coin":"ETH","time":1797262961000,"bbo":[null,{"px":"1465.5","sz":"3","n":1}]}}"#,
    ))
    .await
    .unwrap();
    tx.send(msg(r#"{"channel":"activeAssetCtx","data":{"coin":"xyz:EWY","ctx":{"funding":"-0.0028512345","openInterest":"640000.5",
        "prevDayPx":"140","dayNtlVlm":"231360000.12","premium":"-0.0049","oraclePx":"143.29","markPx":"136.22",
        "midPx":"136.2","impactPxs":["136.1","136.3"]}}}"#))
        .await
        .unwrap();
    drop(tx);
    task.await.unwrap();
    drop(sinks);
    for h in handles {
        h.await.unwrap();
    }

    let db = ch.database();
    // Raw count depends on batching (duplicates in one insert collapse immediately); FINAL is exact.
    assert_eq!(query(&ch, &format!("SELECT count() FROM {db}.trades FINAL")).await, "2");
    assert_eq!(
        query(
            &ch,
            &format!(
                "SELECT dex, toString(px), side, toUnixTimestamp64Milli(time) FROM {db}.trades FINAL WHERE tid = 2"
            )
        )
        .await,
        "xyz\t127.94\tA\t1797262961090"
    );
    // Depth 2 keeps the two best bids only.
    assert_eq!(
        query(&ch, &format!("SELECT toString(bid_px), toString(bid_n), toString(ask_sz) FROM {db}.book_snapshots"))
            .await,
        "[47122,47121]\t[3,1]\t[0.25]"
    );
    assert_eq!(
        query(
            &ch,
            &format!("SELECT bid_px IS NULL, toString(ask_px), toUnixTimestamp64Milli(recv_time) FROM {db}.bbo")
        )
        .await,
        "1\t1465.5\t1797262961500"
    );
    assert_eq!(
        query(&ch, &format!("SELECT source, dex, toString(funding), toString(oracle_px), toString(impact_ask_px) FROM {db}.asset_ctx")).await,
        "ws\txyz\t-0.0028512345\t143.29\t136.3"
    );
    assert_eq!(
        query(&ch, &format!("SELECT groupArray(kind) FROM (SELECT kind FROM {db}.recorder_events ORDER BY time, seq)"))
            .await,
        "['connected','disconnected','connected']"
    );
    drop_db(&ch).await;
}

#[tokio::test]
async fn retried_batch_with_same_token_is_stored_once() {
    let Some(ch) = client() else {
        eprintln!("skipped: HL_TEST_CLICKHOUSE_URL not set");
        return;
    };
    ch.migrate().await.unwrap();
    let ctx: PerpAssetCtx = serde_json::from_value(serde_json::json!({
        "funding": "0", "openInterest": "1", "prevDayPx": "1", "dayNtlVlm": "1", "oraclePx": "1", "markPx": "1"
    }))
    .unwrap();
    let rows = vec![to_line(&AssetCtxRow::new("BTC", &ctx, CtxSource::Poll, 1797262961000))];
    ch.insert_json("asset_ctx", &rows, "token-1").await.unwrap();
    ch.insert_json("asset_ctx", &rows, "token-1").await.unwrap();
    ch.insert_json("asset_ctx", &rows, "token-2").await.unwrap();
    assert_eq!(query(&ch, &format!("SELECT count() FROM {}.asset_ctx", ch.database())).await, "2");
    drop_db(&ch).await;
}

#[tokio::test]
async fn writer_retries_until_clickhouse_accepts() {
    let Some(ch) = client() else {
        eprintln!("skipped: HL_TEST_CLICKHOUSE_URL not set");
        return;
    };
    // The tables do not exist yet, so the first inserts fail and the writer must keep the rows.
    let (tx, stats, handle) = spawn_writer(ch.clone(), TRADES, settings());
    for tid in 0..250u64 {
        tx.send(format!(
            r#"{{"coin":"BTC","dex":"","time":{},"px":"1","sz":"1","side":"B","tid":{tid},"hash":"","recv_time":0}}"#,
            1797262961000u64 + tid
        ))
        .await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(stats.insert_errors.load(std::sync::atomic::Ordering::Relaxed) > 0);
    assert_eq!(stats.written.load(std::sync::atomic::Ordering::Relaxed), 0);

    ch.migrate().await.unwrap();
    drop(tx);
    handle.await.unwrap();
    assert_eq!(stats.written.load(std::sync::atomic::Ordering::Relaxed), 250);
    assert_eq!(query(&ch, &format!("SELECT count() FROM {}.trades", ch.database())).await, "250");
    drop_db(&ch).await;
}
