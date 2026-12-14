# HL-Hyper-Quant

基于 Hyperliquid 的加密货币 + 美股永续合约（HIP-3）量化交易平台。

- 设计方案：[docs/DESIGN.md](docs/DESIGN.md)

## 当前进度：P0 基础设施

| 模块 | 状态 |
|---|---|
| `crates/hl-client`：REST `/info`、签名 `/exchange`、WebSocket、资产 ID 解析（主站 / HIP-3 / 现货）、价格与数量取整 | ✅ |
| 签名与官方 Python SDK 逐字节对拍（msgpack、action hash、EIP-712 签名） | ✅ |
| `crates/hl-cli`：`hl` 命令行（市场扫描、盘口、行情流、账户、测试网下单/撤单） | ✅ |
| 主网只读接口、WebSocket、测试网签名（交易所恢复出的签名地址与私钥一致）实测通过 | ✅ |
| `services/recorder`：行情录制 → ClickHouse（成交、盘口、BBO、标记/预言机/资金费/OI）| ✅ 见 [services/recorder/README.md](services/recorder/README.md) |
| 测试网完整下单流程（需要你的测试网账户） | ⏳ |

## 快速开始

```bash
cargo build --release
```

```bash
cp .env.example .env
```

只读命令不需要私钥：

```bash
./target/release/hl dexs                                  # 列出主站与 HIP-3 DEX
./target/release/hl markets --dex xyz --sort volume       # 扫描 trade.xyz 美股永续：基差、资金费、OI、成交额
./target/release/hl markets --sort funding --limit 20     # 主站资金费最高的 20 个合约
./target/release/hl book xyz:NVDA --depth 10              # 盘口快照
./target/release/hl watch BTC --channel trades            # WebSocket 实时成交（Ctrl-C 退出）
```

### 测试网下单

1. 在测试网领取测试资金后，用**主钱包私钥**创建一个 Agent（API）钱包（只需一次）：

   ```bash
   HL_SECRET_KEY=<主钱包私钥> ./target/release/hl approve-agent --name quant --out agent.key
   ```

2. 把 `.env` 中的 `HL_SECRET_KEY` 换成 `agent.key` 里的 Agent 私钥，`HL_ACCOUNT_ADDRESS` 填主账户地址。

3. 下单 / 撤单 / 死人开关：

   ```bash
   ./target/release/hl order ETH buy --sz 0.01 --px 2000 --tif alo
   ```

   ```bash
   ./target/release/hl account
   ```

   ```bash
   ./target/release/hl cancel ETH --cloid <下单时打印的 cloid>
   ```

   ```bash
   ./target/release/hl schedule-cancel 60
   ```

### 行情录制

```bash
CLICKHOUSE_PASSWORD=<密码> docker compose -f deploy/docker-compose.yml up -d
```

```bash
cp services/recorder/recorder.example.toml recorder.toml && CLICKHOUSE_PASSWORD=<密码> ./target/release/hl-recorder -c recorder.toml
```

详见 [services/recorder/README.md](services/recorder/README.md)。

### 网络与代理

- `HTTPS_PROXY` / `NO_PROXY` 对 REST 和 WebSocket 都生效（WebSocket 通过 HTTP CONNECT 隧道）。
- TLS 使用系统根证书库；Docker 镜像中需安装 `ca-certificates`，公司内网的自签 CA 放入系统证书库即可。

安全约束：
- 默认测试网；主网签名操作必须同时加 `--network mainnet --confirm-mainnet`。
- 价格不在有效 tick、数量超过 `szDecimals` 时直接报错，不会悄悄取整。
- 服务器上只放 Agent 私钥（不能提币）；`.env`、`*.key` 已在 `.gitignore` 中。

## 开发

```bash
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```

recorder 的 ClickHouse 集成测试需要设置 `HL_TEST_CLICKHOUSE_URL`（未设置时自动跳过），见 recorder 文档。

签名测试向量由官方 Python SDK 生成（`tools/gen_signing_vectors.py`，SDK 版本固定在 `tools/requirements.txt`），CI 会重新生成并与仓库中的文件比对。

## 目录

```
crates/
  hl-client/   Hyperliquid 客户端库
    src/signing/   L1 action 哈希（msgpack + keccak）与 EIP-712 签名
    src/types/     /info、/exchange、WebSocket 的数据结构
    src/universe.rs  coin → asset id（主站 / HIP-3 = 100000 + dex序号*10000 + 序号 / 现货 = 10000 + 序号）
    src/wire.rs      价格 5 位有效数字 + 小数位上限、数量 szDecimals 取整
    tests/           Python SDK 对拍、WebSocket 断线重连
  hl-cli/      `hl` 命令行工具
services/
  recorder/    行情录制服务（hl-recorder）→ ClickHouse
deploy/        docker-compose（ClickHouse）
tools/         签名向量生成脚本
docs/          设计文档
```
