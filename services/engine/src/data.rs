//! Historical data over REST: candles and funding, paginated.

use anyhow::Result;
use hl_client::InfoClient;
use hl_client::types::info::Candle;
use hl_strategy::Bar;
use hl_strategy::backtest::FundingPoint;

/// `candleSnapshot` returns at most this many bars per call.
const CANDLES_PER_CALL: u64 = 5_000;
const MAX_ATTEMPTS: u32 = 5;

/// Retry rate-limited (429) and transient (5xx / network) errors with exponential backoff.
async fn retry<T, F, Fut>(what: &str, mut f: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = hl_client::Result<T>>,
{
    let mut delay = std::time::Duration::from_secs(2);
    for attempt in 1.. {
        match f().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                let transient = match &e {
                    hl_client::Error::Api { status, .. } => *status == 429 || *status >= 500,
                    hl_client::Error::Http(_) => true,
                    _ => false,
                };
                if !transient || attempt >= MAX_ATTEMPTS {
                    return Err(e.into());
                }
                tracing::warn!(what, attempt, error = %e, ?delay, "request failed; retrying");
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
        }
    }
    unreachable!()
}

pub fn to_bar(c: &Candle) -> Bar {
    Bar {
        open_time: c.open_time,
        close_time: c.close_time,
        open: c.open,
        high: c.high,
        low: c.low,
        close: c.close,
        volume: c.volume,
    }
}

/// Bars with `open_time` in `[start, end)`, oldest first, de-duplicated.
pub async fn fetch_bars(info: &InfoClient, coin: &str, interval: &str, start: u64, end: u64) -> Result<Vec<Bar>> {
    let step = hl_strategy::bar::interval_ms(interval).ok_or_else(|| anyhow::anyhow!("bad interval {interval}"))?;
    let mut out: Vec<Bar> = Vec::new();
    let mut from = start;
    while from < end {
        let to = end.min(from + step * CANDLES_PER_CALL);
        let batch = retry("candles", || info.candles(coin, interval, from, to)).await?;
        for c in &batch {
            if c.open_time >= from && c.open_time < end && out.last().is_none_or(|b| c.open_time > b.open_time) {
                out.push(to_bar(c));
            }
        }
        from = to;
    }
    Ok(out)
}

/// Hourly funding rates in `[start, end)`, oldest first.
pub async fn fetch_funding(info: &InfoClient, coin: &str, start: u64, end: u64) -> Result<Vec<FundingPoint>> {
    let mut out: Vec<FundingPoint> = Vec::new();
    let mut from = start;
    loop {
        let batch = retry("fundingHistory", || info.funding_history(coin, from, Some(end))).await?;
        let Some(last) = batch.last().map(|r| r.time) else { break };
        for r in &batch {
            if r.time < end && out.last().is_none_or(|p| r.time > p.time) {
                out.push(FundingPoint { time: r.time, rate: r.funding_rate });
            }
        }
        if last < from || last >= end {
            break;
        }
        from = last + 1;
    }
    Ok(out)
}
