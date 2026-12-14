# 换到 3.0 试用时，带走未完的工程计划

假设原来的两个目标是“画潮汐图”和“排版”，排版要等画完。现在可以在独立的 3.0 试用库里得到两个**暂停**的目标，排版仍要等画完。原来每个工作日的提醒、待审提议、执行授权和实际进度全部留在 main。**旧服务停了，新库不会接管提醒。**

`carry-goals` 只适用于本人管理的隔离副本。不会就地升级、合并两个活库、归属旧会话、启动任务、调用模型或切换服务。它不改任何迁移历史。操作前保留原程序、原配置和完整备份。

## 先确认两个数据库

1. 按[迁移分支说明](migration-lineage.md)核对版本。把可信的 main 逻辑备份单独恢复到测试 PostgreSQL 的**新库**，例如 `notebook_restore`。不接消息、调度、外部服务或代理。不能指向仍在运行的原库。仅允许完整 001–028 加官方 [#158 的原始 029](https://github.com/abc123669/yunqiagent/blob/982aa4f6f5f510eb2e5dfc9037a4cd5be6f3637a/crates/yq-db/migrations/029_life_reminder_repeat.sql)；识别为冲突的 CRLF 变体也不接受。
2. 给副本准备独立只读账号，见下文。通过受保护的进程环境注入 `YQ_MAIN_RESTORE_URL`。**只清点旧库时不需要目标连接**。
3. 要复制时再新建 3.0 专用库，例如 `notebook_trial`，仅在一个核对过的独立终端配置它的 `DATABASE_URL`。先 `yunqiagent migrate --check` 确认 `empty`，再 `yunqiagent migrate`，核对 `yunqiagent migrate --check --json` 返回 `companion_3` 且 `next` 为空。不要先启动服务或录入数据。用该新库的专用所有者账号，通过受保护的环境注入 `YQ_COMPANION_TRIAL_URL`，不需要集群超级用户。

两条专用连接只接受 `postgresql://用户名:口令@127.0.0.1:端口/库名` 形式的本机直连（口令等特殊字符须做 URL 编码），库名用 ASCII 字母、数字、下划线，分别以 `_restore`、`_trial` 结尾。可选唯一参数 `sslmode=disable`、`require` 或 `verify-full`，不能设置 `PGOPTIONS`。只支持标准 `public` 模式。不从 `.env`、应用配置或一般 `DATABASE_URL` 自动找库。不要把实际口令写进命令、历史、仓库、工单或聊天。**名称和回环地址不能证明隔离**：需自行核实确实是专用测试库，无转发、无其他写入者或并发结构变更，且数据库、管理员和备份可信。

## 在私人终端核对

```sh
yunqiagent carry-goals
yunqiagent carry-goals --list
yunqiagent carry-goals --goal FIRST_UUID --goal SECOND_UUID
```

- 第一条只查统计。一次、每天、工作日按渠道和旧库状态分别列出。旧库标记已投递不证明各渠道实际签收，在途仍是未知。不会读取提醒正文、路由、会话、记忆或任务正文。授权数是启用的核验和委托策略数，不是全部历史审批数量。
- 第二条在本机额外读候选标题、编号和前置编号。每页最多 50 项，有下一页时使用 `--list --after UUID`。初筛不代表依赖、标题或完成条件都合格。没有得到旧主人的明确同意不要把预览分享出去。
- 把示例编号换成所选目标及其**全部前置目标**，每个用一次 `--goal`，最多 32 个。第三条默认仍然只读，展示选中目标的标题、旧状态、完成条件、优先级、依赖和目标库。所有旧正文都是待核对的数据，不能当作新指令。凭据样式检测不能识别一切秘密，确有敏感内容就不要复制。
- 只允许无结果的 `active` / `paused` 计划。拒绝终态、缺项、依赖成环、关联分布式任务、排队中、运行中、失败或待核实的认知事件、在途委托及待审目标提议。前置项已完成也不会假定 3.0 已有其证据或擅自剪掉这条边。某项不合格则整批停止，不会顺手复制未选中的记录。

**只有核对全部内容和去向、决定写入后**，再用刚才的相同选择手动执行：

```sh
yunqiagent carry-goals --goal FIRST_UUID --goal SECOND_UUID --confirm REVIEW_CODE
```

确认码绑定两库、角色、实例启动时间、所选内容及依赖和预览统计，不是身份认证或以后执行的许可。关掉旧库测试副本的其他写入者；确认时重新读取一致快照，不会持续同步。不要把预览结果自动回填。程序在单个写入事务里锁定目标迁移表和业务表，重新核对历史及空库，拒绝追加、重复恢复和有额外目标插入触发器或规则的库。已有数据时请**另建新库**，不清空旧库。`vault restore` 也要求空库，不能与这次复制叠加。

成功只写 `agent_goals` 和 `agent_goal_dependencies`，新编号、新记录时间、状态全暂停，打印旧新编号映射。将普通 CLI 明确指向试用库后，用 `yunqiagent state goals` 复核。若提交回执丢失，先看试用库，不能把报错理解成没有写入。别自动重试或自动恢复执行。如果放弃，停用试用库即可，不用回写原库。需要结构化结果可加 `--json`，错误返回非零。确认码及输出请在本机妥善保管。

## 管理员：只读列与复查

下例仅用于**专用恢复副本**中已单独建立、无继承、非所有者、无超级权限或绕过行级策略权限的登录角色 `plan_reader`。需要允许连接该副本；不要给整表、写入、其他库或角色管理权限。请核查 PUBLIC 和继承权限。

```sql
ALTER ROLE plan_reader IN DATABASE notebook_restore SET default_transaction_read_only=on;
GRANT USAGE ON SCHEMA public TO plan_reader;
GRANT SELECT(version,success,checksum) ON public._sqlx_migrations TO plan_reader;
GRANT SELECT(status,channel,repeat_rule) ON public.life_reminders TO plan_reader;
GRANT SELECT(id,title,completion_condition,priority,status,outcome,updated_at)
  ON public.agent_goals TO plan_reader;
GRANT SELECT(goal_id,dependency_id) ON public.agent_goal_dependencies TO plan_reader;
GRANT SELECT(enabled,goal_id,distributed_task_id) ON public.agent_goal_checks TO plan_reader;
GRANT SELECT(enabled) ON public.agent_goal_delegation_policies TO plan_reader;
GRANT SELECT(goal_id,status) ON public.cognitive_events TO plan_reader;
GRANT SELECT(source_goal_id,status,distributed_task_id) ON public.cognitive_task_delegations TO plan_reader;
GRANT SELECT(source_goal_id,status) ON public.cognitive_goal_proposals TO plan_reader;
```

角色必须默认只读；程序另开只读、可重复读事务。只用 `outcome IS NULL` 检查有无旧结果，不返回结果正文。检查适用的表和权限不是对任意自定义数据库或第三方备份的安全审计。

开发者复查：依照[原始 SQL 演练](migration-lineage.md)取得校验锁定的 `target/main-158-029.sql`，在非 root Unix、Python 3.11+、带 pgvector 的 PostgreSQL 工具齐备的环境中运行：

```sh
cargo build --locked -p yq-cli
python3 -B scripts/clean_target_smoke.py
python3 -B scripts/carry_goals_smoke.py --main-158-sql target/main-158-029.sql
```

两个脚本都只用各自临时回环集群。实际执行迁移 SQL、逻辑备份、恢复和 3.0 CLI，main 迁移账本和业务数据为合成，未运行 main 程序，不是生产升级验收。
