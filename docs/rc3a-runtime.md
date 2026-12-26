# RC3a 运行时独立复核

2026-12-26 在合流代码上逐项复查。核查范围为 YQ-016、017、018、021、028、029、041。它们在本次修改前均有可复现的源码路径。下表将已有防线、此次更改及验证范围分开记录。没有修改历史迁移，也没有触发真实联系人、生产库或外部任务。

## YQ-016 受托任务的工作区

**确认。** 合流时 Life 的审批和自动投递都只写工作目录。Master 的 lease_next 仍要求命中已注册的 workspace_id，Worker 还要求工作目录是相对路径。旧记录无法满足该条件。

在 crates/yq-life/src/delegation.rs 中，persist_delegation 和 approve_delegation 都从非撤销 Worker 的库存解析工作区。既接受已授权的注册 ID 和子路径，也兼容已有绝对根目录白名单。例：Worker 注册 repo 指向 /srv/project 时，/srv/project/docs 落为 repo 与 docs。跨根、缺少库存、同一路径匹配多个 ID 或旧路径映射到多个不同根时不建任务。审批时再次核对目标和现有授权；cognition.rs 给模型提供可选工作区范围。未擅自启动历史上已卡住的任务。

**验证。** 真 PG 用例 delegated_tasks_bind_registered_id_for_approval_and_auto_submit 覆盖两种提交模式，核对 queued 行能满足 Master 的 workspace_id=ANY 过滤且工作目录相对。单测还覆盖 Windows 扩展路径、越界和歧义。没有调真实 Worker 执行仓库任务，未承诺离线 Worker 能立即领取。旧空 workspace_id 队列需复核当前授权和任务状态后再决定是否重建。

## YQ-017 重发与回执

**确认。** Master 已有 15 秒重发间隔和 5 分钟上限，Worker 原先在内存队列接收时就报 delivered。crates/yq-worker/src/runtime.rs 与 runner.rs 现在按任务、尝试、租约和命令 ID 去重。每个活跃尝试最多保存 256 个命令状态，满后拒绝新命令。正在写入的命令不重复排队。执行器标准输入写完并刷新才报告 stdin_written，部分写入或超时关闭输入，不重放。

**验证。** lost_steer_ack_never_enqueues_a_second_write 模拟重复投递 20 次并检查队列和回执。Master 的两项 steer_commands_db 测试在隔离 PG 通过。去重跨当前 Worker 的连接重建，进程退出后不会继续原有子进程的控制通道。stdin_written 不能证明外部模型已理解或完成任务。未实测真实 Claude 进程或物理断网。

## YQ-018 勿扰故障关闭

**确认。** 合流时部分主动联系路径已有防线，静态解析、节律覆盖及心跳仍有无效值回退为放行的路径。crates/yq-life/src/config.rs、lib.rs、crates/yq-cli/src/config.rs 和 crates/yq-heartbeat/src/lib.rs 区分了配置缺失与配置损坏。缺失保留已有环境变量配置方式。解析失败、无法读取、无效模式或损坏的勿扰窗使 Life 进入保护性暂停，二次加载环境设置也不能绕过。数据库节律损坏时分别暂停或全天勿扰。非法活跃时间使心跳不发送。

**验证。** 覆盖 TOML、非法数字、脏节律及正常跨午夜窗口。CLI 的 damaged_toml_blocks_life_after_reload 由全仓测试覆盖。已启动进程能否在不停机时感知改动取决于各入口的重载时机。

## YQ-021 Hub 回收与上限

**确认。** 进程型适配器部分已有输出限额，运行表仍缺少消费完成后的释放路径。crates/yq-hub/src/manager.rs 在运行收尾、事件补写完成或异常退出后调用 HubExecutor::release，adapters 下 dsh、agy、codex、opencode 释放记录和 PID 或 SSE 控制句柄。OpenCode 提交失败也立即移除缓存。Codex 与 OpenCode 增加每次执行 512 个事件、512 KiB 事件正文预算和 1 MiB 输入帧限制，越界记录失败而不静默丢弃审批或副作用证据。迟到的泵事件无法重建已释放记录。

首轮已有测试 cancel_does_not_override_completed_run_while_events_are_pending 暴露 started 事件写库失败导致监督过早退出。已改为按原序列可靠重试，再次运行 Hub 测试通过。验证也覆盖迟到事件、超长无换行输入和终态槽位。未做持续数日的外部执行器压力测试，OpenCode 的本地流关闭也不保证远端工作终止。

## YQ-028 提醒送达不确定

**确认。** 原有 review 状态能防止远端重投，但取消和改期拒绝它。crates/yq-life/src/reminders.rs 现在允许所属会话取消或显式重排到新的未来时间，回执更新还必须匹配原到期时间和领取时间。CLI 入口同步接受 review。重复任务遇到不确定投递仍需确认下次时间，不会私自重发。

本地提醒用提醒 ID 和本次到期时刻确定文件名。先写临时文件并同步，再用不覆盖的硬链接发布为 notices 收件箱认识的 reminders-*.md。崩溃恢复重试同一到期事件只保留一行，不同到期时刻分别保存。文件系统须支持硬链接；不支持时保留待处理状态，未将失败标成送达。已有历史日文件不回写。

**验证。** 真 PG 验证其他会话不能取消、同一时间不能重发、所有者可改期或取消、终态不可复活以及 both 路由。文件测试验证重复发布同一次与下一次到期的差别。未执行真实用户推送。

## YQ-029 空闲轮询与每日用量

**确认。** crates/yq-hub/src/manager.rs 在队列空闲时增加轮询间隔，最大 5 秒，有工作时恢复 200 毫秒。Life 在无认知工作时将 5 秒间隔延至 30 秒，发现任务后恢复 5 秒。按单个循环在持续空闲且无错误时推算，Hub 每日轮询约由 432,000 降至 17,280 次，Life 由 17,280 降至 2,880 次。此为节拍推算，未计单次轮询内的多条 SQL。新任务可能需要额外等待。

crates/yq-life/src/store.rs、planner.rs、lib.rs、cognition.rs 让 planner 同时服从本地日额度和认知共用的 UTC HTTP 额度。先预留再调用，实际重试计入消耗，剩余仅一次时限制为一次。前台抢占退还未使用额度和本次尝试，已发出的 HTTP 请求仍计费。崩溃或写库中断可能保守多占用预留额度至次日。

**验证。** 隔离 PG 覆盖共享上限、退还余量、最后一次尝试被抢占以及额度耗尽后推迟的路径。未实测连续一天的 SQL 数量或供应商账单。

## YQ-041 规划提示词

**确认并修复。** crates/yq-life/src/planner.rs 把提示词中原本的字面反斜杠 n 改为实际换行，新增 planner_prompt_has_real_newlines。仅验证实际字符串，不将排版修正解释为真实模型能力提升。

## 复查方式

在本机独立构建目录，使用离线依赖对 yq-life、yq-worker、yq-hub、yq-master、yq-heartbeat 运行 cargo test --locked --offline -j 2 --no-fail-fast。标记 ignored 的数据库场景分别使用新建 hc_a_* 测试库，避免相互污染。日志在 I:/yunqi-iii/runtime-a，one 为首次失败，two 为修复后回归。

第二次回归五包合计 312 通过，0 失败，36 项按原有标记跳过。另在本轮独立 PG 上实际运行 9 项，包括两条 Master 投递窗口、委托自动提交和审批、review 手动恢复、both 本地一次、重启后未确认投递不重发、两条预算测试、65 秒 Life 调度空闲测试。空闲用例测试体实际耗时 73.34 秒，模型 HTTP 请求和认知事件均为 0。没有把这些短测当作全天驻留。

## 10055 事故后的驻留复核

2026-12-26 按 UTC 时间读取 I:/yunqi-iii/soak/resident-*/status.json，并分别复核早期与当前观察的样本。各次运行单独计算。

- resident-early，二进制 376945a9。04:39:33 出现 STOP，04:40:03 状态 stopped。末次采样为 1,380 秒、47 个样本、24 轮、0 次建连失败。应用句柄 170 至 173，线程 19 至 22，私有提交量 5.117 至 5.832 MiB，TCP 4 至 6 条。系统 TIME_WAIT 峰值 9,943，涉及测试端口的峰值仅 4。单调时钟与 UTC 最大差 5.67 秒，超过核验器的 5 秒限制。该组提前结束，未做结束记忆回读。停止原因和操作者无法从状态推断。
- resident-e099ad8，二进制 752fbbc1。从 04:59:14 开始，截至 05:26:15 仍为 observing，1,620 秒、55 个样本、28 轮、0 次建连错误、0 个采样缺口、最大时钟偏差 0.22 秒。应用句柄 167 至 169，线程 18 至 22，私有提交量 5.137 至 5.324 MiB，TCP 4 至 5 条，PG 已连接 2 至 3 条。系统 TIME_WAIT 峰值 5,898，涉及测试端口的峰值 3。仅查阅状态，没有停止该组。
- a290714、e533f6a、e5fb109、f795f94 目录均已停止，不拼接运行时间。上述构建都早于本次 RC3a 修改，均未完成 24 小时。回环模型不等于真实供应商。这些样本能区分测试端口与系统整体的压力，不能倒推 RC1 事故当时的端口归属，也不足以证明 4 GiB 主机的长期稳定性。

使用 python -B scripts/rc3-soak-review.py I:/yunqi-iii/soak/resident-e099ad8 I:/yunqi-iii/e099ad8.exe 再核验，05:26:45 UTC 的 1,650 秒快照显示二进制哈希匹配，心跳新鲜，状态 observing，最大间隔 30.016 秒，合计工作集峰值 189.558 MiB。28 次模型请求和 2 次列表探测共用 1 条 TCP 连接。回环端到端延迟 P95 为 6,460.17 毫秒，样本少且环境有并发编译，不能将其解释为模型性能达标。尚无结束记忆回读或连续 24 小时通过证据。
