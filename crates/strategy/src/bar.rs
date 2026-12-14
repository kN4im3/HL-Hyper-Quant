use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

/// One OHLCV bar. Times are UTC milliseconds; `close_time` is the last millisecond of the bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bar {
    pub open_time: u64,
    pub close_time: u64,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: Decimal,
}

impl Bar {
    /// A bar is closed once `now` is past its last millisecond.
    pub fn is_closed(&self, now_ms: u64) -> bool {
        now_ms > self.close_time
    }
}

/// Parse an interval such as `1m`, `15m`, `1h`, `4h`, `1d` into milliseconds.
pub fn interval_ms(interval: &str) -> Option<u64> {
    let (num, unit) = interval.split_at(interval.len().checked_sub(1)?);
    let n: u64 = num.parse().ok()?;
    let unit_ms = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 7 * 86_400_000,
        _ => return None,
    };
    (n > 0).then_some(n * unit_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals() {
        assert_eq!(interval_ms("1m"), Some(60_000));
        assert_eq!(interval_ms("4h"), Some(14_400_000));
        assert_eq!(interval_ms("1d"), Some(86_400_000));
        assert_eq!(interval_ms("0m"), None);
        assert_eq!(interval_ms("1M"), None);
        assert_eq!(interval_ms(""), None);
    }
}
