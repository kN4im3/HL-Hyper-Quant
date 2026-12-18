-- Tables for recorded market data. `{db}` is replaced with the configured database.
-- Times are UTC milliseconds. `time` is the exchange timestamp where the message carries one,
-- `recv_time` is when the recorder received it (latency and gap analysis).
-- Inserts carry a deduplication token, so a retried batch that had in fact been written is not stored twice.

CREATE DATABASE IF NOT EXISTS {db};

-- Trades. After a reconnect the exchange re-sends recent trades; ReplacingMergeTree collapses
-- them on (coin, time, tid). Query with FINAL for exact counts.
CREATE TABLE IF NOT EXISTS {db}.trades
(
    coin      LowCardinality(String),
    dex       LowCardinality(String),
    time      DateTime64(3, 'UTC'),
    px        Decimal64(8),
    sz        Decimal64(8),
    side      Enum8('B' = 1, 'A' = 2),
    tid       UInt64,
    hash      String,
    recv_time DateTime64(3, 'UTC')
)
ENGINE = ReplacingMergeTree
PARTITION BY toYYYYMM(time)
ORDER BY (coin, time, tid)
SETTINGS non_replicated_deduplication_window = 1000;

-- Full L2 snapshots as pushed by the l2Book channel (best level first).
CREATE TABLE IF NOT EXISTS {db}.book_snapshots
(
    coin      LowCardinality(String),
    dex       LowCardinality(String),
    time      DateTime64(3, 'UTC'),
    recv_time DateTime64(3, 'UTC'),
    bid_px    Array(Decimal64(8)),
    bid_sz    Array(Decimal64(8)),
    bid_n     Array(UInt32),
    ask_px    Array(Decimal64(8)),
    ask_sz    Array(Decimal64(8)),
    ask_n     Array(UInt32)
)
ENGINE = MergeTree
PARTITION BY toYYYYMMDD(time)
ORDER BY (coin, time)
SETTINGS non_replicated_deduplication_window = 1000;

-- Best bid / offer updates.
CREATE TABLE IF NOT EXISTS {db}.bbo
(
    coin      LowCardinality(String),
    dex       LowCardinality(String),
    time      DateTime64(3, 'UTC'),
    recv_time DateTime64(3, 'UTC'),
    bid_px    Nullable(Decimal64(8)),
    bid_sz    Nullable(Decimal64(8)),
    ask_px    Nullable(Decimal64(8)),
    ask_sz    Nullable(Decimal64(8))
)
ENGINE = MergeTree
PARTITION BY toYYYYMM(time)
ORDER BY (coin, time)
SETTINGS non_replicated_deduplication_window = 1000;

-- Mark / oracle / funding / open interest. `source` = 'ws' (activeAssetCtx push for recorded
-- coins) or 'poll' (periodic metaAndAssetCtxs snapshot of every market on a DEX).
-- `funding` is the current hourly rate. Contexts carry no exchange time, so `time` = receive time.
CREATE TABLE IF NOT EXISTS {db}.asset_ctx
(
    coin          LowCardinality(String),
    dex           LowCardinality(String),
    time          DateTime64(3, 'UTC'),
    source        Enum8('ws' = 1, 'poll' = 2),
    mark_px       Decimal64(8),
    oracle_px     Decimal64(8),
    mid_px        Nullable(Decimal64(8)),
    funding       Decimal64(12),
    premium       Nullable(Decimal64(12)),
    open_interest Decimal128(8),
    day_ntl_vlm   Decimal128(8),
    prev_day_px   Decimal64(8),
    impact_bid_px Nullable(Decimal64(8)),
    impact_ask_px Nullable(Decimal64(8))
)
ENGINE = MergeTree
PARTITION BY toYYYYMM(time)
ORDER BY (coin, source, time)
SETTINGS non_replicated_deduplication_window = 1000;

-- Recorder lifecycle and connection events, to find gaps in the data.
-- `seq` increases within one recorder process and orders events that share a millisecond.
CREATE TABLE IF NOT EXISTS {db}.recorder_events
(
    time   DateTime64(3, 'UTC'),
    seq    UInt64,
    kind   LowCardinality(String),
    conn   String,
    detail String
)
ENGINE = MergeTree
PARTITION BY toYYYYMM(time)
ORDER BY (time, seq);
