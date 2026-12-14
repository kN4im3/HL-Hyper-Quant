//! Strategies and a bar backtester.
//!
//! A strategy sees closed bars and answers one question: **what exposure do I want now?**
//! Exposure is a fraction of the strategy's allocated notional in `[-1, 1]`
//! (`1` = fully long, `-1` = fully short, `0` = flat). It never places orders: sizing,
//! risk checks, execution and reconciliation happen in the layers below (`hl-oms`).
//! The same strategy object runs in the backtester and in the live engine.

pub mod backtest;
pub mod bar;
pub mod donchian;

pub use bar::Bar;
pub use donchian::{Donchian, DonchianConfig};
use rust_decimal::Decimal;

pub trait Strategy: Send {
    fn name(&self) -> &str;

    /// Feed one **closed** bar; returns the desired exposure in `[-1, 1]`.
    /// Bars must arrive in time order; a repeated or older bar must be ignored.
    fn on_bar(&mut self, bar: &Bar) -> Decimal;

    /// Current desired exposure without feeding a bar.
    fn exposure(&self) -> Decimal;

    /// Number of bars needed before signals are meaningful.
    fn warmup_bars(&self) -> usize;
}
