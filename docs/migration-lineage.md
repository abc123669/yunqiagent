# 3.0 与 main：先辨认迁移历史，再选库

**编号相同不等于同一次迁移。** 3.0 的 029 是 `029_companion_threads.sql`，main 在 [#158](https://github.com/abc123669/yunqiagent/pull/158) 引入的 029 是 `029_life_reminder_repeat.sql`。前者建立伙伴时间线，后者增加重复提醒。两条已发表的历史都保留；本分支没有将它们原地合并，也不会转换已有的重复提醒。

## 在任何写入之前

先确认正在使用本分支构建的二进制，按正常配置方式选择**隔离测试库**。请核对当前目录的 `.env`、用户配置和 `DATABASE_URL` 指向同一个预期目标，不要把口令写在命令参数、日志、聊天或工单里。

```bash
yunqiagent migrate --check
yunqiagent migrate --check --json
```

这两条命令只打开只读事务，不运行 SQLx 迁移器，不创建迁移表，也不读取聊天、提醒内容或任务正文。只核对当前目标模式、有限的表/列标记和 `_sqlx_migrations` 的 `version`、`success`、`checksum`。如果迁移表存在，审核账号需能读这三列，并有目标模式使用权。常规 CLI 连接及隐式迁移也会在使用不兼容的库前停止；独立的 Nexus 只读桥仍仅读授权的投影视图，不需要迁移表权限。

- 退出码 0、`compatible: true` 表示**现有历史可作为本分支前缀**；只有 `next: null` 且兼容，才表示当前程序没有后续迁移。不是可发布或库结构完整的证明。
- 失败返回非零。用 `--json` 时，结果写到标准输出，错误说明写到标准错误。不要丢弃退出码或把读失败解释为空库。
- `verified_through` 是从第一项起逐项校验通过的最后版本，不是数据库宣称的最高版本。`target` 是本程序内嵌的最高版本。冲突时 `next` 一律为空，`conflict_at` 仅在能定位时提供。
- 预检只代表一个时刻的快照；不取得长时间维护锁。**不要让两个发布分支连同一库并发迁移**。真正执行迁移时仍会经过 SQLx 的锁与校验。预检不替代备份、恢复演练、权限检查、扩展版本检查或对全部对象的审计。

## 根据结果选择路径

| 状态 | 接下来做什么 |
| --- | --- |
| `empty` | 未发现业务表。先确认没有连错库，且是专门为 3.0 准备的独立数据库。 |
| `shared_pre_029` | 与当前内嵌历史一致的 001 起连续前缀，至多到 028。先在隔离副本验证。升级后不要让旧程序继续写该副本。 |
| `companion_3` | 属于本分支。若有待执行项，先备份并在副本升级；再用 `--check` 确认 `next` 已空。 |
| `main_repeat_029` | **停止混迁**。保留原库、原程序及原有提醒，由原分支管理。另建空库试用 3.0，不复制调度状态或授权。 |
| `unknown_029`、`checksum_mismatch` | 来源或字节不符。核对构建版本、已发布源码和换行格式，不要手改历史、文件或校验值。 |
| `failed_migration`、`version_gap`、`unknown_version` | 迁移中断、不连续或版本未知。查恢复记录，匹配原版本和完整备份；不要补写伪造记录或降级。 |
| `schema_conflict`、`schema_ambiguous`、`untracked_schema` | 关键标记与账本不符、目标模式不明确或存在没有账本的表。检查目标库、`search_path` 和备份。 |
| `unavailable` | 不能可信读取。先核对连接与上述最小读取权限，不能视为已通过。 |

识别 main 的依据是提交 [982aa4f](https://github.com/abc123669/yunqiagent/blob/982aa4f6f5f510eb2e5dfc9037a4cd5be6f3637a/crates/yq-db/migrations/029_life_reminder_repeat.sql) 对应 SQL 的 SHA-384（LF、CRLF 两种均**拒绝**）。其他字节也会拒绝，不用标题猜测来源。通过校验则必须与本程序内嵌的原始字节校验值逐项一致。

## 两条分支需要同时保留时

1. 原分支继续使用原库。保存原二进制、原配置和可恢复的数据库备份；不要把原库当成新库的试验场。
2. 为 3.0 **单独创建一个数据库**（含可用的 pgvector 扩展）及只针对它的账号。分开配置目录、数据目录和端口，保持测试实例的消息通道和自动投递关闭。不要只在同库另建几张表。
3. 在只指向新库的终端运行 `yunqiagent migrate --check`，确认是 `empty`。没有准备迁移就到此停止。确认是新库后运行 `yunqiagent migrate`，再检查 `yunqiagent migrate --check --json` 应为兼容的 `companion_3` 且 `next` 为空。
4. 先用合成数据在新库验证 `yunqiagent companion desk`。旧库不会因此迁入任何用户记录；本分支没有经过验证的 main → 3.0 在线搬运器。需要保留旧库时继续隔离，不把未知状态的提醒、会话、授权或任务当成可直接导入的数据。
5. 试用不合适时停止新实例，保留两个库各自对应的版本；不要把旧程序指向已升级的新库。

## 开发者复查

```bash
cargo build --locked -p yq-cli
python3 -B scripts/migration_lineage_smoke.py --binary target/debug/yunqiagent
```

脚本在非 root Unix 环境新建仅回环的临时 PostgreSQL（需 pgvector、`initdb`、`pg_ctl`、`psql`），不接受外部连接地址。它执行仓库真实的 001–028 SQL，在其克隆库中用 main 的真实 029 校验值和合成重复提醒列构造分叉，再分别验证直接迁移、自动迁移、桌面读取和两个独立数据库。它也验证空库不建表、仅账本权限的只读账号、缺失/失败/混合状态。**不是**对 main 程序或生产数据的实测。

### 使用上游原始 SQL 演练两份恢复

若本地 Git 已有 #158 合入时的提交，并已安装与测试 PostgreSQL 匹配的 `pg_dump`、`pg_restore`，可在项目根目录执行以下命令。不会切换分支或合并源码。重定向仅生成临时 SQL 文件，不指向任何生产库：

```bash
git cat-file blob 982aa4f6f5f510eb2e5dfc9037a4cd5be6f3637a:crates/yq-db/migrations/029_life_reminder_repeat.sql > target/main-158-029.sql
python3 -B scripts/migration_lineage_smoke.py --main-158-sql target/main-158-029.sql
```

该模式只接受上述 Git 对象的原始字节，校验不符则在初始化测试集群前停止。脚本在独立的 028 副本运行官方 SQL，创建一次、每天、工作日三类合成提醒，并构造对应的 SQLx 迁移记录。另一份 028 副本用 3.0 CLI 迁移，加入一条有来源的手记预约和一个旅程接力点。然后：

1. `pg_dump` 分别生成两个逻辑备份，`pg_restore --single-transaction` 分别恢复进同一隔离集群内的**两个空白新库**。
2. 比较两条分支各自的迁移记录、提醒行及对象名摘要；核对 main 的重复规则约束与三类提醒。3.0 的常规迁移、手帐、LIFE 读取和桌面请求必须继续拒绝 main 恢复库。
3. 复查 3.0 恢复库可再次运行迁移，手记来源、回访号、到期时间、旅程与接力内容仍一致。临时数据库和测试备份随夹具销毁。

此演练不运行 main 二进制，不复现跨主机角色、配置或扩展差异，不模拟用户生产数据，也不证明任意备份均可恢复。
