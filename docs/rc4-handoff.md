# RC4.1 接续与独立验收说明

## 已固定的版本

- RC3a 基线 4da89e442c210e456bb2e78173035e24cdd9903b。
- Gemini 原版 89fc018ef86750f744409400d9a83dd6f47d7946。原始 521 个可达提交、原树与增量 Bundle 均核过。对应分支 feat/homecoming-iv-rc4-gemini 已原样推送。原版报告中的“未推送”是交接当时的状态。
- 修订提交 4513539 修正授权、回执、压缩、QQ 和诊断。af088486af0c13d91a945caae75dbfe9845c8e5a 增加已有历史无可靠绑定时拒绝首次认领。此后不改运行时代码。实际交付分支 feat/homecoming-iv-rc4-crosscheck。最终提交、编译产物 SHA-256 和远端核验写入 VERSION.json。两版都采用 048，无新增数据库迁移。
- 工作目录 E:/dsh-x/outputs/yunqi-rc4。发布在 I:/yunqi-iv/delivery。Gemini 工作目录只读，未移动或修改旧版交付，也未接触生产服务。

## 实验层次

1. Windows 完整工作区使用锁定依赖运行默认测试。最后一次全仓运行 1539 项通过，73 项默认忽略。最后补充的无绑定保护只改 CLI 的既有路径和同一条数据库测试的断言。随后按最终源码重新构建测试程序，单独运行 CLI 546 项全部通过，未将其与全仓数量重复相加。最终测试 manifest 中的 71 个 PG 用例每个使用新的临时数据库，通过 71 个。跳过外部 dsh 和 opencode 两项。测试专用 PG 集群为了缩短用例创建时间关闭 fsync，不据此证明断电持久性。另有独立默认持久化设置的迁移与 HTTP 集群。两条短调度器回归分别设置 15 秒与 65 秒，不代替驻留。
2. 原始 Windows 程序来自 Gemini 的交付目录，哈希与 VERSION 相符。运行 scripts/rc4_assent_probe.py、rc4_qq_crosscheck.py、rc4_diagnostics.py，和修订版做相同对照。旧程序使用 --baseline 观察 QQ 失败。小模型真实回答和脚本模型的通道正确性分开评估。临时 PG 中两个不同用户的身份被刻意错配，未用任何真实聊天。
3. 修订源码另编专用回环版，唯一接入替换为本机飞书 API 构造器。rc4_ledger_faults.py 用 PG 触发器分别拒绝派发前和派发后状态修改。rc2_edges、rc2_privacy、rc2_confirm_checks、rc3a_rules 依赖合成响应，不能算作真实模型成绩。rc3_recovery 的 32 个工具由脚本调度，恢复才用真实本地 4B。rc3_real、rc3_transfer 及两轮 QQ 使用本机 4B 和 8B。没有商业模型凭据；LongCat 只回放已归档结果。
4. rc4_replay.py 从公开给本轮的 exp_rc4_verify.py 仅读取普通验证样本的常量，输入现有 06_rc4_verify.json，编译并分别运行两个提交的真实 Rust 压缩实现。rc4_summary_compare.py 只复用上一轮开发侧生成的三轮摘要草稿，重新调用真实模型回答。未使用外部团队的封存题、答案或评估文件。
5. rc4_legacy_lab.py 用两个旧版 Git 的原始 SQL 建库，真实 PG、pg_dump、pg_restore、独立只读账号和合成数据。原始与修订版分别 75 项通过，按两次演练记录。仅在临时目录和新集群执行，未使用生产备份。复测时从附带 Git Bundle 克隆，源码 ZIP 本身没有旧版 Git 对象。

## 继续验收

旧两条观察 I:/yunqi-iii/soak/resident-e099ad8、resident-1274ca7 未重启、未合并。新程序已于 2026-12-26 15:21:11 北京时间开始独立 API、模拟模型和 PG 驻留，最早次日同时刻达到 24 小时。I:/yunqi-iv/rc4-live.json 由单独进程每分钟重算；静态包只提供导出快照。验证时同时看当前时间、updated、stale、hash_matches、gaps、connect_errors 和 completed_24h_without_gaps，不能仅凭文件仍写着 observing 判持续存活。

    python scripts/rc3-soak-review.py I:/yunqi-iv/resident I:/yunqi-iv/delivery/Windows-x64/yunqiagent.exe

退出 2 为仍在观察，0 为连续性满足，1 要检查日志。即使连续性满足，也要复查内存、线程、句柄、连接和数据库增长。短间隔压力、不同程序哈希或中间退出后的时间均不能累计。

仍待外部条件的工作包括在目标 Linux 主机限制资源后实跑、真实生产快照预演、真实平台验证、外部执行器长跑、真实 LongCat 通过 Rust Agent 的完整链路，以及用户日常使用反馈。未经授权不可切换生产服务。未审查或未明确授权的群消息、历史授权、自动执行队列和待发内容留存在受控旧档，不允许自动导入并执行。
