//! Donchian channel breakout (Turtle style).
//!
//! - Enter long when the close breaks **above** the highest high of the previous `entry_period` bars;
//!   enter short (if allowed) when it breaks **below** the lowest low.
//! - Exit a long when the close falls below the lowest low of the previous `exit_period` bars;
//!   exit a short when it rises above the highest high.
//! - Channels use only bars *before* the current one, so there is no look-ahead.

use std::collections::VecDeque;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{Bar, Strategy};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DonchianConfig {
    pub entry_period: usize,
    pub exit_period: usize,
    pub allow_short: bool,
}

impl Default for DonchianConfig {
    fn default() -> Self {
        Self { entry_period: 20, exit_period: 10, allow_short: true }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Long,
    Short,
    Flat,
}

impl Direction {
    pub fn exposure(self) -> Decimal {
        match self {
            Direction::Long => Decimal::ONE,
            Direction::Short => Decimal::NEGATIVE_ONE,
            Direction::Flat => Decimal::ZERO,
        }
    }
}

/// Channel levels computed from the bars before the latest one (for logging and dashboards).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Channels {
    pub entry_high: Decimal,
    pub entry_low: Decimal,
    pub exit_high: Decimal,
    pub exit_low: Decimal,
}

#[derive(Debug, Clone)]
pub struct Donchian {
    name: String,
    cfg: DonchianConfig,
    /// The most recent `max(entry, exit)` bars, oldest first, excluding none.
    bars: VecDeque<Bar>,
    dir: Direction,
    last_channels: Option<Channels>,
}

impl Donchian {
    pub fn new(name: impl Into<String>, cfg: DonchianConfig) -> Self {
        assert!(cfg.entry_period > 0 && cfg.exit_period > 0, "Donchian periods must be > 0");
        Self { name: name.into(), cfg, bars: VecDeque::new(), dir: Direction::Flat, last_channels: None }
    }

    pub fn direction(&self) -> Direction {
        self.dir
    }

    /// Channels that were used to evaluate the most recent bar.
    pub fn channels(&self) -> Option<Channels> {
        self.last_channels
    }

    fn lookback(&self) -> usize {
        self.cfg.entry_period.max(self.cfg.exit_period)
    }

    fn extremes(&self, n: usize) -> (Decimal, Decimal) {
        let recent = self.bars.iter().rev().take(n);
        recent.fold((Decimal::MIN, Decimal::MAX), |(hi, lo), b| (hi.max(b.high), lo.min(b.low)))
    }
}

impl Strategy for Donchian {
    fn name(&self) -> &str {
        &self.name
    }

    fn on_bar(&mut self, bar: &Bar) -> Decimal {
        if self.bars.back().is_some_and(|last| bar.open_time <= last.open_time) {
            return self.exposure(); // duplicate or out-of-order bar
        }
        if self.bars.len() >= self.lookback() {
            let (entry_high, entry_low) = self.extremes(self.cfg.entry_period);
            let (exit_high, exit_low) = self.extremes(self.cfg.exit_period);
            self.last_channels = Some(Channels { entry_high, entry_low, exit_high, exit_low });

            match self.dir {
                Direction::Long if bar.close < exit_low => self.dir = Direction::Flat,
                Direction::Short if bar.close > exit_high => self.dir = Direction::Flat,
                _ => {}
            }
            if self.dir == Direction::Flat {
                if bar.close > entry_high {
                    self.dir = Direction::Long;
                } else if self.cfg.allow_short && bar.close < entry_low {
                    self.dir = Direction::Short;
                }
            }
        }
        self.bars.push_back(*bar);
        while self.bars.len() > self.lookback() {
            self.bars.pop_front();
        }
        self.exposure()
    }

    fn exposure(&self) -> Decimal {
        self.dir.exposure()
    }

    fn warmup_bars(&self) -> usize {
        self.lookback()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    /// Bars with high = close + 1, low = close - 1, one per hour.
    pub fn bars(closes: &[i64]) -> Vec<Bar> {
        closes
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                let c = Decimal::from(c);
                let t = i as u64 * 3_600_000;
                Bar {
                    open_time: t,
                    close_time: t + 3_599_999,
                    open: c,
                    high: c + Decimal::ONE,
                    low: c - Decimal::ONE,
                    close: c,
                    volume: dec!(1),
                }
            })
            .collect()
    }

    #[test]
    fn direction_depends_on_history_beyond_the_lookback() {
        let cfg = DonchianConfig { entry_period: 5, exit_period: 3, allow_short: true };
        // Breakout to 110, then a long sideways stretch that never triggers the exit.
        let mut closes = vec![100; 6];
        closes.extend(std::iter::repeat_n(110, 30));
        let all = bars(&closes);

        let mut full = Donchian::new("t", cfg);
        let replayed = all.iter().map(|b| full.on_bar(b)).last().unwrap();
        assert_eq!(replayed, dec!(1), "replaying from before the entry restores the long");

        // Only the last lookback + 5 bars (the old warmup): the entry is out of sight.
        let mut short = Donchian::new("t", cfg);
        let warm = all[all.len() - (short.warmup_bars() + 5)..].iter().map(|b| short.on_bar(b)).last().unwrap();
        assert_eq!(warm, dec!(0), "a short warmup comes back flat and would close the position");
    }

    fn run(cfg: DonchianConfig, closes: &[i64]) -> Vec<Direction> {
        let mut s = Donchian::new("t", cfg);
        bars(closes)
            .iter()
            .map(|b| {
                s.on_bar(b);
                s.direction()
            })
            .collect()
    }

    const CFG: DonchianConfig = DonchianConfig { entry_period: 3, exit_period: 2, allow_short: true };

    #[test]
    fn breakout_long_then_exit() {
        use Direction::*;
        // Warm-up 3 bars at 100; 105 breaks the 3-bar high (101) → long.
        // 105 at the end is below the 2-bar exit low (106) but above the 3-bar entry low (104) → flat.
        let d = run(CFG, &[100, 100, 100, 105, 108, 107, 105]);
        assert_eq!(d, vec![Flat, Flat, Flat, Long, Long, Long, Flat]);
    }

    #[test]
    fn breakout_short_and_no_short_when_disabled() {
        use Direction::*;
        assert_eq!(run(CFG, &[100, 100, 100, 95]), vec![Flat, Flat, Flat, Short]);
        let long_only = DonchianConfig { allow_short: false, ..CFG };
        assert_eq!(run(long_only, &[100, 100, 100, 95]), vec![Flat, Flat, Flat, Flat]);
    }

    #[test]
    fn reversal_exits_then_enters_on_same_bar() {
        use Direction::*;
        // Long at 105; a crash to 90 is below both the exit low and the entry low → short.
        assert_eq!(run(CFG, &[100, 100, 100, 105, 90]), vec![Flat, Flat, Flat, Long, Short]);
    }

    #[test]
    fn ignores_duplicate_and_old_bars() {
        let b = bars(&[100, 100, 100, 105]);
        let mut s = Donchian::new("t", CFG);
        for x in &b {
            s.on_bar(x);
        }
        assert_eq!(s.direction(), Direction::Long);
        // Re-feeding an old bar with a low close must not change anything.
        let mut old = b[1];
        old.close = dec!(50);
        s.on_bar(&old);
        assert_eq!(s.direction(), Direction::Long);
        assert_eq!(s.warmup_bars(), 3);
    }
}
