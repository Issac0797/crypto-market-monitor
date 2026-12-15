# 当前路线

## Rust 重构验收（2026-12-02，进行中）

- [x] 开发候选已提交并推送到 `Issac0797/crypto-market-monitor` 的 `master`（提交
  `aaebb82`）。离线“信号→注入 sender 回调”延迟对比已落地
  `scripts/benchmark-latency.py`：500 次迭代 release Rust 中位 8.98 ms、Python
  11.46 ms（约 1.28×），p99 基本持平，主要受 SQLite/磁盘支配。
- [x] 预热诊断抑制、资金费率 `waiting_for_fresh_publication` 分支，以及会话输出中的
  `stablecoin_details` / `derivatives` 已与 Python 对齐；离线差分通过。
- [x] 原生不可变盘口模型、严格 TOML 指纹校验、十进制算术及风险状态机。
- [x] 状态机 40,000 样本、算术 40,016 操作与 Python 离线对照通过。
- [x] SQLite 生命周期和事务生产者；入队失败回滚专项测试。
- [x] 官方公开接口有界 `cmm-public-probe --once`，不读取 Telegram 凭据。
- [x] 原生文件锁、原子 JSON、SQLite 备份与校验恢复基础实现。
- [ ] 事务引擎全表、事件正文、跨版本重启与复合源版本差分验收。
  - 指标事务离线样本已通过：131 个观察、18 条逐字节事件正文、15 张表内容及 6 个双向跨运行时重启场景；包含复合源等时间更新、冲突及倒退。
  - 已扩展 BTC/ETH 现货窗口、缺口重预热、重复/倒退样本和合成盘口生成的行情证据。
  - feed_health 状态表、恢复窗口与 DATA_UNAVAILABLE/DATA_RECOVERED/DATA_GAP_REWARMING
    事件正文已通过离线全表差分。
  - Telegram `format_bot` 富文本（HTML 转义、数字/时间/时长、各状态分支）已逐字节
    对照通过；命令回复内容（/status /risks /history /settings）已对齐。
  - 通知发送后的队列状态（claim/批次/过期/sent/failed/retry 状态机）已通过 8 个场景
    的离线差分。
  - Decimal 原文、尾随小数位、科学计数法和 USDe 源版本摘要已纳入严格对照；合成盘口通过不等于真实网络报文或长期运行验收。
- [ ] 常驻采集、重连、Telegram 队列/只读命令、锁、备份和 systemd 全面移植。
  - 已实现原生入口、后台采集缓存、独立通知/命令任务、systemd 通知和每日在线备份；待完整差分、重连耐久及 Linux systemd 实机验收。
  - 已接入 Kraken/OKX 持久 WS、缓存源版本门和持久化错误传播；真实连续行情与延迟收益尚未验收。
- [ ] Binance/Hyperliquid 等非当前主配置适配器完整移植与离线验收。
  - 已加入 `rust/adapters/binance.rs` 与 `rust/adapters/hyperliquid.rs` 的固定
    REST 归一化（Binance 现货/永续/资金费率，Hyperliquid l2Book 与拒绝伪造资金
    时间），离线解析测试通过。
  - 仍未接入常驻 `Feeds`；Binance 现货/永续深度增量 WS、Hyperliquid l2Book WS
    以及真实网络长期运行仍需移植和验收。
- [ ] 网络失败原因细分、所有当前来源真实检查通过、端到端延迟与长期影子验收。

当前 Rust 是开发候选，不是完整替代版本；Python 仍是正式运行入口。
CPU 微基准不代表网络、采样周期、持续确认或消息送达延迟。

- [x] 保持项目只包含一个独立的公开加密市场风险监控 Bot。
- [x] README 提供中英文项目介绍、监控事件、功能、下载、安装、首次检查和常驻运行说明。
- [x] 提供 Telegram Bot 创建、Chat ID 获取、凭据配置、身份验证、连接测试和只读命令指南。
- [x] 新部署使用项目自己的 Telegram 环境变量、目录、用户和 systemd 服务名。
- [x] 对外文档只描述市场监控和官方公共行情，不包含交易执行或其他策略产品。
- [x] 保留已有 SQLite 状态、事件 ID、配置指纹和数据库文件名兼容性。
- [x] 增加 BTC/ETH 现货 5 分钟绝对波动 1%、恢复 0.5%、确认 30 秒的
  `bot-phase4.toml` 候选规则。
- [ ] 审阅 `bot-phase4` 对既有状态的迁移方案，完成隔离影子运行、误报统计与切换审批。
- [ ] 完成发布后的 24 小时/7 天稳定性、用户命令完整回包和真实行情送达验收。
- [ ] 补充异地监控、备份恢复演练和原生适配器长期资源/重连验收。

不包含套利执行、交易下单、钱包签名、私有交易所 API 或运行时 LLM 决策。
生产停服、数据库迁移和版本切换仍需完成可审阅的隔离验收并取得明确批准。
