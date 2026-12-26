# Homecoming III RC3a 升级与回退

## 048 维护窗口

从 RC3 的 046 继续。047 增加输入代次、提醒会话关联、按会话计算的每日主动联系上限、暂时勿扰和已失效提案撤销。048 增加按范围的历史、双字 GIN 和嵌入候选索引。旧行的来源代次保持 NULL，任何旧任务都不能自动借用新代次进行变更。迁移事务局部放宽语句超时至 30 分钟、DDL 锁等待限制为 30 秒。需要事先核算空间、WAL、全量索引构建和写入暂停时间。本次没有对生产库或生产数据规模做压测。

升级后，一套库每个通信渠道使用单一权威名单。Telegram 和飞书启动会撤销本端已不在允许名单中的跨端关联，包括尚未完成的邀请。若有多个互不相交的白名单，先分库并核实成员绑定。旧的无人领取任务、未知投递及 review 提醒不应自动重放。人工核对后才可改期或取消。迁移后产生的新消息或已执行动作不能靠恢复旧库自动合并或撤销，请保留切换后的快照。

测试过程第一次 v34_intact 把新加的空列与旧行的缺列判成差异。复核后，脚本仅在新添字段为空时投影掉该字段，保留所有旧列、非空回填和完整 SQLx 历史比较。四套旧程序和真实 pg_dump、pg_restore 的 35 项核对记录见 rc3a-migration-results.json。复测命令可在原脚本五个参数后再加 RC3 046 程序路径。

## 升级前先确认来源

仅在独立维护窗口操作。先让所有实例停止接收消息，停掉服务、Worker、定时任务和主动联系，核对待确认的外部操作。不要让新旧二进制轮流连接同一库。旧库、备份、配置及诊断输出都可能含私人资料，放入加密磁盘和仅管理员可读目录。以下流程使用隔离副本，不改生产库。

用专用只读账号将源库地址放进进程环境变量 `DATABASE_URL`，在完整源码目录运行 `python scripts/rc3-migration-inspect.py`。需要 Python 3.10+ 和 psycopg 3。它启用只读事务，只检查表目录、SQLx 版本、成功标记及校验值，输出不含 URL、会话或消息。退出 2 就停下，退出 0 仅表示记录与已知历史相符。检查不是完整的结构审计。

| 原库 | 对应历史 | 升级结果 |
| --- | --- | --- |
| 空库、Homecoming 公共前缀含 RC1 034 | 保留已有版本 | 035–039 上下文，040–041 RC2 |
| 上下文分支 035–039 | 035 为 context sources | 接着补齐上下文及 040–041 RC2 |
| RC2 035 或 036 | 035 为 private threads | 保留 RC2 035–036，按原始依赖顺序补 037–041 上下文 |
| 已合流的两种历史 | 035–041 编号不同，七份 SQL 内容相同 | 042 起使用同一份迁移，重复运行校验但不重放 |
| feat/v3.0、yunqiagent-3.0、混合或异常记录 | 旧 3.0 分支分别从 028、029 开始分叉 | 停止自动升级，见下文只读旧档 |

RC2 的 private threads、erase epochs 文件复制为 040、041 时未改 SQL 字节。旧库的行、版本号、描述、校验、安装时间均保留。应用先取得 SQLx 的 PostgreSQL 会话锁，在单个事务里验证整段历史及执行增量，失败回滚整次升级。应用连接在结束或取消时关闭。仅 001–030 允许按原文件精确匹配 LF / CRLF 历史序列化。遇到缺号、错误校验、未成功行、未知未来版本或 DDL 冲突立即停止并核对来源。禁止编辑 `_sqlx_migrations`、跳过校验、仅按最高版本判断或直接使用 `sqlx migrate run`。后者不会识别两种历史。新增 SQL 必须保持 LF 并支持事务。

042 增加 OneBot、QQ 官方机器人及带会话约束的消息关联，扩展遗忘栅栏和摘要失效。043 保存工具回执，删除来源时级联删除。044 避免仅投递确认变动清掉摘要和引用。045 为桌面 SSH 与 TUI 分别添加通道、摘要失效和派生写入保护。046 替换原文检索键函数，保持旧键语义，避免重复拆分长文本。已有索引不重建。内容、角色变动和删除仍会失效。既有跨平台授权不扩展至 QQ。031 将旧的、结果不明的远程提醒纳入 review，需人工核实，不能自动重发。

## 备份、隔离升级和回退

1. 保留旧二进制、完整 HOME 配置和人格文件、服务环境及插件版本，记录原数据库名、PostgreSQL 和 pgvector 版本、所有者、角色、权限、时区和字符集。数据库外的密钥另做受保护备份。为自定义格式备份、两个独立副本、原文索引和 WAL 留足空间。使用匹配的 PostgreSQL 工具和受限密码文件。不要把密码放在命令行、源码或日志。
2. 下面用 POSIX shell 举例。PGHOST、PGPORT、PGUSER 由维护人员显式设置，`SOURCE_DB` 是核实后的库名。先只读备份，备份目录须全新，禁止覆盖旧文件。完整集群角色和扩展需预先单独准备。Windows 用相同的 PostgreSQL 命令和 `Get-FileHash` 验证副本。不能仅用 `pg_restore -l` 判断备份可用。

```sh
set -eu
umask 077
mkdir rc3-backup
pg_dump -Fc --file=rc3-backup/before.dump --dbname="$SOURCE_DB"
pg_restore -l rc3-backup/before.dump >rc3-backup/before.list
sha256sum rc3-backup/before.dump >rc3-backup/SHA256SUMS
sha256sum -c rc3-backup/SHA256SUMS
```

3. 切到独立隔离 PostgreSQL 实例，核实 PGHOST 和 PGPORT 已切换，使用独立工作目录，禁止外发消息、连接真实机器人及调用生产工具。使用与原库匹配的角色和扩展。以下名字仅供演示，创建遇重名必须停下。先恢复两个新副本，用旧程序核对 `yq_prior`，只在 `yq_trial` 运行 RC3。用受保护的环境变量分别指定两个副本的连接地址。务必在同一会话确认 PG 工具和应用所指的数据库名及主机一致。

```sh
set -eu
createdb -T template0 yq_prior
createdb -T template0 yq_trial
pg_restore --single-transaction --exit-on-error -d yq_prior rc3-backup/before.dump
pg_restore --single-transaction --exit-on-error -d yq_trial rc3-backup/before.dump
DATABASE_URL="$PRIOR_URL" "$OLD_BIN" migrate
DATABASE_URL="$TRIAL_URL" python scripts/rc3-migration-inspect.py
DATABASE_URL="$TRIAL_URL" "$RC3_BIN" migrate
DATABASE_URL="$TRIAL_URL" "$RC3_BIN" migrate
DATABASE_URL="$TRIAL_URL" python scripts/rc3-migration-inspect.py
```

4. 空库需 PostgreSQL 已安装 vector 扩展文件且迁移账号有创建权限。首次只需在新库运行 `migrate`。大库的 sessions 原文 GIN 索引会扫描旧记录，默认单语句超时 15 秒可能不足。先在副本实测空间、锁等待与耗时，如需延长仅在迁移进程设置 `YQ_DB_STATEMENT_TIMEOUT_SECS`。失败后重新只读检查，确认记录与备份一致后排查，避免反复重试。
5. 在每个副本使用 `psql -X -v ON_ERROR_STOP=1` 检查下列结果。逐行比对原有版本和校验值。目标应为连续的 001–048，旧版本成功记录全部保留。核对会话、权限、已更正的记忆、图片留存时间、撤回状态、待办与提醒，尤其是处理中的 inbox、用户授权和 review。数据库宕机、真实发送与恢复中的外部副作用不能仅靠数据库还原判定。

```sql
BEGIN READ ONLY;
SELECT version,description,success,encode(checksum,'hex') FROM _sqlx_migrations ORDER BY version;
SELECT role,count(*) FROM sessions GROUP BY role;
SELECT kind,count(*) FROM memories GROUP BY kind;
SELECT status,count(*) FROM life_reminders GROUP BY status;
COMMIT;
```

6. 额外保存升级后的 `after.dump`，恢复到另一空库，重复迁移和校验。正式切换前保持原库可用且停写，只有经过批准才切换服务。若需回退，先停止所有写入，保留故障现场和新数据快照，再把旧程序、旧配置和旧副本一起切回。切换后如已有新活动，旧备份会丢失新增消息和后来的撤权、遗忘记录。需先审查增量、重新落实撤权和删除、对账外部回执，核实之前维持离线，禁止自动补发或回放工具。没有通用无损降级 SQL。

## 旧 3.0 的只读旧档

旧版 `0974ea1` 含 partner_evolution 和 compaction_checkpoints，旧版 `b3971410` 含独立的多端回执、身份来源字段和同名 companion_threads 视图。旧版状态没有可靠的一对一映射。检查脚本仅用首次分叉文件指纹标识来源，不保证后续记录也完整。按上述步骤保留全库 dump 和独立恢复的旧档，用只读角色核对原始数据与未完成任务。示例只返回聚合计数，不泄露正文。

```sql
BEGIN READ ONLY;
SELECT count(*) AS stored_messages, count(DISTINCT session_id) AS conversations FROM sessions;
SELECT count(*) AS stored_memories FROM memories;
SELECT status,count(*) FROM life_reminders GROUP BY status;
SELECT to_regclass('partner_outbox'),to_regclass('compaction_checkpoints'),
       to_regclass('companion_events'),to_regclass('companion_tickets');
COMMIT;
```

保留原始库及备份，不把旧 checkpoint、outbox、全局会话或静默用户映射进新入口。当前未提供两条旧 3.0 历史的自动语义转换。需要单独确认身份归属、私聊或群边界、撤权记录及提醒送达状态后才能设计导入。

## 验证与复现

- `docs/rc3a-migration-results.json` 记录此次演练。报告 SHA-256 依次对应 RC1、RC2、上下文版、RC3 046 和本次 RC3a。PostgreSQL 17.12，pgvector 0.8.7，Windows x64。独立回环数据库，合成数据。空库 48 份 SQL 原始字节与内嵌校验一致。四份旧程序分别建 034、036、039、046 库。每库种入合成消息、记忆、会话、提醒与 consent，另覆盖 RC2 关注与 epoch、上下文原话权限、图片记录和时间边。升级后比对已存在的全部迁移字段及选定业务表的完整行，核对两条路径的迁移描述与校验集合一致，重复升级、备份恢复、旧版回退后再核对。未做真实用户数据或大库性能验收。
- 在独立的全新 PostgreSQL 测试集群中配置 `HC_DISPOSABLE=yes`、`PGHOST=127.0.0.1`、`PGPORT`、`PGUSER`、`PGPASSWORD`，账号需建库权限。Python 3.10+、psycopg 3 及 PostgreSQL 命令在 PATH 可用。运行 `python scripts/rc3-migration.py RC1.exe RC2.exe Context.exe RC3a.exe result.json RC3.exe`。脚本只使用自行创建的随机隔离库，结束删除这些库。不要对生产或共享集群运行。
- `cargo test -p yq-db --locked` 覆盖两种前缀及混合、缺号拒绝。三个真实数据库回归各用单独全新隔离库并设置对应 `YQ_TEST_DATABASE_URL`，依次运行 `cargo test -p yq-db --locked --test upgrade_db -- --ignored`，再将测试名换为 `homecoming_upgrade` 和 `rc3_upgrade`。本次均通过。包括 011 / 029–030 旧数据与换行兼容、错误校验拒绝、在 042 故意制造 DDL 冲突后整体回滚、并发升级、两个 QQ 渠道的引用越界拒绝、仅送达变化时保持引用、改写角色或内容及删除后的失效、过期 epoch 写入拒绝。
- 另在两个新库逐份执行 `0974ea1` 的 29 份 SQL 和 `b3971410` 的 41 份 SQL，按文件字节构造对应的合成 SQLx 台账。检查脚本分别识别首个分叉点 028、029。候选程序都拒绝迁移且历史台账未变。此项是旧 SQL 回放，未运行旧 3.0 二进制。
