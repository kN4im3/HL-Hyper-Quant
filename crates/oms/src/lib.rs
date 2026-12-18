//! Everything between "the strategy wants +1 BTC" and the exchange.
//!
//! - [`oms`]: order state machine keyed by client order id, positions from fills, reconciliation.
//! - [`risk`]: pre-trade checks and account-level kill switch.
//! - [`executor`]: turns a target position into order actions (post-only first, then cross).
//! - [`exchange`]: the [`exchange::ExchangeApi`] trait with a Hyperliquid implementation.
//! - [`sim`]: an in-memory exchange for paper trading and tests.
//!
//! The logic types take the current time as an argument instead of reading the clock, so
//! they behave identically in tests, paper trading and live trading.

pub mod cloid;
pub mod exchange;
pub mod executor;
pub mod oms;
pub mod risk;
pub mod sim;
pub mod types;

pub use cloid::CloidGen;
pub use oms::{Oms, ReconcileReport};
pub use types::*;
