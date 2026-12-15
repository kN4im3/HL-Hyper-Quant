//! Pre-trade checks and the account-level kill switch.
//!
//! Every order passes [`RiskEngine::check_order`] before it is sent. Account equity is fed to
//! [`RiskEngine::on_account`] after each reconciliation; breaching the daily-loss or drawdown
//! limit trips the kill switch, which stays tripped until the engine is restarted by a person.
//! While tripped, only reduce-only orders pass (so positions can still be flattened).

use std::collections::VecDeque;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::types::{OrderIntent, Quote};

const MINUTE_MS: u64 = 60_000;
const DAY_MS: u64 = 86_400_000;
const HOURS_PER_YEAR: u32 = 24 * 365;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RiskConfig {
    /// Largest single order, USD.
    pub max_order_notional: Decimal,
    /// Largest position per coin after the order (position + working orders + this order), USD.
    pub max_position_notional: Decimal,
    /// Largest total exposure across all coins, USD.
    pub max_gross_notional: Decimal,
    /// Reject limit prices further than this from mid, in basis points.
    #[serde(default = "d_price_band")]
    pub max_price_deviation_bps: Decimal,
    /// Reject when the latest quote is older than this.
    #[serde(default = "d_quote_age")]
    pub max_quote_age_ms: u64,
    #[serde(default = "d_rate")]
    pub max_orders_per_minute: u32,
    /// Kill switch when equity falls this many percent below the UTC day's opening equity.
    pub max_daily_loss_pct: Decimal,
    /// Kill switch when equity falls this many percent below its peak since start.
    pub max_drawdown_pct: Decimal,
    /// Refuse to open or grow a position that *pays* funding above this annualized rate (percent).
    #[serde(default)]
    pub max_adverse_funding_apr_pct: Option<Decimal>,
}

fn d_price_band() -> Decimal {
    Decimal::from(100)
}
fn d_quote_age() -> u64 {
    10_000
}
fn d_rate() -> u32 {
    30
}

/// Context for one order check, computed by the engine.
#[derive(Debug, Clone)]
pub struct OrderCheck {
    pub quote: Option<Quote>,
    /// Effective position in the order's coin.
    pub position: Decimal,
    /// Signed quantity of other working orders in the same coin **on the same side as this
    /// order** (worst case: they fill, while orders on the other side may not).
    pub working: Decimal,
    /// Worst-case exposure in every other coin of the account, USD (see
    /// `Oms::worst_case_exposure`), or `Err(coin)` if a position in `coin` cannot be valued: an
    /// order adding risk is then rejected, as the gross limit cannot be checked.
    pub gross_other: Result<Decimal, String>,
    /// Current hourly funding rate of the coin, if known.
    pub funding_rate: Option<Decimal>,
    pub now: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum RiskReject {
    Killed(String),
    NoQuote,
    StaleQuote { age_ms: u64 },
    PriceBand { deviation_bps: Decimal },
    OrderNotional { notional: Decimal },
    PositionLimit { notional: Decimal },
    GrossLimit { notional: Decimal },
    RateLimit,
    AdverseFunding { apr_pct: Decimal },
    UnpricedExposure { coin: String },
}

impl std::fmt::Display for RiskReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KillState {
    pub reason: String,
    pub at_ms: u64,
}

#[derive(Debug)]
pub struct RiskEngine {
    cfg: RiskConfig,
    sent: VecDeque<u64>,
    kill: Option<KillState>,
    day: Option<u64>,
    day_open_equity: Decimal,
    peak_equity: Decimal,
}

impl RiskEngine {
    pub fn new(cfg: RiskConfig) -> Self {
        Self {
            cfg,
            sent: VecDeque::new(),
            kill: None,
            day: None,
            day_open_equity: Decimal::ZERO,
            peak_equity: Decimal::ZERO,
        }
    }

    pub fn config(&self) -> &RiskConfig {
        &self.cfg
    }

    pub fn killed(&self) -> Option<&KillState> {
        self.kill.as_ref()
    }

    /// Trip the kill switch (first reason wins). Returns true if it was not tripped before.
    pub fn kill(&mut self, reason: impl Into<String>, now: u64) -> bool {
        if self.kill.is_some() {
            return false;
        }
        self.kill = Some(KillState { reason: reason.into(), at_ms: now });
        true
    }

    /// Check an order; on success it counts toward the rate limit.
    pub fn check_order(&mut self, o: &OrderIntent, c: &OrderCheck) -> Result<(), RiskReject> {
        if let Some(k) = &self.kill {
            if !o.reduce_only {
                return Err(RiskReject::Killed(k.reason.clone()));
            }
        }
        let q = c.quote.ok_or(RiskReject::NoQuote)?;
        let age = q.age_ms(c.now);
        if age > self.cfg.max_quote_age_ms {
            return Err(RiskReject::StaleQuote { age_ms: age });
        }
        let mid = q.mid();
        if mid <= Decimal::ZERO {
            return Err(RiskReject::NoQuote);
        }
        let dev = ((o.px - mid).abs() / mid * Decimal::from(10_000)).round_dp(1);
        if dev > self.cfg.max_price_deviation_bps {
            return Err(RiskReject::PriceBand { deviation_bps: dev });
        }

        if !o.reduce_only {
            let notional = o.sz * mid;
            if notional > self.cfg.max_order_notional {
                return Err(RiskReject::OrderNotional { notional: notional.round_dp(2) });
            }
            let after = c.position + c.working + o.side.sign() * o.sz;
            let after_notional = after.abs() * mid;
            if after_notional > self.cfg.max_position_notional {
                return Err(RiskReject::PositionLimit { notional: after_notional.round_dp(2) });
            }
            let gross_other = c.gross_other.clone().map_err(|coin| RiskReject::UnpricedExposure { coin })?;
            let gross = gross_other + after_notional;
            if gross > self.cfg.max_gross_notional {
                return Err(RiskReject::GrossLimit { notional: gross.round_dp(2) });
            }
            // Funding: longs pay when the rate is positive, shorts when it is negative. Check any
            // order that grows the position or flips it to the other side.
            let before = c.position + c.working;
            let grows = after.abs() > before.abs() || after * before < Decimal::ZERO;
            if let (Some(max_apr), Some(rate), true) = (self.cfg.max_adverse_funding_apr_pct, c.funding_rate, grows) {
                let pays =
                    (after > Decimal::ZERO && rate > Decimal::ZERO) || (after < Decimal::ZERO && rate < Decimal::ZERO);
                let apr = (rate.abs() * Decimal::from(HOURS_PER_YEAR) * Decimal::ONE_HUNDRED).round_dp(1);
                if pays && apr > max_apr {
                    return Err(RiskReject::AdverseFunding { apr_pct: apr });
                }
            }
        }

        while self.sent.front().is_some_and(|&t| c.now.saturating_sub(t) >= MINUTE_MS) {
            self.sent.pop_front();
        }
        if self.sent.len() >= self.cfg.max_orders_per_minute as usize {
            return Err(RiskReject::RateLimit);
        }
        self.sent.push_back(c.now);
        Ok(())
    }

    /// Feed account equity. Returns the kill reason if this call tripped the kill switch.
    pub fn on_account(&mut self, equity: Decimal, now: u64) -> Option<String> {
        let day = now / DAY_MS;
        if self.day != Some(day) {
            self.day = Some(day);
            self.day_open_equity = equity;
        }
        self.peak_equity = self.peak_equity.max(equity);
        let pct_below = |base: Decimal| {
            if base > Decimal::ZERO { (base - equity) / base * Decimal::ONE_HUNDRED } else { Decimal::ZERO }
        };
        let daily = pct_below(self.day_open_equity);
        let dd = pct_below(self.peak_equity);
        let reason = if daily > self.cfg.max_daily_loss_pct {
            Some(format!("daily loss {}% > {}%", daily.round_dp(2), self.cfg.max_daily_loss_pct))
        } else if dd > self.cfg.max_drawdown_pct {
            Some(format!("drawdown {}% > {}%", dd.round_dp(2), self.cfg.max_drawdown_pct))
        } else {
            None
        };
        match reason {
            Some(r) if self.kill(r.clone(), now) => Some(r),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Side;
    use hl_client::types::exchange::Tif;
    use rust_decimal_macros::dec;

    fn cfg() -> RiskConfig {
        RiskConfig {
            max_order_notional: dec!(1000),
            max_position_notional: dec!(2000),
            max_gross_notional: dec!(3000),
            max_price_deviation_bps: dec!(100),
            max_quote_age_ms: 5_000,
            max_orders_per_minute: 3,
            max_daily_loss_pct: dec!(3),
            max_drawdown_pct: dec!(10),
            max_adverse_funding_apr_pct: Some(dec!(50)),
        }
    }

    fn order(side: Side, px: Decimal, sz: Decimal) -> OrderIntent {
        OrderIntent { coin: "BTC".into(), asset: 0, side, px, sz, tif: Tif::Alo, reduce_only: false }
    }

    fn ctx() -> OrderCheck {
        OrderCheck {
            quote: Some(Quote { bid: dec!(99.9), ask: dec!(100.1), recv_ms: 1_000 }),
            position: dec!(0),
            working: dec!(0),
            gross_other: Ok(dec!(0)),
            funding_rate: Some(dec!(0.0000125)),
            now: 2_000,
        }
    }

    #[test]
    fn accepts_normal_order_and_enforces_rate_limit() {
        let mut r = RiskEngine::new(cfg());
        let o = order(Side::Buy, dec!(99.9), dec!(5));
        for _ in 0..3 {
            assert_eq!(r.check_order(&o, &ctx()), Ok(()));
        }
        assert_eq!(r.check_order(&o, &ctx()), Err(RiskReject::RateLimit));
        let later = OrderCheck { now: 62_001, quote: Some(Quote { recv_ms: 62_000, ..ctx().quote.unwrap() }), ..ctx() };
        assert_eq!(r.check_order(&o, &later), Ok(()), "window slides");
    }

    #[test]
    fn rejects_stale_quote_price_band_and_size_limits() {
        let mut r = RiskEngine::new(cfg());
        let o = order(Side::Buy, dec!(99.9), dec!(5));
        assert_eq!(r.check_order(&o, &OrderCheck { quote: None, ..ctx() }), Err(RiskReject::NoQuote));
        assert!(matches!(r.check_order(&o, &OrderCheck { now: 10_000, ..ctx() }), Err(RiskReject::StaleQuote { .. })));
        assert!(matches!(
            r.check_order(&order(Side::Buy, dec!(102), dec!(1)), &ctx()),
            Err(RiskReject::PriceBand { .. })
        ));
        assert!(matches!(
            r.check_order(&order(Side::Buy, dec!(100), dec!(11)), &ctx()),
            Err(RiskReject::OrderNotional { .. })
        ));
        // 15 already held + 6 more = 21 × 100 > 2000.
        assert!(matches!(
            r.check_order(&o.clone(), &OrderCheck { position: dec!(15), ..ctx() })
                .and_then(|_| r
                    .check_order(&order(Side::Buy, dec!(100), dec!(6)), &OrderCheck { position: dec!(15), ..ctx() })),
            Err(RiskReject::PositionLimit { .. })
        ));
        assert!(matches!(
            r.check_order(&o, &OrderCheck { gross_other: Ok(dec!(2600)), ..ctx() }),
            Err(RiskReject::GrossLimit { .. })
        ));
    }

    #[test]
    fn unpriced_exposure_blocks_new_risk_but_not_reductions() {
        let mut r = RiskEngine::new(cfg());
        let c = OrderCheck { position: dec!(1), gross_other: Err("ETH".into()), ..ctx() };
        assert_eq!(
            r.check_order(&order(Side::Buy, dec!(99.9), dec!(1)), &c),
            Err(RiskReject::UnpricedExposure { coin: "ETH".into() })
        );
        let close = OrderIntent { reduce_only: true, ..order(Side::Sell, dec!(100.1), dec!(1)) };
        assert_eq!(r.check_order(&close, &c), Ok(()));
    }

    #[test]
    fn adverse_funding_blocks_only_the_paying_side() {
        let mut r = RiskEngine::new(cfg());
        // −0.285%/h ≈ −2497% APR: shorts pay, longs receive.
        let c = OrderCheck { funding_rate: Some(dec!(-0.002851)), ..ctx() };
        assert!(matches!(
            r.check_order(&order(Side::Sell, dec!(100.1), dec!(1)), &c),
            Err(RiskReject::AdverseFunding { .. })
        ));
        assert_eq!(r.check_order(&order(Side::Buy, dec!(99.9), dec!(1)), &c), Ok(()));
        // Covering an existing short shrinks it: allowed even though shorts pay.
        let short = OrderCheck { position: dec!(-5), ..c.clone() };
        assert_eq!(r.check_order(&order(Side::Buy, dec!(99.9), dec!(1)), &short), Ok(()));
        // Flipping a long into an equal short does not grow |position| but opens the paying side.
        let long = OrderCheck { position: dec!(1), ..c };
        assert!(matches!(
            r.check_order(&order(Side::Sell, dec!(100.1), dec!(2)), &long),
            Err(RiskReject::AdverseFunding { .. })
        ));
    }

    #[test]
    fn kill_switch_on_daily_loss_allows_only_reduce_only() {
        let mut r = RiskEngine::new(cfg());
        let day = 20_000 * 86_400_000;
        assert_eq!(r.on_account(dec!(10000), day), None);
        assert_eq!(r.on_account(dec!(9800), day + 1), None);
        let reason = r.on_account(dec!(9690), day + 2).unwrap();
        assert!(reason.contains("daily loss"));
        assert_eq!(r.on_account(dec!(9000), day + 3), None, "reported once");

        let c = OrderCheck {
            now: day + 4,
            quote: Some(Quote { bid: dec!(99.9), ask: dec!(100.1), recv_ms: day + 4 }),
            ..ctx()
        };
        assert!(matches!(r.check_order(&order(Side::Buy, dec!(100), dec!(1)), &c), Err(RiskReject::Killed(_))));
        let mut flatten = order(Side::Sell, dec!(100), dec!(1));
        flatten.reduce_only = true;
        assert_eq!(r.check_order(&flatten, &c), Ok(()));
    }

    #[test]
    fn drawdown_from_peak_and_daily_reset() {
        let mut r = RiskEngine::new(cfg());
        let d0 = 20_000 * 86_400_000;
        r.on_account(dec!(10000), d0);
        r.on_account(dec!(9750), d0 + 1); // −2.5% today
        // Next day: day open resets to 9750, so −2% today is fine, but peak 10000 → −4% overall.
        assert_eq!(r.on_account(dec!(9555), d0 + 86_400_000), None);
        assert!(r.on_account(dec!(8990), d0 + 86_400_001).is_some(), "drawdown > 10% from peak or daily > 3%");
    }
}
