# hl-recorder

把 Hyperliquid 行情（主站 + HIP-3，如 trade.xyz 美股永续）持续写入 ClickHouse，作为回测和研究的数据底座。

## 运行

```bash
CLICKHOUSE_PASSWORD=<密码> docker compose -f deploy/docker-compose.yml up -d
```

```bash
cp services/recorder/recorder.example.toml recorder.toml
```

```bash
cargo run --release -p hl-recorder -- -c recorder.toml --plan
```

```bash
CLICKHOUSE_PASSWORD=<密码> cargo run --release -p hl-recorder -- -c recorder.toml
```

- `--plan` 只打印将要订阅的内容，不连 ClickHouse。
- 启动时自动建库建表（`src/schema.sql`）。
- `Ctrl-C` / `SIGTERM` 会关闭 WebSocket 并把缓冲区写完再退出。
- 选币（`top_by_volume`）只在启动时计算一次，建议每天重启一次（systemd timer / cron）以纳入新上市的合约。

## 录什么

| 表 | 来源 | 内容 |
|---|---|---|
| `trades` | WS `trades` | 逐笔成交。重连后交易所会重发最近成交，ReplacingMergeTree 按 `(coin, time, tid)` 去重，精确统计用 `FINAL` |
| `book_snapshots` | WS `l2Book` | 每次推送的完整盘口（默认每边 20 档），价格/数量/订单数三个数组 |
| `bbo` | WS `bbo` | 最优买卖价，更新频率最高 |
| `asset_ctx` | WS `activeAssetCtx`（`source='ws'`）+ 定时 `metaAndAssetCtxs`（`source='poll'`，覆盖 DEX 上**全部**合约） | 标记价、预言机价、中间价、每小时资金费、premium、持仓量、24h 成交额、冲击价 |
| `recorder_events` | 录制器自身 | start / stop / connected / disconnected / poll_error，用于找数据缺口 |

所有时间是 UTC 毫秒（`DateTime64(3)`）。`time` 是交易所时间戳（asset_ctx 没有交易所时间，用接收时间），`recv_time` 是本地接收时间，可用于延迟分析。

## 可靠性

- 每张表一个批量写入器：满 `batch_rows` 行或每 `flush_interval_ms` 写一次。
- ClickHouse 不可用时数据留在内存并指数退避重试，每张表最多 `max_buffer_rows` 行，超出丢弃最旧的并计数（日志 `dropped`）。
- 重试使用同一个 `insert_deduplication_token`，"其实已经写入但超时" 的批次不会重复。
- WebSocket 断线自动重连并重新订阅；断线区间可在 `recorder_events` 里查到。
- `metaAndAssetCtxs` 轮询遇到 HTTP 429 会指数退避（最长 5 分钟）。
- 每 60 秒打印一次各表 received / written / dropped / insert_errors。

## 实测（2026-12，沙箱共享出口 IP）

- 180~240 个订阅（主站 + xyz 各约 30 个合约 × 4 个频道），压缩后约 **1 GB/天**（按 2 分钟样本外推，偏保守）。
- 从共享 IP 连接时，交易所的 `l2Book` 推送约每 **18 秒**一次（单个订阅也一样），而 `bbo` 每秒数次，`trades` 实时（延迟约 0.4 秒）。部署到自己的服务器后请用 `hl watch BTC --channel book` 确认实际频率；如果恢复到每个区块推送，`book_snapshots` 会增长约 30 倍（约 5~6 GB/天）。
- 同样的共享 IP 上偶尔遇到 `/info` 的 429 限流。

## 常用查询

```sql
-- 各合约最近 1 小时平均价差（bps）
SELECT coin, count() AS n,
       round(avg(toFloat64(ask_px - bid_px) / toFloat64((ask_px + bid_px) / 2)) * 1e4, 2) AS spread_bps
FROM hl.bbo
WHERE recv_time > now() - INTERVAL 1 HOUR AND bid_px IS NOT NULL AND ask_px IS NOT NULL
GROUP BY coin ORDER BY n DESC;

-- 美股永续相对预言机的基差与年化资金费（每分钟）
SELECT coin, toStartOfMinute(time) AS t,
       round(avg(toFloat64(mark_px - oracle_px) / toFloat64(oracle_px)) * 1e4, 1) AS basis_bps,
       round(avg(toFloat64(funding)) * 24 * 365 * 100, 1) AS funding_apr_pct
FROM hl.asset_ctx
WHERE dex = 'xyz' AND source = 'poll'
GROUP BY coin, t ORDER BY coin, t;

-- 1 分钟 K 线（去重后的成交）
SELECT coin, toStartOfMinute(time) AS t,
       argMin(px, time) AS open, max(px) AS high, min(px) AS low, argMax(px, time) AS close,
       sum(sz) AS volume
FROM hl.trades FINAL
GROUP BY coin, t ORDER BY coin, t;

-- 数据缺口：断线记录
SELECT time, conn, detail FROM hl.recorder_events WHERE kind = 'disconnected' ORDER BY time, seq;
```

## 测试

```bash
cargo test -p hl-recorder
```

```bash
HL_TEST_CLICKHOUSE_URL=http://127.0.0.1:8123 HL_TEST_CLICKHOUSE_PASSWORD=<密码> cargo test -p hl-recorder --test clickhouse
```

集成测试用临时数据库，结束后删除；CI 会起 ClickHouse 服务容器跑这组测试。
