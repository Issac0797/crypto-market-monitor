# 开发记录

## 2026-12-15：Binance / Hyperliquid 公共适配器（离线部分）

- 新增 `rust/adapters`：`binance.rs` 镜像 Python `adapters.binance` 的固定官方
  REST 快照归一化（现货 24h ticker、USD-M bookTicker、premiumIndex、fundingInfo），
  资产仅接受 BTC/ETH，缺省 8 小时资金费率区间，严格校验 symbol 与时间戳。
- 新增 `rust/adapters/hyperliquid.rs`：`l2Book` 归一化为不可变盘口，保留官方
  `time` 作为 source 时间；当前资金费率没有原生发布时间戳，按 Python 参照拒绝
  构造本地时间，避免把本地时间误当 source 时间。
- `PublicApi::get` 改为 `pub(crate)`，仍仅由固定 URL 的私有/内部调用方使用；未改
  公共请求白名单或节奏控制。适配器尚未接入常驻 `Feeds`，因为当前主配置不使用
  Binance/Hyperliquid。
- 验证：Rust 全目标测试 26 passed，Clippy `-D warnings`、cargo fmt check 通过；
  新增离线解析测试覆盖 Binance 归一化、错误身份拒绝、Hyperliquid 盘口与拒绝构造
  资金费率。本批未访问网络、未发送 Telegram、未部署或切换服务。

## 2026-12-15：会话输出与预热诊断对齐

- `Engine::suppress_pending_diagnostics` 对齐 Python `RiskWatch.__init__`：在关闭
  `--data-notifications` 时只把已存在的 pending 诊断事件（DATA_UNAVAILABLE /
  DATA_RECOVERED / DATA_GAP_REWARMING）置为 suppressed，不触碰其他待发送事件。
  `runtime.rs` 在打开状态库后、任何 worker 启动前调用一次。
- `session.rs` 补齐 Python `RiskSession._funding` 的
  `waiting_for_fresh_publication` 分支：旧资金费率仍健康但超出实时新鲜窗口时，只推进
  数据恢复确认，不把旧费率喂回风险状态机；funding 输出补上 `next_settlement_ms`。
- 会话输出新增 `stablecoin_details`（source/source_ms/age_ms 或 reason）与
  `derivatives` 摘要，对齐 Python `RiskSession.process` 的返回字段。
- 验证：Rust 全目标测试 22 passed；Clippy `-D warnings`、cargo fmt check 通过；
  离线 `check-rust-engine` 459/24 观察、`check-rust-health` 34+65 观察全部通过。
  Python 全量 249 passed 无回归。本批未访问网络、未发送 Telegram、未部署或切换服务。

## 2026-12-14：离线“信号→接收通知”延迟对比与 GitHub 上传

- 用户确认把 Rust 开发候选上传到已授权仓库
  `https://github.com/Issac0797/crypto-market-monitor.git`。提交
  `aaebb82`（41 个文件，9666 行新增）已推送到 `master`，包含 Rust 核心、离线校验
  脚本、systemd 候选单元与文档更新；未提交任何凭据、数据库、日志或构建产物。
  推送时本机继承的 `127.0.0.1:7897` 代理不可达，仅在单次命令中清空代理变量重试，
  未修改系统或仓库代理配置。
- 新增 `rust/examples/latency_bench.rs` 与 `scripts/benchmark-latency.py`，用同一段
  确定性触发序列（预热样本设定候选、信号样本触发 `ENTERED` 事件）测量从信号
  `source_ms` 到注入 sender 回调的本地处理延迟。两端都使用 SQLite 持久化，Python
  走 `RiskWatch.record` + `NotificationService.deliver_once`，Rust 走
  `Engine::record_price` + `deliver_once_with`，均注入成功投递结果，不访问 Telegram。
- 结果（Windows 本机，release Rust，500 次迭代、50 次预热，单轮测量）：
  Python 中位 11.46 ms、p99 18.09 ms、最大 169.26 ms；
  Rust 中位 8.98 ms、p99 17.43 ms、最大 256.98 ms。
  中位延迟约快 1.28×，p99 基本持平。该路径由 SQLite 事务与磁盘调度主导，因此
  CPU 状态机的 49× 微基准不能代表端到端收益。
- 该数值不含行情轮询、WebSocket/TLS、3100 ms 发送间隔和真实 Telegram RTT，也不是
  生产端到端验收。真实端到端延迟需在隔离影子环境持续对比后再报告。
- 状态：Rust 仍是开发候选，Python 是正式入口。Binance/Hyperliquid 适配器、真实
  网络、Linux systemd 实机运行与长期资源/重连验收仍未完成，不能宣布重构完成或
  切换生产。本批未发送 Telegram、未访问生产数据库、未部署或切换服务。

## 2026-12-14：通知发送后队列状态差分

- 重构 `deliver_once` 为 `prepare_delivery` / `finish_delivery`，并暴露可注入结果的
  `deliver_once_with`；claim 逐条跳过过期事件、门控使用 3100ms 间隔、批处理只合并
  同源/状态/优先级且未过期的候选，发送结果与重试延迟对齐 Python
  `BotNotificationService.deliver_once`。
- 新增 `scripts/check-rust-delivery.py` 与 `rust/examples/deliver_once.rs`，8 个场景
  （单条成功、429 重试、400 永久失败、attempts 耗尽预标记、过期扫描、三合一批次、
  批次上限、发送门控）与 Python 队列状态逐字段一致。
- 集中检查：Rust 全目标测试 20 passed，Clippy `-D warnings`、cargo fmt check 通过；
  Python 全量 249 passed in 25.29s；Ruff check/format、仓库守卫（134 files /
  0 findings）、`git diff --check` 通过。
- 限制：离线注入 sender 等价性不代表真实 Telegram 送达；Binance/Hyperliquid 适配器、
  真实网络与 Linux systemd 长期运行仍未完成。本批未发送 Telegram、未访问生产数据库、
  未部署或切换服务。

## 2026-12-14：Telegram 命令回复内容移植

- `telegram.rs` 的 `reply` 对齐 Python `BotCommands.reply`：`/status` 使用 Python 字典/
  字符串表示，`/risks` 对空值输出 "None"，`/history` 使用 UTC+8 时间，
  `/settings` 使用分钟窗口与百分比比例，只读提示一致。
- `bot_format.rs` 新增 Python `str`/`repr` 兼容的 JSON 值渲染（dict/list/None/布尔/
  数字/字符串引用），供 `/status` 与 `/history` 复用；移除旧的宽限截断，统一由
  `format_event` 的 COMMAND_REPLY 1800 字符上限处理。
- 固化 Rust 测试 `command_replies_match_python_bot_commands`，以 Python 实际输出为
  期望值覆盖五个命令。集中检查：Rust 全目标测试 20 passed，Clippy `-D warnings`、
  cargo fmt check 通过。
- 限制：命令回复来自隔离状态目录的固定快照与样例事件，不代表真实 Telegram 送达；
  发送后队列状态、Binance/Hyperliquid 适配器、真实网络与 Linux systemd 长期运行
  仍未完成。本批未发送 Telegram、未访问生产数据库、未部署或切换服务。

## 2026-12-14：Telegram 富文本格式移植

- 新增 `rust/bot_format.rs`，将 Python `bot_templates.format_bot` 逐字节移植：HTML
  转义、定点数字半偶舍入、UTC+8 时间、时长、COMMAND_REPLY 截断，以及
  DATA_UNAVAILABLE / DATA_GAP_REWARMING / DATA_RECOVERED 与各类风险事件的富文本分支。
- `telegram.rs` 的 `format_event` 改为可传播错误，非 Bot 通道与未知广播状态与
  Python 同样拒绝；合并批次沿用相同的分隔符与 3900 UTF-16 上限。
- 新增 `scripts/check-rust-format.py` 与 `rust/examples/format_event.rs`，13 个代表性
  事件正文（含 HTML 特殊字符、负值、半偶舍入边界、COMMAND_REPLY 与非法状态）
  与 Python 输出逐字节一致。
- 集中检查：Rust 全目标测试 19 passed，Clippy `-D warnings`、cargo fmt check 通过；
  Python 全量 249 passed in 22.11s；Ruff check/format（90 files）、仓库守卫
  （132 files / 0 findings）、`git diff --check` 通过。全部离线差分
  （engine 默认与 `--quotes`、health/gap、math、format）通过。
- 限制：这是对已生成事件正文的离线格式化对照，不包含真实发送与发送后队列状态；
  命令回复内容与 Python `bot_commands` 的逐项一致性、真实网络与长期运行仍未完成。
  本批未发送 Telegram、未访问生产数据库、未部署或切换服务。

## 2026-12-14：feed 健康诊断与缺口重预热差分

- `Engine::feed_health` 对照 Python `RiskWatch.feed_health` 移植：维护
  `risk_health`、`bot_b_feed_details`、`bot_b_feed_recovery` 恢复窗口；连续 3 次失败
  触发 `DATA_UNAVAILABLE`，恢复持续超过 `data_recovery_ms` 才触发 `DATA_RECOVERED`；
  事件 ID、来源、策略和正文与 Python 一致。`data_notifications=false` 仍推进告警状态，
  但不写入发件箱，等价于 Python 的关闭模式。
- `Engine::record_price` 补齐价格源缺口 `DATA_GAP_REWARMING`：跨 `max_gap_ms` 时写入
  `bot_b_price_warmup`，缺口事件只在未处于预热时入队；完整最长窗口连续采样后重新武装。
  `data_notifications` 参数贯穿 session/runtime/replay。
- `session::process` 接入现货、基差、资金费、稳定币、USDe 五个 feed 的健康上报；
  运行器新增 `--data-notifications`。持久化故障仍向运行器传播，不降级为行情缺失。
- 新增 `scripts/check-rust-health.py` 离线差分：feed 健康 34 个观察 / 3 条逐字节事件，
  缺口重预热 65 个观察 / 2 条逐字节事件，全表逐行对照；同时为 `check-rust-engine.py`
  `--quotes` 补齐 feed_health 镜像，消除 `bot_b_feed_details` 表集差异。
- 命令：`cargo build --offline --examples`；`check-rust-engine.py --binary
  target/debug/examples/replay-engine.exe`（默认及 `--quotes`）；
  `check-rust-health.py --binary target/debug/examples/replay-engine.exe`；
  `check-rust-math.py --binary target/debug/examples/replay-math.exe`。
- 集中检查：Rust 全目标测试 17 passed，Clippy `-D warnings` 与 cargo fmt check 通过；
  Python 全量 249 passed in 17.98s；Ruff check/format（89 files）、
  仓库守卫（129 files / 0 findings）通过。
- 限制：这是确定性离线样本的等价性验收，不是真实行情健康检查；Telegram 富文本与
  发送后队列状态、Binance/Hyperliquid 适配器、真实网络和 Linux systemd 长期运行
  仍未完成。本批未发送 Telegram、未访问生产数据库、未部署或切换服务。

## 2026-12-02：现货窗口与盘口证据差分

- 扩展 `replay-engine`：BTC/ETH 现货窗口、重复及倒退样本、源时间缺口重预热和
  中途重启；459 个观察、15 张表、36 条逐字节事件及 16 个双向接续场景通过。
  诊断通知使用正式入口的关闭模式，尚未覆盖启用通知的健康状态路径。
- 新增 `check-rust-engine.py --quotes`，用 24 组合成盘口调用 Rust session 和 Python
  行情处理器，比较 15 张表、12 条完整事件及 6 个双向接续场景；覆盖基差、资金费、
  稳定币、USDe 直接/交叉路由的证据生成。测试不是实时行情健康检查。
- 补齐最小盘口深度、说明文字、资金费实际周期和支付方向，以及 USDe 中价和各腿
  源时间；保留既有事件 ID、配置指纹和 SQLite 布局。
- 修复数值相等但持久化文本不同的情况：保留运算的小数位，按 Python Decimal
  规则输出科学计数法和带精度的零，修复舍入进位后的多余尾零；USDe 摘要使用相同
  的 28 位规范化文本。算术对照提升为严格文本比较，10007 对 / 40028 次操作通过。
- 命令：`cargo build --offline --examples`，`check-rust-engine.py --binary
  target/debug/examples/replay-engine.exe`（默认及 `--quotes`），`check-rust-math.py
  --binary target/debug/examples/replay-math.exe`。所有比较使用自动创建的临时数据库。
- 集中检查：Rust 全目标测试 17 passed，Clippy `-D warnings` 和 cargo fmt check 通过；
  Python 全量 249 passed in 40.16s；
  Ruff check/format（88 files）、仓库守卫（128 files / 0 findings）及 diff check 通过。
- 限制：这些结果覆盖所列确定性样本，不代表任意 Decimal 输入、真实网络报文或
  全部会话行为均已兼容。健康诊断、发送后队列状态、剩余适配器和长期运行仍待验收。
  本批没有发送 Telegram、访问生产数据库、部署或切换服务。

## 2026-12-02：指标事务与双向重启差分

- 新增 `replay-engine` 离线 Rust 示例和 `scripts/check-rust-engine.py`，自动使用临时
  SQLite，比较 Python/Rust 返回值、数据库全部表内容、Decimal 原文和事件 JSON 字节。
- 修复 Rust 紧凑 JSON 与 Python 默认 JSON 分隔符不一致的问题，避免同一事件 ID
  在跨运行时处理中因正文空格差异被认定为冲突；增加含引号、反斜杠和换行的回归测试。
- 差分实际通过：131 个指标观察、15 张表、18 条完整事件正文，以及 6 个 Python→Rust /
  Rust→Python 接续场景。覆盖基差、资金费、稳定币、USDe 的确认、失效、重复值拒收、
  复合腿等时间推进、内容冲突与时间倒退。重启切点为 17/47/97。
- 命令：`cargo build --offline --example replay-engine`，随后
  `python scripts/check-rust-engine.py --binary target/debug/examples/replay-engine.exe`。
  首次构建缺失进程级 CC/AR，恢复已有本地工具路径后成功；测试工具曾未关闭只读 SQLite
  连接导致 Windows 临时目录清理失败，改用显式关闭后全流程退出 0。
- 集中检查：`cargo test --offline --all-targets` 17 passed，Clippy `-D warnings`、
  cargo fmt 通过；`python -m pytest` 249 passed in 52.27s，Ruff check/format
  （88 files）、仓库守卫（128 files / 0 findings）、`git diff --check` 通过。
- 限制：指标证据是固定离线输入，并非 session 从真实盘口生成的全部证据字段；
  现货窗口、健康通知及发送后状态未被本批覆盖，空表一致不证明这些路径已兼容。
  下一验收扩展到上述路径及真实行情证据，不将本批结果视为完整迁移验收。
- 本批没有网络行情检查或 Telegram 发送，未修改生产数据库、部署或切换服务。

## 2026-12-02：持久行情连接、版本门和失败传播

- Kraken CRC 盘口及 OKX 资金费改为持续发布到缓存，连接最长 6 小时后重建；
  一次性探针仍保留 60/110 秒边界。心跳不改写源时间，重复样本不刷新接收时间。
- 缓存拒绝源时间倒退、同源时间不同盘口/资金费内容；错误状态阻止消费旧缓存。
  缓存采用短同步读写临界区，不跨 await 持锁。
- 风险会话将持久化失败向运行器传播，避免把数据库写入故障降级为行情缺失或
  备用路由；增加数据库触发器故障注入测试。
- 探针补齐 Bitstamp 元数据失败时的逐币种状态，并单列 Kraken/Bybit 主源和备用源。
- 集中检查：`cargo test --offline --all-targets` 16 passed；
  `cargo clippy --offline --all-targets -- -D warnings`、`cargo fmt --check` 通过；
  `python -m pytest` 249 passed in 42.21s；Ruff check/format（87 files）、
  `scripts/check-repository.py`（126 files / 0 findings）、`git diff --check` 通过。
- 公开网络实测：`cargo run --offline --bin cmm-public-probe -- --once --config config/bot-phase4.toml`
  耗时 4785 ms，退出 1，`sampling_partial`；OKX BTC/ETH 现货、永续、资金费，
  Bitstamp USDT/USD 与 USDC/USD，Kraken USDE/USD 与 USDC/USD，Bybit USDE/USDT
  均为 `unavailable_or_invalid`。未据此推断具体网络根因；未检查生产服务，
  未发送 Telegram，未部署、停服、迁移或切换。
- 限制：本次网络检查未建立有效行情连接，持久 WS 的真实重连、CRC 连续更新和
  延迟收益仍待验收。完整事件正文/SQLite 全表差分、其余适配器、feed_health/
  诊断通知和 Linux 长期运行仍未完成，不能宣称全项目 Rust 重构已完成。

## 2026-12-02：原生运维与停止流程接入

- 新增 systemd READY/WATCHDOG/STOPPING 通知；Linux 支持路径及抽象 Unix socket。
- 原生运行器在预热阶段和周期等待阶段均响应停止信号；Linux 接入 SIGTERM。
- 常驻运行器接入每日在线 SQLite 备份，保留 latest/previous；备份复制设置 5 秒
  截止时间，失败保留既有快照并记录不含敏感信息的错误。
- 新增 `cmm-state check/backup/restore-empty`，要求绝对路径；复用锁、摘要和完整性
  校验，恢复要求空数据目录。未针对生产目录执行任何运维命令。
- 新增只供审阅的 Rust systemd unit，使用隔离状态目录，默认不开启 Telegram。
- Linux 分支在 Windows 本机无法完成运行验证，未安装或启用 unit；仍需 Linux
  实机验收、完整差分与剩余适配器移植。
- 本批 Python 全量 249 passed in 80.98s，Ruff check/format、仓库守卫
  （126 files / 0 findings）、`git diff --check`、`cargo fmt --check` 通过。
  原生编译完成，库测试 13 passed（包含每日备份跳过与轮换检查）；Linux 分支
  尚未实机验证。构建过程出现目录锁等待，取消重复检查后用单一 offline 构建重试。

## 2026-12-01：成批接入原生运行器与 Telegram

按用户要求成批开发、统一验证，新增 `feeds`、`session`、`telegram`、`runtime`
和 `crypto-market-monitor` 二进制入口。支持显式配置、绝对状态目录、单实例锁、
一次性检查、常驻采样、健康快照及 Ctrl-C 清理；后台采集有界重试、元数据刷新和
源时间检查。风险处理接入现货、基差、资金费、稳定币与 USDe 路由。

Telegram 仅在常驻模式显式 `--telegram` 时读取环境，使用固定方法白名单、
禁止重定向、隐藏错误 URL、绑定目的地校验、持久偏移、四个只读命令、新消息过滤、
独立队列任务、有限重试、合并、过期及 409 冲突停止。一次性模式不读取凭据、不发送。
代码实现不等于真实 Telegram 送达或完整行为兼容验收；本轮未发送任何消息。

仍需完成：Python 事件正文/全表差分、完整 feed_health 与诊断通知行为、连续 WS
连接复用及资源验收、systemd 通知与在线备份接入、非主配置适配器完整移植。
保留 Python 正式入口，未进行生产部署、迁移或切换。

本批统一验证：`cargo check --offline --all-targets`、`cargo test --offline --all-targets`
（13 passed）、`cargo clippy --offline --all-targets -- -D warnings`、`cargo fmt --check`
通过；`python -m pytest` 249 passed in 64.18s；Ruff check/format 通过；
仓库守卫 123 files / 0 findings，`git diff --check` 通过。没有进行真实通知发送验收。

## 2026-12-01：运维基础移植与全量测试修复

- 新增 Rust `operations`：内核文件锁、原子 JSON 替换、SQLite 完整性检查、
  数据库专用备份、清单 SHA256 验证及空目录恢复；不复制凭据和日志。
- 文件锁采用 Rust 1.89 标准库，最低 Rust 版本相应提升为 1.89。
- 定位 Python 全量失败为 `GIT_CONFIG_COUNT` 与缺失的 `GIT_CONFIG_VALUE_0`
  不一致；临时仓库测试显式隔离继承的 Git 配置，未修改用户 Git 配置。
- 聚焦仓库守卫测试 11 passed；全量 `python -m pytest` 249 passed in 60.87s；
  Ruff check 与 format check 通过。
- 在线 Cargo 下载报告回环代理无法连接；取消本轮下载并恢复仅使用已缓存依赖的
  offline 构建。没有修改系统代理，没有将网络失败算作行情验证成功。
- 常驻运行器、Telegram、其他适配器和全面差分验收仍未完成，不能标记整体重构完成。
- 最终 offline Rust 测试 12 passed、Clippy `-D warnings` 通过；仓库守卫
  118 files / 0 findings，`git diff --check` 通过。测试过程未连接 Telegram 或生产数据库。

## 2026-12-01：继续 Rust 原生重构与隔离验收

新增 Cargo 工程及 rust/ 下的模型、配置、28 位十进制算术、生命周期、指标、SQLite
事务生产者和固定官方公共 REST/WS 客户端。Python 源码和四份配置文件未更改。
新增离线回放、算术对照、CPU 基准脚本；target/ 已忽略，Cargo.lock 保留。

验证命令使用现有 `.venv/Scripts/python.exe`，Rust 使用 GNU 工具链。Windows 编译
SQLite/TLS 需要 C 编译器；本机工具位于忽略的 `.test-tmp/rust-bootstrap/`，未写入
项目运行时依赖或生产配置。

- `scripts/check-rust-parity.py --binary target/release/examples/replay-core.exe`：
  200 个案例、40,000 样本通过。
- `scripts/check-rust-math.py --binary target/release/examples/replay-math.exe`：
  10,004 组输入、40,016 次运算通过。
- `scripts/benchmark-rust-core.py --binary target/release/examples/benchmark-core.exe`：
  5 次各 100 万次旧状态机转换，Rust 中位 28.5517 ns、Python 1401.6346 ns，
  比值 49.09。只测 CPU 转换；不含数据库、网络、确认、通知，不能推导端到端收益。
- Rust 增加通知写入失败的事务回滚测试，验证事件 ID 保留。
- Python 聚焦测试 44 passed；首次全量 248 passed / 1 failed，失败发生于
  仓库守卫测试临时目录 `git init`；独立重跑该文件 11 passed，随后重跑全量。
- 首次 Clippy 提示无用导入及不必要 Decimal 分配，已修复；首次 Ruff 行长问题已修复。

真实检查：11 月 28 日 Python 隔离 `--once` 全源 fresh；12 月 1 日 Rust
`cmm-public-probe --once --config config/bot-phase4.toml` 返回 sampling_partial，
必需来源全部 unavailable_or_invalid，退出 1。当天 Python 隔离 `--once` 同样退出 1，
尚不能据此确定具体网络根因，也不能报告当前健康。未检查生产主机。

本次没有发送 Telegram、生产停服、迁移或部署。Rust 常驻服务、通知队列/命令、
备份运维和非主配置适配器尚未全部移植，事务引擎尚缺完整 Python 差分验收。
下一验收按 ROADMAP 的 Rust 清单推进；当前不能删除 Python 或切换生产入口。

本轮最终检查：`cargo test --all-targets` 11 passed；`cargo clippy --all-targets -- -D warnings`
和 `cargo fmt --check` 通过。Python 全量复跑仍为 248 passed / 1 failed，同一
`git init` 测试失败尚未定位（该文件单独运行通过，原临时路径直接 git init 亦通过）。
`python -m ruff check .`、`python -m ruff format --check .` 通过；仓库守卫
117 files / 0 findings，`git diff --check` 通过。因全量检查仍失败，本轮未提交。

## 2026-11-10：单 Bot 项目整理与使用指南

目标是把仓库整理为一个独立的 Crypto Market Monitor Bot，删除旧项目来源、历史双机器人
说明和已失效的内部部署报告，并让新用户能够完成下载、安装、公开行情检查和 Telegram 连接。

### 实际修改

- README 重写为中英文独立项目说明，包含监控事件、功能、下载、安装、首次检查、
  常驻运行、Telegram 创建与 Chat ID 获取、身份验证、连接测试、只读命令和 systemd 示例。
- 新增项目级 Telegram 环境变量：
  `CRYPTO_MARKET_MONITOR_TELEGRAM_TOKEN`、
  `CRYPTO_MARKET_MONITOR_TELEGRAM_CHAT_ID`、
  `CRYPTO_MARKET_MONITOR_TELEGRAM_ALLOWED_CHAT_IDS`。
  旧部署变量仅作为代码内兼容回退，不再出现在新用户指南中。
- 新增本地 `scripts/telegram-chat-id.py`，只从 `getUpdates` 提取数字 Chat ID、
  聊天类型和标题，不输出 Token。
- 移除 Telegram 双机器人配置比较和旧 profile 回退；运行代码只接受单一 Bot 路径。
- 保留持久化兼容所需的内部 profile、SQLite 表名、事件前缀和数据库文件名，避免改变
  已有状态、事件 ID 和配置指纹。
- 删除旧项目迁移说明、来源清单和迁移测试，改为项目自身安装/发布边界测试及冻结配置
  SHA256 校验。
- 新部署目录、运行用户、systemd 服务名和仓库文档统一使用项目名称；删除已完成使命的
  旧内部部署报告。
- Telegram 配置、部署和运维文档重写，不再包含其他机器人或旧项目说明。

### 验证

- 聚焦测试：26 passed in 5.94s。
- 全量测试：249 passed in 48.09s。
- Ruff check：通过。
- Ruff format check：84 files already formatted。
- `scripts/check-repository.py`：99 files，0 findings。
- `git diff --check`：通过。
- 两份 PowerShell 工具语法检查：通过。
- README 与 docs 本地 Markdown 链接检查：缺失 0。

本轮没有访问公开行情、没有发送 Telegram 消息、没有读取或输出凭据，也没有执行 SSH、
生产停服、数据库迁移或服务切换。测试使用模拟 Telegram 和本地临时数据库。

### 限制与下一步

- `bot-phase4.toml` 相对已有 `bot-phase2-3.toml` 的状态迁移仍需单独审阅、隔离验证和
  明确批准，本次没有执行。
- 当前真实 Telegram 送达、长期行情完整性和 24 小时/7 天稳定性仍需在获得授权后进行；
  本地连接测试通过不能代替生产验收。
- 下一步是审阅 `bot-phase4` 迁移与影子运行结果，再决定是否进入生产切换审批。
