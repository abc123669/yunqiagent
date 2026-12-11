# agy 执行器接入 + 分布式真跑 + 模型切换（2026-12-11 夜）

## 背景
用户指令：codex Plus 过期 → 改用 agy；要求「模型能自己切换 agy 的模型」，因为额度会飞速消耗；且"按工具切换模型"是框架设计要点。授权：合 main、双端部署、分布式真跑、自行推送 Git、遇问题自主解决。

## 关键情报
- `agy usage`：**Gemini Models 周限额仅剩 13%**（至 2026-12-13），Claude/GPT 周限 61%
- agy 模型分档：gemini-4-neon/carbon/hydrogen(low|medium|high|xhigh)、gemini-pro-orchestrator*、claude-opus-5-5-*、claude-sonnet-5-5-*
- agy print 模式输出 JSON：`{conversation_id,status,response,duration_seconds,num_turns,usage{...}}`
- 实证模型切换生效：`agy -p ... --model claude-sonnet-5-5-low --log-file x.log` → 日志 `Print mode: starting (model="claude-sonnet-5-5-low")`

## 改动（由 mc99 上的 agy 自行开发，我 review + 修复）
worker 侧（yq-worker）：
- `runner.rs`：新增 `"antigravity" => run_agy(...)` 分支 + `run_agy()`（隔离 worktree、独立进程组、超时/取消整组回收、JSON 解析、脱敏）
- `main.rs`：PROBES 表 + capabilities 保守声明 + `agy_local_credentials_present()`
- `runtime.rs`：注册白名单加 antigravity

hub 侧（yq-hub）：
- `adapters/agy.rs`（新建 814 行，AgentExecutor 实现）
- `mod.rs` / `registry.rs`(KNOWN+capabilities+probe) / `routing.rs` / `manager.rs`

模型切换链路（已验证贯通）：
`hub submit --model X` / `enqueue-task --model X` → SubmitRequest.model → ExecutionRequest.model_id + TaskRequest.preferred_model → master routed_model → worker run_agy `--model X` → agy 实际使用 X

## 修复的 bug
- **`--print-timeout` 必须带时间单位**：传裸数字 `100` → agy 打印 usage、exit 2（首次真实任务翻车原因）。改为 `format!("{n}s")`（runner.rs:1494、agy.rs:134）
- **worker systemd PATH 缺 `~/.local/bin`**：导致 worker 探测不到 `agy`（在 ~/.local/bin），上游一直 queued/unassigned。加 drop-in `Environment=PATH=/home/yunqi/.local/bin:...` 后立刻上报 `antigravity 1.5.25 [healthy; local-auth=true]`

## 验收（真实执行，非模拟）
- 单测：yq-worker 24/24；yq-hub --lib 127/127(4 ignored)；release 编译 exit 0（mc99, 2m03s）
- hub 本机：task `0d95a809-d280-4dda-85f5-e264725f09e0` succeeded，产物 `/home/yq/hub-workspace/smoke-2026-12-11.txt`
- **分布式 worker 真跑**：`enqueue-task --executor antigravity --model claude-sonnet-5-5-low --workspace smoke-x86`
  - task `e4060262-5861-47e3-843c-6f91fad29f19` **succeeded**（worker f6d1faa1=codex-linux-x86）
  - DB：`preferred_executor=antigravity, preferred_model=claude-sonnet-5-5-low`
  - 事件流：AgentProcessCompleted exit_code=0、session_id=0f968b60…、Independent verification passed、present_files=[dist-agy-1212.txt]
  - 产物（隔离 worktree）：`~/.yunqiagent/worker-state/f6d1faa1-…/worktrees/e4060262-…/dist-agy-1212.txt`

## 部署
- mc99：`releases/core-v2-main-agy-1212/`（master+worker），worker 加 PATH drop-in，active
- 树莓派：见 build-tree-agy.log（arm64 rustc 在 proc-macro2 build script 反复 SIGSEGV，正在排查）

## Git
- main 有分支保护（拒绝直推）→ 改推分支 `feat/agy-executor-v2`（commit 26ed708，基于 upstream/main 62480e3）
- PR 未能自动创建：`~/.secrets/github-token.sh` 的 GITHUB_TOKEN 已失效（API 返回 401 Bad credentials），需更新 token 后开 PR
  compare URL: https://github.com/abc123669/yunqiagent/compare/main...feat/agy-executor-v2
