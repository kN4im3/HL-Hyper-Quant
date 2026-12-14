//! Display helpers for the CLI.

use hl_client::Decimal;
use rust_decimal::prelude::ToPrimitive;

/// Compact notional: 1234567 → "1.23M".
pub fn compact(x: Decimal) -> String {
    let v = x.to_f64().unwrap_or(0.0);
    let a = v.abs();
    if a >= 1e9 {
        format!("{:.2}B", v / 1e9)
    } else if a >= 1e6 {
        format!("{:.2}M", v / 1e6)
    } else if a >= 1e3 {
        format!("{:.1}K", v / 1e3)
    } else {
        format!("{v:.0}")
    }
}

/// Rate as percent with `dp` decimals: 0.0000125 → "0.0013%".
pub fn pct(x: Decimal, dp: u32) -> String {
    format!("{}%", (x * Decimal::ONE_HUNDRED).round_dp(dp))
}

/// Rate in basis points.
pub fn bps(x: Decimal) -> String {
    format!("{}", (x * Decimal::from(10_000)).round_dp(1))
}

/// Hourly funding → simple annualized rate.
pub fn annualize_hourly(rate: Decimal) -> Decimal {
    rate * Decimal::from(24 * 365)
}
