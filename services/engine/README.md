# hl-engine：策略引擎（P1）

把「策略信号」变成「交易所上的真实持仓」，并保证出错时不失控。

```
K 线（REST，收盘后 3 秒拉取）──► 策略（唐奇安）──► 目标敞口 [-1, 1]
                                                   │  × notional ÷ 价格
                                                   ▼
BBO / 资金费（WebSocket）──────────────────► 目标持仓（币数量）
                                                   │
                                     执行器：先挂 post-only，超时再 IOC 吃单
                                                   │
                                     风控：每笔订单检查，账户级熔断
                                                   │
                                     交易所（live）或 模拟撮合（paper）
                                                   │
成交 / 订单状态（WebSocket 或模拟器推送）──► OMS：订单状态机、持仓
                                                   │
每 30 秒对账（交易所快照为准）◄─────────────────────┘
```

## 和「拉 K 线 + 指标直接下单」的区别

| 环节 | 常见做法 | 这里 |
|---|---|---|
| 信号 | 指标金叉就 `market buy` | 策略只输出**目标敞口**，不碰订单 |
| 下单 | 市价单 | 先挂在买一/卖一（post-only，吃 maker 费率），`passive_timeout_ms` 后仍未成交才用限价 IOC 吃单，滑点上限 `max_cross_slippage_bps`；反手（多翻空）分两步：先 reduce-only 平仓，再开反向仓 |
| 持仓 | 本地变量累加 | 只由成交回报驱动，按成交 id 去重；交易所已报告、成交消息未到的部分也计入，避免重复下单 |
| 出错 | 网络超时就重下 | 超时的订单标记为「结果未知」，等对账确认，不会重复开仓；撤单成功的回报不说撤之前成交了多少，所以撤单后该单的剩余量继续占额度、该币种暂停下单，直到订单推送给出成交量或下次对账 |
| 对账 | 无 | 每 30 秒拿交易所快照比对：订单丢失、孤儿单（带本引擎标记的单自动撤销，手工单不动）、持仓不一致（连续两次不一致才采纳交易所数值，避免把在途消息误判为错误；不一致期间该币种暂停下单，风控按两边较大的仓位算，等成交消息到达或下次对账采纳后恢复，避免断线期间已成交的单被重复下） |
| 风控 | 无 | 单笔金额、单币持仓、总敞口、价格偏离、行情过期、下单频率、逆向资金费过高；日亏损 / 回撤超限触发熔断。总敞口按**整个账户**算：手动开的仓、已从配置里删掉的品种、不归本引擎管的挂单（手动单、其他程序的单，按全部成交的最坏情况）都计入（按交易所快照里的标记价估值，挂单没有标记价时按挂单价），估不出价值时只允许减仓 |
| 宕机 | 挂单留在盘口 | 死人开关（`scheduleCancel`）：每 20 秒续期，引擎挂了最多 90 秒后交易所自动撤掉所有挂单 |
| 重启 | 从零开始 | 先撤掉上次遗留的本引擎挂单，确认撤干净才开始交易（撤不掉就拒绝启动）；读取交易所持仓接着跑；用最近 `history_bars`（默认 1000）根 K 线回放策略，恢复重启前的多空方向，不会因为预热太短把还没到出场条件的仓位平掉。回放后策略若正处于趋势中：账户已有同方向持仓就接着持有（重启）；没有就等策略的下一个信号再进场，不半路追趋势（`enter_mid_trend = true` 可改为立即跟上） |

## 命令

```bash
cp services/engine/engine.example.toml engine.toml   # engine.toml 已在 .gitignore
cargo run --release -p hl-engine -- check -c engine.toml
cargo run --release -p hl-engine -- run -c engine.toml            # 按配置的 mode 运行
cargo run --release -p hl-engine -- alert-test                    # 给 Telegram 发一条测试告警
cargo run --release -p hl-engine -- backtest --coin BTC --interval 4h --days 365
cargo run --release -p hl-engine -- backtest --coin xyz:NVDA --interval 1h --days 180 --trades
```

### paper 模式（默认）

真实主网行情 + 本地模拟撮合，不需要任何私钥。模拟器规则：

- post-only 单如果会立即成交则被拒（和交易所一致）；挂着的单要等对手价**穿过**挂单价才成交（只是碰到不算，因为不知道排队位置，偏保守）。
- IOC 按当前买一/卖一成交，不模拟深度，所以 paper 的下单金额要远小于盘口。
- 手续费按 `[paper]` 的 maker / taker 费率；资金费每小时按最新资金费率和标记价收取。

### live 模式

- `HL_SECRET_KEY`：**Agent（API）私钥**，不是主钱包私钥（用 `hl approve-agent` 生成，见根目录 README）。
- `HL_ACCOUNT_ADDRESS`：主账户地址（Agent 只负责签名，持仓在主账户上）。子账户 / vault 用 `HL_VAULT_ADDRESS`。
- 主网实盘必须加 `--confirm-mainnet`，否则拒绝启动。
- 建议先在测试网（`network = "testnet"`）跑通，再用小 `notional` 上主网。

### 停止与熔断

- `Ctrl-C` / `SIGTERM`：撤掉本引擎所有挂单、清除死人开关后退出，**持仓保留**（下次启动会接管）。
- 熔断（日亏损、回撤，或在 `state_dir` 下创建 `KILL` 文件）：不再开新仓，按 `kill_policy` 处理：`flatten` 用 reduce-only 单平掉所有持仓，`cancel_only` 只撤单、此后不再下任何单（撤单途中成交的部分也保留，不会反向平掉）。熔断后需要人工重启才恢复。
- 亏损按「权益 − 启动以来的净转入」算：每次对账都读交易所的出入金流水（`userNonFundingLedgerUpdates`），入金、提币、划转（现货 ↔ 合约、HIP-3 DEX 之间、子账户、转账、vault 存取）都不算盈亏。提走一部分资金后，百分比按剩下的资金算。强平算亏损。
- 权益和流水是分开读的，可能差一轮（流水已到、余额还没变，或反过来），所以**连续两次对账都超限**才熔断（默认对账间隔 30 秒），峰值也只按连续两次都达到的水平更新。代价是真实亏损的熔断晚一轮。
- 流水读不到时这一轮不判断亏损（否则一笔不知道的提币会被当成亏损而误平仓），连续 3 轮读不到账户会告警。遇到不认识的流水类型（例如 vault 分润）会告警，它造成的余额变化会被当成盈亏。权益只算合约账户（主 DEX 加配置里的 HIP-3 DEX）的 account value；如果账户开了「统一账户」让现货余额直接当保证金，现货侧的变化不在这个口径里。

```bash
touch var/engine/KILL     # 紧急停止开新仓并平仓
```

### 告警（Telegram）

在 `engine.toml` 里设 `[alerts] telegram = true`，`.env` 里填 `HL_TELEGRAM_BOT_TOKEN` 和 `HL_TELEGRAM_CHAT_ID`（获取方法见 `.env.example`），先用 `alert-test` 命令确认能收到。

| 级别 | 什么时候 |
|---|---|
| 🚨 | 熔断触发；引擎因错误退出（包括启动失败）；关停后仍有挂单没撤掉 |
| ⚠️ | 风控拒单、交易所拒单（post-only 正常被拒除外）、下单 / 撤单请求失败；对账接管了交易所的持仓、发现未知挂单或挂单消失；死人开关续期失败；连续 3 轮读不到账户；行情 WebSocket 断开超过 60 秒；不认识的流水类型 |
| ℹ️ | 启动、停止；检测到出入金；上述故障恢复 |

同一种告警（同一类型、同一币种）`min_interval_secs`（默认 300 秒）内只发一次，期间重复的次数附在下一条里；🚨 不受限制。发送失败会重试（含 Telegram 的限流等待），bot token 不会出现在日志里。没开告警时 live 模式启动会提示。

## 审计日志

`state_dir/audit.jsonl`，每行一个事件，崩溃也不丢：`start`、`bar`、`target`、`place`、`place_result`、`cancel`、`cancel_result`、`order_update`、`fill`、`risk_reject`、`reconcile`（仅在发现差异时）、`transfer`、`kill`、`stop`。

```bash
grep '"kind":"fill"' var/engine/audit.jsonl | jq -c '{ts, coin, side, px, sz, fee, crossed}'
```

## 实测记录

**回测**（主网历史，notional $1000，taker 4.5bp + 2bp 滑点，含资金费；`candleSnapshot` 只提供最近 5000 根 K 线，所以 1h 最多约 208 天）：

| 标的 | 周期 | 区间 | 交易次数 | 价格盈亏 | 手续费 | 资金费 | 净盈亏 | 同期持有 |
|---|---|---|---|---|---|---|---|---|
| BTC | 1h | 180 天 | 209 | +63 | 114 | 0 | **−51** | −28.9% |
| ETH | 1h | 208 天 | 219 | +298 | 116 | 6 | **+176** | −31.6% |
| xyz:NVDA | 1h | 180 天 | 219 | +277 | 115 | 5 | **+156** | −38.5% |
| BTC | 4h | 365 天 | 114 | −257 | 59 | −1 | **−315** | −46.7% |
| ETH | 4h | 365 天 | 101 | −38 | 53 | 9 | **−100** | −52.4% |
| xyz:NVDA | 4h | 365 天 | 110 | −90 | 57 | 2 | **−150** | −26.3% |

结论：默认参数的唐奇安在这些标的上基本是**盈亏平衡附近**，手续费吃掉了大部分价格收益。P1 用它是为了验证整条交易链路，不是为了赚钱；真正的 alpha 留给 P2 之后的资金费 / 基差类策略。

**paper 实跑**（主网实时行情，1 分钟 K 线、通道 10/5，BTC + xyz:NVDA，7 分钟）：预热 → 启动 → post-only 挂单成交 → 信号翻转 → 撤单重挂（盘口移动）→ 超时后 IOC 吃单 → 正常退出；期间约 14 次对账全部无差异。实跑中发现并修复了两个问题：

1. REST 刷新盘口期间排队的旧 WebSocket 报价会覆盖新报价 → 现在按交易所时间戳丢弃更旧的报价。
2. 模拟器用「下单前就已经在队列里的报价」撮合了刚挂的单，导致下单后几十微秒就成交（过于乐观）→ 现在只有交易所时间戳不早于下单时间的报价才能让挂单成交。修复后再跑 5 分钟，挂单要等几秒、行情真正穿过才成交。

## 代码位置

| 内容 | 位置 |
|---|---|
| 策略接口、唐奇安、回测器 | `crates/strategy` |
| 订单状态机、持仓、对账 | `crates/oms/src/oms.rs` |
| 风控 | `crates/oms/src/risk.rs` |
| 执行器（目标持仓 → 订单） | `crates/oms/src/executor.rs` |
| 交易所接口、Hyperliquid 实现 | `crates/oms/src/exchange.rs` |
| 模拟撮合 | `crates/oms/src/sim.rs` |
| 引擎核心（无 IO，测试可逐步驱动） | `services/engine/src/engine.rs` |
| 主循环（WebSocket、REST、定时器） | `services/engine/src/runner.rs` |
| 端到端测试（突破入场 → 成交 → 对账 → 出场 / 熔断 / 超时吃单 / 重启接管） | `services/engine/tests/paper.rs` |
