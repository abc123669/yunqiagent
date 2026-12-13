这是 YunqiAgent 2.0 候选预发布（命令行与 Worker 多架构二进制包）。

> ⚠️ **诚实边界**：本发布包含 2.0-D 软件研发成果与可自维护人格/双轨架构，但 DIST-04 的跨物理机断连与 2/6/24 小时硬件掉电浸泡尚未在双机硬件上实跑验收，因此仍标记为预发布（`--prerelease`），不取代 [v0.2.18](https://github.com/abc123669/yunqiagent/releases/tag/v0.2.18) 的 Latest。

## 核心更新

- **伙伴级长上下文自动压缩引擎**：中英混合 Token 估算、滞回 Epoch 滚动摘要压缩（保护 KV-cache 前缀命中率）、工具调用组边界保护、六槽位结构化语义压缩 + 确定性零失败兜底，以及 upstream `ContextLength` 400 透明紧急救援重试。
- **2.0-D 受约束自主闭环**：目标级委托策略（执行器白名单、工作区防穿越、配额与审批/`auto_submit`）、经验学习贝叶斯质量分与离线 7 项行为质量回归评测套件（`state eval-report`）。
- **长期生活循环与便捷体验**：`life remind` 定时提醒与跨端通知（支持 `--repeat daily|weekdays` 的每天 / 每个工作日重复，响完自动推下一次，停机错过不连发补课）、REPL 退出/`/new` 自动会话归档与 `repl --continue` 续聊。
- **独立可自维护人格模块**：`yq-core::persona` 解耦硬编码角色卡，支持 `persona` 工具自维护、审计日志（`persona.history.jsonl`）与 `yq persona preset/history`。
- **极致扮演与双轨架构（`yq-actor`）**：表里双轨路由（日常闲聊 Actor 轨 + 工程任务 Worker 轨）、外部情绪/精力状态机、心流门控与连发聚合、口语去格式化与 1~3 气泡打字节奏、动态表达注入、冷却门禁记忆锚点及 Anti-OOC 场内异常兜底。

## 多架构资产（以本页实际上传附件为准）

- Linux x86_64 (AMD64)：`yunqiagent-*-linux-x86_64.tar.gz`
- Linux ARM64 (AArch64)：`yunqiagent-*-linux-arm64.tar.gz`
- Windows x86_64 (x64)：`yunqiagent-*-windows-x86_64.zip`
- Windows x86 (32-bit)：`yunqiagent-*-windows-x86.zip`（若该架构编译成功则附上）
- Windows ARM64：`yunqiagent-*-windows-arm64.zip`（若该架构编译成功则附上）
- `SHA256SUMS`：所有压缩包的 SHA-256 校验文件；每个压缩包内另附各自内部文件校验。

每个压缩包内含 `yunqiagent`、`yunqiagent-worker`（Windows 为 `.exe`）、`LICENSE-MIT`、`LICENSE-APACHE`、`docs/first-usable.md`、`docs/quickstart.md`、`scripts/quickstart.sh`、`scripts/quickstart.ps1` 与中文 `PACK-README.md`。

## 桌面范围

- Linux：无独立图形桌面程序；`yunqiagent tui` 为终端全屏界面。
- Windows：本包不含图形客户端；已有桌面客户端时通过 `yunqiagent desktop-stdio` 桥接。
- 请勿与旧桌面版 `v0.2.18` 的二进制混用。
