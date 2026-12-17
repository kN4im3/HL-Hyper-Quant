# HL-Hyper-Quant 设计方案

> 基于 Hyperliquid 的「加密货币 + 美股永续合约」量化交易平台
> 版本：v0.1（方案阶段）· 2026-12

---

## 0. 一句话定位

在 Hyperliquid 上同时交易**原生加密永续（BTC/ETH/SOL/HYPE…）**和 **HIP-3 美股/指数永续（如 `xyz:NVDA`、`xyz:TSLA`、`xyz:XYZ100`）**，
利用「美股永续 7×24 小时交易，但标的只在美股开盘时段有真实价格」这一结构性错配，以及加密市场的资金费率/趋势特征获取收益。

---

## 1. 先把 Hyperliquid 的关键事实摆清楚（决定架构和策略）

| 项目 | 说明 | 对设计的影响 |
|---|---|---|
| 交易所形态 | 链上 CLOB（HyperCore），全订单簿、链上撮合 | 可以做真正的限价/做市，不是 AMM |
| API | REST：`/info`（查询）、`/exchange`（下单，需 EIP-712 签名）；WebSocket：`/ws` 订阅 `l2Book` / `trades` / `bbo` / `userFills` / `orderUpdates` 等 | 行情走 WS，下单可走 WS `post` 或 REST |
| 测试网 | `api.hyperliquid-testnet.xyz` | 所有策略先跑测试网 |
| API 钱包（Agent Wallet） | 主钱包授权的子密钥，**能交易不能提币** | 生产环境只把 Agent 私钥放到服务器，主私钥离线 |
| 子账户（Sub-account） | 同一主账户下可开多个子账户 | **一个策略一个子账户**，保证金和风险隔离、PnL 归因清晰 |
| 订单类型 | Limit（GTC / IOC / **ALO=Post-only**）、触发单（TP/SL）、reduce-only、批量下单/撤单、`cloid` 客户端订单号、`modify` | OMS 以 `cloid` 为主键做幂等 |
| Dead-man switch | `scheduleCancel`：到点未续期则全撤；时间至少在 5 秒后，**每天最多触发 10 次**（UTC 0 点重置） | 进程挂掉时自动撤单，必须启用；引擎持续把截止时间往后推，真正触发说明出了故障，需要告警 |
| 限频 | IP 维度权重限制 + **地址维度按累计成交额放开**的请求额度 | 做市/高频需要预算请求数；批量接口优先 |
| 资金费 | **每小时**结算 | 资金费套利、持仓成本计算都按小时 |
| HIP-3 | 第三方 builder 部署的永续 DEX。资产名带前缀，如 `xyz:NVDA`；`meta` / `metaAndAssetCtxs` / `clearinghouseState` 需带 `dex` 参数（每个 HIP-3 DEX 有独立的保证金账户）；asset id = `100000 + perp_dex_index*10000 + index_in_meta`（`perp_dex_index` 为 `perpDexs` 列表中的位置，0 是主站，所以第一个 HIP-3 DEX 从 110000 开始） | 资产元数据模块需同时支持主站 DEX 与 HIP-3 DEX |
| HIP-3 价格 | 由 deployer 的预言机给出；美股休市时价格由预言机/内部机制决定（机制各 DEX 不同，且仍较新） | **核心 alpha 来源，也是核心风险来源** |
| HIP-3 费率 | 一般约为主站永续的 2 倍（taker 约 7–9 bps 量级），部分市场处于 Growth Mode 时费率大幅降低 | 策略可行性必须按**实际费率**回测；做市优先选 Growth Mode 市场 |
| 机房 | 官方 API 节点在东京，社区普遍选 AWS `ap-northeast-1` | 交易引擎部署东京 |

> ⚠️ 上表中费率、限频、HIP-3 预言机规则变化较快，开发时以官方文档和 `/info` 实时返回为准，**不要把这些数写死在代码里**，统一从配置/接口加载。

---

## 2. 技术栈选型

### 2.1 总体原则
- **研究用 Python，交易用 Rust**：研究追求迭代速度，实盘追求正确性、低延迟和稳定性。
- **同一份策略逻辑跑回测和实盘**（事件驱动接口一致），避免“回测一套、实盘一套”导致的偏差。
- 前期**模块化单体**，不上微服务；进程边界只按“故障隔离”切，不按“代码模块”切。

### 2.2 选型清单

| 层 | 推荐 | 备选 | 理由 |
|---|---|---|---|
| 交易引擎（行情/策略/风控/OMS/网关） | **Rust**（tokio、tokio-tungstenite、reqwest、serde、alloy 做 EIP-712 签名、rust_decimal） | Go | 无 GC 停顿、类型安全、金额用 Decimal 不出精度事故 |
| Hyperliquid SDK | 自研薄客户端（参考官方 Python SDK 的签名实现） | 官方 `hyperliquid-rust-sdk` | 官方 Rust SDK 更新慢于 Python SDK，HIP-3 等新功能常滞后；签名逻辑以 Python SDK 为“真相源”做单元测试对拍 |
| 管理后台 API / 外围服务 | Rust（axum）或 Go（gin） | — | 如果团队 Go 更熟，外围服务（报表、告警、用户管理）用 Go 完全没问题 |
| 研究 / 回测 | Python + **Polars** + NumPy + Jupyter；向量化回测自写 | NautilusTrader（Rust 内核 + Python） | Polars 处理 tick/Parquet 足够快 |
| 事件驱动回测器 | Rust（复用实盘的 Strategy trait） | — | 用 L2 快照 + 成交回放，模拟排队和手续费 |
| 行情存储 | **ClickHouse**（tick、L2 快照、成交、资金费） + Parquet（研究冷数据，放 S3） | TimescaleDB | 时序大数据写入和聚合查询性能好 |
| 业务数据 | **PostgreSQL**（订单、成交、持仓快照、策略配置、审计日志） | — | 事务、强一致 |
| 消息总线 | 进程内 tokio channel；跨进程 **NATS JetStream** | Redis Streams | 轻量、延迟低、支持持久化回放 |
| 缓存 / 状态 | Redis | — | 前端实时状态、分布式锁 |
| 前端 | **Next.js + React + TypeScript**，图表用 TradingView Lightweight Charts，表格 AG Grid | — | 策略监控、持仓、PnL、手动干预 |
| 监控告警 | Prometheus + Grafana + Loki；告警推 Telegram / 飞书 | — | 延迟、成交率、滑点、风控触发都要有指标 |
| 密钥 | AWS KMS / HashiCorp Vault，Agent 私钥加密存储 | — | 主钱包私钥**永不上服务器** |
| 部署 | Docker + docker-compose 起步，后续 k8s；交易引擎放 AWS 东京 | — | 引擎单独一台机，避免和研究任务抢资源 |
| 外部参考数据 | 美股实时报价（Polygon / Databento / IBKR）、CME 指数期货（NQ/ES） | Alpaca | **美股永续策略的“公允价”需要真实标的报价** |

---

## 3. 系统架构

### 3.1 总体架构图

```
                    ┌───────────────────────── 外部 ─────────────────────────┐
                    │  Hyperliquid WS/REST   美股行情(Polygon/IBKR)   CME期货   │
                    │  (主站 + HIP-3 DEX)    Binance/OKX(资金费对标)  宏观日历   │
                    └───────┬──────────────────────┬──────────────────────────┘
                            │                      │
             ┌──────────────▼──────────────────────▼──────────────┐
             │                Market Data Service (Rust)            │
             │  连接管理/断线重连/序列校验/本地订单簿/统一行情模型     │
             └──────┬──────────────────────────────┬───────────────┘
                    │ 进程内 channel                 │ NATS (行情广播)
   ┌────────────────▼───────────────────┐   ┌──────▼─────────────────────┐
   │        Trading Engine (Rust)        │   │ Recorder → ClickHouse/S3    │
   │  ┌──────────┐  ┌────────────────┐  │   └────────────────────────────┘
   │  │ Fair     │→ │ Strategy Runner │  │
   │  │ Value    │  │ (多策略实例)     │  │   ┌────────────────────────────┐
   │  └──────────┘  └──────┬─────────┘  │   │ Research (Python/Polars)    │
   │                       │ 目标仓位/订单意图│   │ 因子研究 / 向量化回测 / 调参 │
   │              ┌────────▼─────────┐  │   └────────────────────────────┘
   │              │ Pre-trade Risk    │  │
   │              └────────┬─────────┘  │   ┌────────────────────────────┐
   │              ┌────────▼─────────┐  │   │ Backtester (Rust, 事件驱动)  │
   │              │ OMS / 执行算法     │  │   │ 复用 Strategy trait         │
   │              └────────┬─────────┘  │   └────────────────────────────┘
   │              ┌────────▼─────────┐  │
   │              │ HL Gateway(签名)  │──┼──→ Hyperliquid /exchange
   │              └──────────────────┘  │
   │   Position/PnL ← userFills/orderUpdates (WS)                 │
   └───────┬────────────────────────────┘
           │ NATS 事件（订单/成交/持仓/风控）
   ┌───────▼──────────┐   ┌──────────────┐   ┌──────────────────────┐
   │ Postgres (业务)   │   │ Admin API    │←→ │ Web Dashboard(Next.js)│
   └──────────────────┘   │ (axum / Go)   │   └──────────────────────┘
                          └──────────────┘
   Prometheus/Grafana/Loki ← 所有服务       告警 → Telegram/飞书
```

### 3.2 核心模块职责

1. **Market Data**
   - 订阅 `l2Book` / `trades` / `bbo` / `activeAssetCtx`（标记价、预言机价、资金费、OI）。
   - 断线重连后用 REST 快照重建订单簿；检测行情“陈旧”（超过 N 毫秒无更新）并广播 `Stale` 事件。
   - 统一的 `Instrument` 模型：`venue`、`dex`（"" 表示主站，"xyz" 等表示 HIP-3）、`asset_id`、`tick_size`、`sz_decimals`、`max_leverage`、`margin_mode`（HIP-3 多为逐仓）、`trading_session`（美股交易时段日历）。

2. **Fair Value（公允价）服务** ——美股永续策略的核心
   - 美股开盘：公允价 = 标的实时中间价（Polygon/IBKR）。
   - 美股盘前盘后：标的盘前盘后报价 + 置信度降权。
   - 休市/周末：用 **NQ/ES 期货（几乎 24×5）× beta** 推算；周末期货也停时，用 BTC 等 7×24 资产相关性 + 预言机价格兜底，并扩大不确定度区间。
   - 输出：`fair_price`、`confidence_band`，所有美股策略消费此信号。

3. **Strategy Runner**
   - 统一接口（实盘/回测同一套）：
     ```rust
     trait Strategy {
         fn on_market(&mut self, ev: &MarketEvent, ctx: &mut Ctx);
         fn on_fill(&mut self, fill: &Fill, ctx: &mut Ctx);
         fn on_timer(&mut self, now: Timestamp, ctx: &mut Ctx);
     }
     // ctx 只能提交“意图”：目标仓位 / 报价 / 撤单，不能直接调用交易所
     ```
   - 策略输出**目标仓位**或**报价意图**，执行细节交给 OMS，策略不关心签名、重试和限频。

4. **Risk（事前 + 事后）**
   - 事前：单笔名义金额、单品种最大仓位、总杠杆、价格偏离公允价 / 预言机过大拒单、下单频率、休市时段降低仓位上限。
   - 事后：日内最大亏损、最大回撤、连续亏损次数 → 触发策略暂停或全局 Kill Switch。
   - 系统级：行情陈旧即撤单停报价；`scheduleCancel` 心跳续期；资金费异常 / 预言机异常跳变时只减仓。

5. **OMS / 执行**
   - `cloid` 幂等、本地订单状态机（PendingNew → Open → PartiallyFilled → Filled/Canceled/Rejected），与 `orderUpdates` 对账。
   - 执行算法：Post-only 挂单追价、TWAP、冰山拆单；批量下单/撤单节省限频额度。
   - 启动时以交易所为准做全量对账（`openOrders`、`clearinghouseState`）。

6. **HL Gateway**
   - EIP-712 签名、nonce 管理（毫秒时间戳单调递增）、请求权重预算、错误分类重试。
   - 多 Agent 钱包、多子账户路由。

### 3.3 进程划分（起步阶段）

| 进程 | 内容 | 故障影响 |
|---|---|---|
| `engine` | 行情 + 公允价 + 策略 + 风控 + OMS + 网关 | 挂了靠 `scheduleCancel` 自动撤单 |
| `recorder` | 行情落库 | 不影响交易 |
| `admin-api` | 后台接口、手动干预、配置下发 | 不影响交易 |
| `web` | 前端 | 不影响交易 |

### 3.4 代码仓库结构（建议 Monorepo）

```
HL-Hyper-Quant/
├── crates/                    # Rust workspace
│   ├── hl-client/             # Hyperliquid REST/WS 客户端 + EIP-712 签名
│   ├── core/                  # 领域模型：Instrument/Order/Fill/Position/Decimal
│   ├── marketdata/            # 订单簿、行情归一化
│   ├── fairvalue/             # 美股公允价模型
│   ├── strategy/              # Strategy trait + 各策略实现
│   ├── risk/                  # 风控规则
│   ├── oms/                   # 订单状态机、执行算法
│   ├── backtest/              # 事件驱动回测器
│   └── engine/                # 主程序（组装以上模块）
├── services/
│   ├── recorder/              # 行情落库
│   └── admin-api/             # 后台 API（Rust axum 或 Go）
├── research/                  # Python：notebooks、因子、向量化回测
├── web/                       # Next.js 前端
├── deploy/                    # docker-compose、k8s、Grafana dashboard
└── docs/
```

---

## 4. 策略选择

### 4.1 选策略的思路

在 Hyperliquid 上，纯拼速度的加密 HFT 已经被专业做市商占据；个人/小团队更应该做**有结构性原因的 alpha**：
1. 市场机制带来的错配（美股永续 24/7 vs 标的只交易 6.5 小时）；
2. 资金费率等“风险溢价”类收益；
3. 中低频、容量适中、对延迟不敏感的统计规律。

### 4.2 策略池（按推荐落地顺序）

#### A. 资金费 / 基差套利（低风险，第一个上线）
- **加密**：Hyperliquid 永续 vs Binance/OKX 永续的资金费差（两边反向持仓）；或 HL 现货 vs HL 永续（如 HYPE）。
- **美股**：HL 美股永续资金费长期为正时，**做空永续 + 在券商（IBKR 等）持有正股**吃资金费；反之亦然。
- 关键点：资金费每小时结算，需要计算“资金费收益 − 双边手续费 − 资金占用成本 − 对冲误差”，并设定资金费反转时的退出规则。
- 难点：跨平台资金调度、券商与链上的结算时差、保证金管理。

#### B. 美股永续 vs 公允价 均值回归（核心特色策略）
- 信号：`spread = perp_mid − fair_price`，在置信区间之外开仓，回到区间内平仓。
- 场景：
  - **开盘时段**：永续偏离正股（流动性不足导致），偏离通常很快收敛。
  - **休市时段**：用 NQ/ES 期货 × beta 推算公允价，永续偏离过大时做回归。
  - **周一开盘缺口**：周末永续价格 vs 周一开盘实际价格的收敛（需重点回测周末新闻风险）。
- 对冲：仓位大时用 MNQ/MES 微型期货或正股对冲 beta 风险。

#### C. HIP-3 美股永续做市（收益潜力最大，复杂度最高）
- 模型：Avellaneda–Stoikov 类做市，**以公允价而不是订单簿中间价为报价中心**，按库存偏移报价。
- 优先选 **Growth Mode（低费率）** 且盘口较薄的市场。
- 必须的保护：
  - 开盘前、财报发布、CPI/FOMC 前自动**加宽价差或暂停**；
  - 公允价置信度低（周末）时降低挂单量；
  - 单边库存上限，超过则只挂减仓方向；
  - 用 ALO（post-only）保证吃到 maker 费率。
- 风险：信息优势方（逆向选择）主要出现在美股开盘瞬间和重大新闻时。

#### D. 领先-滞后 / 统计套利
- **BTC → 加密相关美股**（MSTR、COIN 等）：美股休市时 BTC 剧烈波动，相关股票永续的调整往往滞后。
- **指数 vs 成分股**：`xyz:XYZ100` 与 NVDA/AAPL/MSFT 等权重股的篮子价差。
- **配对交易**：同行业股票永续之间的协整配对（如 NVDA/AMD）。

#### E. 加密趋势 / 动量（中低频，分散组合）
- 时间序列动量（CTA 风格，多周期均线/突破，波动率目标仓位）。
- 横截面动量：在流动性较好的前 N 个加密永续中做多强空弱。
- 作用：与 A–D 相关性低，平滑整体收益曲线。

#### F. 事件驱动（后期）
- 财报、CPI、非农、FOMC 发生在美股休市时，永续是**唯一可交易的标的**，可以做事件后的波动率/方向策略。

### 4.3 策略优先级建议

| 阶段 | 策略 | 原因 |
|---|---|---|
| 第 1 个 | A 资金费套利（先做纯加密版） | 逻辑简单、风险可控，能把整套交易/对账/风控链路跑通 |
| 第 2 个 | B 美股永续 vs 公允价回归 | 平台的差异化 alpha，依赖公允价服务 |
| 第 3 个 | E 加密趋势 | 低相关性、提升组合稳定性 |
| 第 4 个 | C 做市、D 统计套利 | 需要足够的历史数据和成熟的风控后再上 |

---

## 5. 回测与研究体系

1. **数据先行**：第一周就上线 `recorder`，持续录制 HL 主站 + HIP-3 的 L2/成交/资金费/预言机价，以及美股和 CME 参考行情。HIP-3 历史较短，**自有数据是核心资产**。
2. **两级回测**：
   - Python 向量化回测：快速筛因子，计入手续费和资金费；
   - Rust 事件驱动回测：L2 回放、挂单排队估计、部分成交、延迟模拟，结果作为上线依据。
3. **避免过拟合**：Walk-forward、样本外检验、参数稳健性热力图、按市场状态（开盘/盘后/周末）分组评估。
4. **上线流程**：回测 → 测试网 → 小资金实盘（影子对比回测）→ 逐步加仓。实盘与回测偏差超过阈值自动降仓。

---

## 6. 风控与安全清单

- [ ] 主钱包冷存储；服务器只放 Agent 钱包私钥（KMS 加密），Agent 无提币权限
- [ ] 一个策略一个子账户
- [ ] `scheduleCancel` 心跳，进程异常自动撤单
- [ ] 行情陈旧检测 → 撤单停报
- [ ] 价格偏离保护（相对公允价 / 预言机 / 最近成交价）
- [ ] 美股交易日历（含节假日、半日市）、财报日历、宏观日历驱动风险参数
- [ ] 日内亏损 / 回撤 / 连续亏损熔断，全局 Kill Switch（前端一键）
- [ ] HIP-3 特有风险：deployer 可能暂停或结算市场、预言机故障、流动性骤降 → 限制单个 HIP-3 DEX 的总敞口
- [ ] 所有金额使用 Decimal；按 `szDecimals` / 价格有效位数规范化后再下单
- [ ] 全量审计日志（每个订单意图、风控决策、交易所回执）
- [ ] 合规：确认所在司法辖区是否允许使用 Hyperliquid 及交易美股衍生品，券商对冲账户需合规开户

---

## 7. 实施路线图

| 阶段 | 时间（参考） | 交付物 |
|---|---|---|
| P0 基础设施 | 第 1–3 周 | `hl-client`（签名与 Python SDK 对拍通过）、行情服务、recorder + ClickHouse、测试网下单打通（**已完成：client / CLI / recorder；待完成：用真实测试网账户跑通下单**） |
| P1 交易核心 | 第 4–7 周 | OMS 状态机、风控、对账、Prometheus 指标、Telegram 告警；策略 A（加密资金费套利）上测试网（**已完成：OMS / 风控 / 对账 / 执行器 / 模拟撮合 / 引擎，用唐奇安趋势策略在主网行情上 paper 跑通全链路、Telegram 告警、熔断剔除出入金；待完成：Prometheus 指标、测试网实盘、资金费套利策略**） |
| P2 首次实盘 | 第 8–10 周 | 策略 A 小资金实盘；管理后台 + 前端看板（持仓、PnL、订单、Kill Switch） |
| P3 美股方向 | 第 11–16 周 | 公允价服务（美股行情 + 期货）、事件驱动回测器、策略 B 回测 → 测试网 → 实盘 |
| P4 扩展 | 第 17 周以后 | 策略 E、C、D；多账户资金调度；参数自动化与组合风险预算 |

---

## 8. 下一步

可以直接从 P0 开始：
1. 初始化 Rust workspace 与 `hl-client` crate（`/info` 查询、WS 订阅、EIP-712 下单签名、测试网下单示例）；
2. 写一个拉取主站和 HIP-3（`dex="xyz"`）全部合约元数据与资金费的脚本，先看看各美股永续的流动性、费率和资金费分布，用数据决定先做哪些标的。
