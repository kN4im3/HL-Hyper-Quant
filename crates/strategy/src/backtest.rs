//! Bar backtester with fees, slippage and funding.
//!
//! Execution model (no look-ahead): a signal produced at a bar's close is filled at the
//! **next bar's open**, worsened by `slippage_bps`, paying `fee_rate` on traded notional.
//! Position size is fixed when exposure changes: `qty = exposure × notional / fill price`.
//! Funding: for every funding record inside a bar, a long pays `qty × close × rate`
//! (a short receives it; negative rates reverse this), as on Hyperliquid.

use rust_decimal::Decimal;
use serde::Serialize;

use crate::{Bar, Strategy};

#[derive(Debug, Clone, Copy)]
pub struct BacktestConfig {
    pub initial_equity: Decimal,
    /// Notional at exposure 1.
    pub notional: Decimal,
    /// Fee per unit of traded notional (taker 0.00045 = 4.5 bps).
    pub fee_rate: Decimal,
    pub slippage_bps: Decimal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FundingPoint {
    pub time: u64,
    /// Hourly rate, e.g. 0.0000125.
    pub rate: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BacktestTrade {
    pub time: u64,
    /// Signed quantity traded (+ buy, − sell).
    pub qty: Decimal,
    pub price: Decimal,
    pub fee: Decimal,
    /// Position after the trade.
    pub position: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BacktestReport {
    pub bars: usize,
    pub trades: Vec<BacktestTrade>,
    /// Profit from price moves only.
    pub price_pnl: Decimal,
    pub fees: Decimal,
    /// Net funding paid (positive = cost).
    pub funding_paid: Decimal,
    pub net_pnl: Decimal,
    pub final_equity: Decimal,
    pub return_pct: Decimal,
    pub max_drawdown_pct: Decimal,
    /// Share of bars ending with an open position.
    pub time_in_market_pct: Decimal,
    /// Close-to-close change of the instrument over the test, for comparison.
    pub buy_and_hold_pct: Decimal,
}

pub fn run(
    strategy: &mut dyn Strategy,
    bars: &[Bar],
    funding: &[FundingPoint],
    cfg: &BacktestConfig,
) -> BacktestReport {
    let hundred = Decimal::ONE_HUNDRED;
    let slip = cfg.slippage_bps / Decimal::from(10_000);

    let mut cash = cfg.initial_equity;
    let mut pos = Decimal::ZERO;
    let mut exposure = Decimal::ZERO;
    let mut pending: Option<Decimal> = None;
    let mut trades = Vec::new();
    let (mut fees, mut funding_paid) = (Decimal::ZERO, Decimal::ZERO);
    let (mut peak, mut max_dd) = (cfg.initial_equity, Decimal::ZERO);
    let mut bars_in_market = 0usize;
    let mut fi = funding.partition_point(|f| bars.first().is_some_and(|b| f.time < b.open_time));

    for bar in bars {
        if let Some(target_exposure) = pending.take() {
            let target = if target_exposure.is_zero() || bar.open.is_zero() {
                Decimal::ZERO
            } else {
                target_exposure * cfg.notional / bar.open
            };
            let delta = target - pos;
            if !delta.is_zero() {
                let price = if delta > Decimal::ZERO {
                    bar.open * (Decimal::ONE + slip)
                } else {
                    bar.open * (Decimal::ONE - slip)
                };
                let fee = delta.abs() * price * cfg.fee_rate;
                cash -= delta * price + fee;
                fees += fee;
                pos = target;
                trades.push(BacktestTrade { time: bar.open_time, qty: delta, price, fee, position: pos });
            }
        }

        while fi < funding.len() && funding[fi].time <= bar.close_time {
            let pay = pos * bar.close * funding[fi].rate;
            cash -= pay;
            funding_paid += pay;
            fi += 1;
        }

        let equity = cash + pos * bar.close;
        peak = peak.max(equity);
        if peak > Decimal::ZERO {
            max_dd = max_dd.max((peak - equity) / peak);
        }
        if !pos.is_zero() {
            bars_in_market += 1;
        }

        let e = strategy.on_bar(bar);
        if e != exposure {
            exposure = e;
            pending = Some(e);
        }
    }

    let final_equity = cash + bars.last().map_or(Decimal::ZERO, |b| pos * b.close);
    let net_pnl = final_equity - cfg.initial_equity;
    let pct = |x: Decimal, of: Decimal| if of.is_zero() { Decimal::ZERO } else { (x / of * hundred).round_dp(2) };
    BacktestReport {
        bars: bars.len(),
        price_pnl: (net_pnl + fees + funding_paid).round_dp(2),
        fees: fees.round_dp(2),
        funding_paid: funding_paid.round_dp(2),
        net_pnl: net_pnl.round_dp(2),
        final_equity: final_equity.round_dp(2),
        return_pct: pct(net_pnl, cfg.initial_equity),
        max_drawdown_pct: (max_dd * hundred).round_dp(2),
        time_in_market_pct: pct(Decimal::from(bars_in_market), Decimal::from(bars.len())),
        buy_and_hold_pct: match (bars.first(), bars.last()) {
            (Some(f), Some(l)) => pct(l.close - f.close, f.close),
            _ => Decimal::ZERO,
        },
        trades,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::donchian::tests::bars;
    use crate::{Donchian, DonchianConfig};
    use rust_decimal_macros::dec;

    fn cfg() -> BacktestConfig {
        BacktestConfig {
            initial_equity: dec!(10000),
            notional: dec!(1000),
            fee_rate: dec!(0.001),
            slippage_bps: dec!(0),
        }
    }

    fn donchian() -> Donchian {
        Donchian::new("t", DonchianConfig { entry_period: 3, exit_period: 2, allow_short: false })
    }

    #[test]
    fn fills_next_open_and_charges_fees() {
        // Breakout at bar 3 (close 105) → buy at bar 4's open (110); exit signal at bar 6 → sell at bar 7's open.
        let b = bars(&[100, 100, 100, 105, 110, 120, 100, 100]);
        let r = run(&mut donchian(), &b, &[], &cfg());
        assert_eq!(r.trades.len(), 2);
        let buy = &r.trades[0];
        assert_eq!(buy.time, b[4].open_time);
        assert_eq!(buy.price, dec!(110));
        assert_eq!(buy.qty.round_dp(6), (dec!(1000) / dec!(110)).round_dp(6));
        let sell = &r.trades[1];
        assert_eq!(sell.time, b[7].open_time);
        assert_eq!(sell.position, Decimal::ZERO);
        // Bought 9.0909 at 110, sold at 100 → −90.91 price PnL; fees 1.00 + 0.91.
        assert_eq!(r.price_pnl, dec!(-90.91));
        assert_eq!(r.fees, dec!(1.91));
        assert_eq!(r.net_pnl, dec!(-92.82));
        assert_eq!(r.final_equity, dec!(9907.18));
    }

    #[test]
    fn long_pays_positive_funding() {
        let b = bars(&[100, 100, 100, 105, 110, 110]);
        // One funding print inside bar 5 while long ≈ 9.09 units × 110 × 1% = 10.
        let f = [FundingPoint { time: b[5].open_time + 1, rate: dec!(0.01) }];
        let r = run(&mut donchian(), &b, &f, &cfg());
        assert_eq!(r.funding_paid, dec!(10.00));
        assert_eq!(r.net_pnl, r.price_pnl - r.fees - r.funding_paid);
    }

    #[test]
    fn slippage_worsens_fills_and_drawdown_is_tracked() {
        let b = bars(&[100, 100, 100, 105, 110, 90, 80]);
        let mut c = cfg();
        c.slippage_bps = dec!(100);
        let r = run(&mut donchian(), &b, &[], &c);
        assert_eq!(r.trades[0].price, dec!(111.1));
        assert!(r.max_drawdown_pct > Decimal::ZERO);
        assert_eq!(r.buy_and_hold_pct, dec!(-20));
    }
}
