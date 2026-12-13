# 让 Nexus 只读被选中的手帐视图

适用：YunqiAgent 3.0、**同一条 3.0 迁移历史**的 044 及后续版本、`yunqi.nexus/1`。迁移 044 新增五个可单独授予的读取视图和一个内部辅助视图，不创建账号，也不向部署角色自动授权。数据库未迁移、缺少视图或没有相应读取权限时，桥返回 `storage`，**不会退到读取底表的旧查询**。不需要读手帐就不要提供数据库连接。

| 桥接范围 | 只授权这一张视图 | 能看到什么 |
| --- | --- | --- |
| `home` | `public.companion_nexus_home` | 可见旅程数量、跟进摘要数量（最多五条）、待审作品数量、排在首位的一条旅程及下一步 |
| `today` | `public.companion_nexus_today` | 最多八条可见旅程的话题、步骤、期限与完成/等待计数 |
| `inbox` | `public.companion_nexus_inbox` | 最多五条当前有效的跟进提示，未结事项不引用原话 |
| `pickup` | `public.companion_nexus_pickup` | 本人明确交接的当前方向、步骤、关联工程目标状态及是否出现变化 |
| `manner` | `public.companion_nexus_manner` | 最多三十条有效沟通偏好，包括适用话题、类型、支持记录数和最近日期，不含原话、散列、来源编号或会话标识 |

**话题、步骤和主动交接的方向仍可能是个人信息。** 只给本人控制的 Nexus 授权，并且只选需要的范围。这些视图不开放聊天存档、手记、回访、回归简报、年轮经历或作品正文。暂停、休息、已静音话题及其有依据的别名不参与旅程列表。新桥的首页不再顺带显示称呼、记录天数、个人经历或草稿标题。

## 本机配置

1. 使用独立数据库或现有 3.0 库的隔离备份核对版本，先备份再由迁移账号升级。先按 [只读预检说明](migration-lineage.md) 分辨迁移历史，尤其不要把带 `029_life_reminder_repeat.sql` 的 main 库直接交给 3.0。
2. 请数据库管理员准备**全新、单用途**的读取角色。它不应拥有数据库对象、超级用户、建库建角色、写入、绕过行级策略或继承宽权限。只允许连接目标数据库并使用 `public` 模式；审查继承的角色、`PUBLIC` 及默认权限。视图由可信的迁移所有者持有。旧角色原来能读会话时，仅新增视图授权不会自动收回旧权限。
3. 例如只开放今日与跟进，先在隔离库替换角色占位名并由管理员审核：

```sql
GRANT USAGE ON SCHEMA public TO nexus_reader;
GRANT SELECT ON public.companion_nexus_today, public.companion_nexus_inbox TO nexus_reader;
```

   不要授予 `companion_nexus_visible`、`sessions`、`memories`、`companion_sources`、`companion_threads`、`companion_ready`、`companion_tuning` 或全库/全模式读取。不要为修复缺权限改用迁移账号。若旧配置曾给宽权限，切换到新角色后，另由管理员审查旧角色的授权与连接。
4. 只为本机受控的读取子进程提供 `YQ_NEXUS_DATABASE_URL`，不在命令行、日志、请求、聊天或代码里写入口令。聊天请求无需此变量。桥强制会话只读并限制语句时间；**数据库实际授予的权限**才是边界。桥的 `hello` 表示协议支持的范围，不是部署角色已获准的证明。Nexus 的可见范围应与该角色一致。
5. 可以从 `psql` 用该角色核对有效表列权限。下列语句仅列出当前角色在 public 模式下有任意列读取权限的对象，预期只见获准的视图；不检查其他模式、写权限、函数或其他角色切换能力。

```sql
SELECT c.relname FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
WHERE n.nspname='public' AND c.relkind IN ('r','v','m','p')
  AND has_any_column_privilege(current_user,c.oid,'SELECT')
ORDER BY c.relname;
```

## 可复现的隔离检查

在安装了 PostgreSQL、pgvector 并可调用 `initdb`、`pg_ctl`、`psql` 的非 root Unix 环境中，构建 CLI 后运行：

```bash
python3 -B scripts/nexus_reader_smoke.py --binary target/debug/yunqiagent
```

可另加 `--previous /path/to/043/yunqiagent` 复查旧库先拒绝读取、原有手记保留及重复迁移。脚本自己初始化、停止并丢弃只监听回环的 PostgreSQL 集群；用隔离测试账号和回环模型记录器，不读取已有连接配置。测试每个范围单独可用、其他四个范围仍不可用、普通底表没有列权限、读前读后十二张表不变、偏好改口或证据移除、暂停与别名静音，以及撤销授权后下次读取立即停止。不是对实际部署角色的认证。
