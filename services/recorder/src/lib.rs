//! Hyperliquid market-data recorder: WebSocket trades / books / BBO / asset contexts plus a
//! periodic snapshot of every market's context, written to ClickHouse in batches.

pub mod app;
pub mod clickhouse;
pub mod config;
pub mod rows;
pub mod select;
pub mod writer;
