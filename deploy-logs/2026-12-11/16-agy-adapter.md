===== agy 执行器接入 + 踩坑 2026-12-11 22:49:40 =====
背景: codex Plus 过期，mc99 上 codex 不可用；dsh/opencode 未装；agy(Antigravity CLI 1.5.25) 可用
实现: 由 mc99 上的 agy 自行开发执行器适配器（分支工作区 ~/yunqiagent-src-v2）
  worker 侧: yq-worker/src/{runner.rs(run_agy),main.rs(PROBES/capabilities),runtime.rs(注册白名单)}
  hub 侧:   yq-hub/src/adapters/agy.rs(新建,814行) + mod.rs + registry.rs(KNOWN/capabilities/probe) + routing.rs + manager.rs
  测试: yq-worker 24/24, yq-hub --lib 127/127 通过; cargo build --release -p yq-cli -p yq-worker exit 0

【关键 bug】agy 的 --print-timeout 只接受带单位时长（如 100s），传裸数字会打印 usage 并 exit 2
  修复: .arg(format!("{timeout_seconds}s")) （runner.rs:1494 / agy.rs:134）
【次要】不加 --add-dir 时偶发 'Eligibility check failed ... EOF'（谷歌资格校验），加 --add-dir 后稳定

真实任务验收: task 0d95a809-d280-4dda-85f5-e264725f09e0 status=succeeded exit_code=0
  产物: /home/yunqi/worker-smoke/agy-smoke-2026-12-11.txt 内容 'antigravity executor smoke OK'（cat 核对一致）
  说明: 本次为 mc99 hub 本机直管执行路径（submit 进程内置 AntigravityAdapter）；分布式 worker 的 run_agy 已实现并通过单测，待真实派发验证

【未解】hub submit 无过滤 cargo build --release 会因 16 个纯库 crate 的 0 字节 src/main.rs 报 E0601（仓库既有现象，非本次改动）
