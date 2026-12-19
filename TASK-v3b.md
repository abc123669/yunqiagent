# 任务：3.0 发布冲刺 · 第二批（P0 必修项）

依据你在 `V3-GAP-REPORT.md` 里的盘点，本轮只修以下三项，按顺序做，每项都要有真实实证（命令 + 输出摘要）：

## 1. P0-① fmt 门禁
- 修掉 `cargo --locked fmt --check` 的 20 个文件差异（跑 `cargo fmt --all`）。
- 验过：`cargo --locked fmt --check` 通过；`cargo clippy --locked --workspace --all-targets -- -D warnings` 仍 0 警告；全量测试不回归（重跑 `cargo test --workspace --locked --no-fail-fast`，给出 passed/failed/ignored 数字）。

## 2. P0-② 版本号与发布流水线
- `Cargo.toml` 版本改 `3.0.0`，同步 workspace 内所有 crate 版本引用与 `Cargo.lock`（`cargo check` 会更新 lock，确认无冲突）。
- 发布流水线（如 `.github/workflows/release-packs.yml`）：触发条件支持 `v3.*`，去掉硬编码 `--prerelease`（改为按 tag 自动判断或显式参数），打包命名与说明文档同步到 3.0。
- 更新 CHANGELOG/发布说明（若仓库有约定文件；没有就新增 `CHANGELOG.md`，记录 3.0.0 相对 0.1.0 的主要能力）。

## 3. P0-④ gateway 安全加固
- 非回环地址 + 空 token 必须 **fail-closed**（拒绝启动或拒绝请求，而不是只打印警告）；补齐同会话并发锁与 HTTP 读超时。
- 为每条各加至少一个自动化测试，测试要真失败于旧行为、真通过于新行为。

## 红线
- 新分支 `feat/v3.0`（从当前 HEAD 建），全部改动只在本地 commit，**不要 push**。
- 不动 `~/.yunqiagent/`，不动生产服务，不引入未验证的新依赖。
- 每一步先把「改前现状」跑一遍贴出来，再改，再贴改后结果——验收只认实证。

## 交付
在本目录留 `V3-BATCH2-REPORT.md`（每项：改动文件、改前/改后实证输出、测试数字），并 git commit。
