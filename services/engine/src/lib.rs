//! `hl-engine`: runs a strategy against Hyperliquid, in paper or live mode.
//!
//! - [`engine`]: the core (signals → targets → risk → orders → reconciliation), IO-free.
//! - [`runner`]: the live loop: WebSocket market data, REST bars, timers, signals.
//! - [`data`]: historical candles and funding for warmup and backtests.
//! - [`audit`]: the JSONL audit log.
//! - [`alert`]: alerts to a person (Telegram).

pub mod alert;
pub mod audit;
pub mod config;
pub mod data;
pub mod engine;
pub mod runner;
