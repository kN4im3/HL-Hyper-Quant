//! Number formatting and tick / lot rounding.
//!
//! Hyperliquid rules (perps and spot):
//! - Size: at most `szDecimals` decimal places.
//! - Price: at most 5 significant figures **and** at most `MAX_DECIMALS - szDecimals` decimal
//!   places (`MAX_DECIMALS` = 6 for perps, 8 for spot). Integer prices are always valid.
//!
//! Everything uses [`Decimal`]; floats never touch prices or sizes.

use rust_decimal::{Decimal, RoundingStrategy};

use crate::error::{Error, Result};

const WIRE_MAX_DECIMALS: u32 = 8;
const PRICE_SIG_FIGS: u32 = 5;
const PERP_MAX_DECIMALS: u32 = 6;
const SPOT_MAX_DECIMALS: u32 = 8;

/// Format a number the way the exchange hashes it (`float_to_wire` in the Python SDK):
/// no exponent, no trailing zeros, at most 8 decimals, `-0` written as `0`.
///
/// Errors instead of silently rounding when the value has more than 8 decimals.
pub fn decimal_to_wire(x: Decimal) -> Result<String> {
    let n = x.normalize();
    if n.scale() > WIRE_MAX_DECIMALS {
        return Err(Error::InvalidInput(format!("{x} has more than {WIRE_MAX_DECIMALS} decimals; round it first")));
    }
    if n.is_zero() {
        return Ok("0".to_owned());
    }
    Ok(n.to_string())
}

/// Largest number of decimals a price may have for this asset.
pub fn max_price_decimals(sz_decimals: u32, is_spot: bool) -> u32 {
    let max = if is_spot { SPOT_MAX_DECIMALS } else { PERP_MAX_DECIMALS };
    max.saturating_sub(sz_decimals)
}

/// Round a price to a valid tick using `strategy`.
///
/// Use a directional strategy for passive quotes so rounding never makes a quote more
/// aggressive: `ToNegativeInfinity` for bids, `ToPositiveInfinity` for asks.
pub fn round_px_with(px: Decimal, sz_decimals: u32, is_spot: bool, strategy: RoundingStrategy) -> Decimal {
    if px.is_zero() || px.fract().is_zero() {
        return px.normalize();
    }
    let int_digits = integer_digits(px);
    if int_digits >= PRICE_SIG_FIGS {
        // 5 significant figures leave no room for decimals; integer prices are always valid.
        return px.round_dp_with_strategy(0, strategy).normalize();
    }
    let by_sig = px.round_sf_with_strategy(PRICE_SIG_FIGS, strategy).unwrap_or(px);
    by_sig.round_dp_with_strategy(max_price_decimals(sz_decimals, is_spot), strategy).normalize()
}

/// Round a price to the nearest valid tick (midpoint away from zero).
pub fn round_px(px: Decimal, sz_decimals: u32, is_spot: bool) -> Decimal {
    round_px_with(px, sz_decimals, is_spot, RoundingStrategy::MidpointAwayFromZero)
}

/// Round a size down (toward zero) to the asset's lot size, so we never send more than intended.
pub fn round_sz(sz: Decimal, sz_decimals: u32) -> Decimal {
    sz.round_dp_with_strategy(sz_decimals, RoundingStrategy::ToZero).normalize()
}

/// True if `px` already satisfies the tick rules.
pub fn is_valid_px(px: Decimal, sz_decimals: u32, is_spot: bool) -> bool {
    round_px_with(px, sz_decimals, is_spot, RoundingStrategy::ToZero) == px.normalize()
}

fn integer_digits(x: Decimal) -> u32 {
    let int = x.abs().trunc();
    if int.is_zero() { 0 } else { int.normalize().to_string().len() as u32 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn wire_format() {
        assert_eq!(decimal_to_wire(dec!(1.000)).unwrap(), "1");
        assert_eq!(decimal_to_wire(dec!(0.00000001)).unwrap(), "0.00000001");
        assert_eq!(decimal_to_wire(dec!(-0.0)).unwrap(), "0");
        assert_eq!(decimal_to_wire(dec!(12345.6700)).unwrap(), "12345.67");
        assert_eq!(decimal_to_wire(dec!(100)).unwrap(), "100");
        assert!(decimal_to_wire(dec!(0.000000001)).is_err());
    }

    #[test]
    fn price_rounding_perp() {
        // BTC: szDecimals 5 → 1 price decimal, 5 sig figs.
        assert_eq!(round_px(dec!(97123.456), 5, false), dec!(97123));
        assert_eq!(round_px(dec!(123456.7), 5, false), dec!(123457));
        // ETH: szDecimals 4 → 2 decimals.
        assert_eq!(round_px(dec!(3456.789), 4, false), dec!(3456.8));
        // Small coin: szDecimals 0 → 6 decimals but still 5 sig figs.
        assert_eq!(round_px(dec!(0.0123456789), 0, false), dec!(0.012346));
        assert_eq!(round_px(dec!(1.23456789), 0, false), dec!(1.2346));
        // Integer price is always valid.
        assert_eq!(round_px(dec!(1234567), 2, false), dec!(1234567));
    }

    #[test]
    fn price_rounding_spot_and_direction() {
        assert_eq!(round_px(dec!(0.000123456), 2, true), dec!(0.000123));
        assert_eq!(round_px_with(dec!(185.237), 3, false, RoundingStrategy::ToNegativeInfinity), dec!(185.23));
        assert_eq!(round_px_with(dec!(185.231), 3, false, RoundingStrategy::ToPositiveInfinity), dec!(185.24));
    }

    #[test]
    fn size_rounding_and_validity() {
        assert_eq!(round_sz(dec!(0.123456), 3), dec!(0.123));
        assert_eq!(round_sz(dec!(-0.129), 2), dec!(-0.12));
        assert!(is_valid_px(dec!(185.23), 3, false));
        assert!(!is_valid_px(dec!(185.234), 3, false));
        assert!(!is_valid_px(dec!(1.234567), 0, false));
    }
}
