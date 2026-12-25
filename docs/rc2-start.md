# 云栖，先跟小云聊一句

## 本机试用

解压 Windows x64 包，双击 **Start-Local.cmd**。看到“小云在听”后，回车发一条，可以接着发。输入 `/退出` 结束。下次仍然从同一入口打开。第一次加载模型可能需要几分钟。**Check-Local.cmd** 会在一次性目录里试发两段合成消息，结束后清理试用库，不记入真实试用天数。

这个入口运行与候选同一提交的飞书私聊逻辑。编译时只把飞书 API 构造器指到回环端口，平台出口显示在终端。模型在本机推理，使用独立 PostgreSQL 和独立回调地址。它不连接真实飞书，也不启动 Master、Hub、Worker 或外部执行器。关掉窗口就收不到通知，待处理的明确提醒在下次启动时核对。建议用 `/退出`，让在途消息收尾。

本机需有 Python 3.10 以上、带 pgvector 的 PostgreSQL 工具和 Ollama。启动程序只用 Python 标准库，不下载模型。已在此机找到这些组件。默认使用已安装的 `rafw007/qwen35-claude-coder:4b`。要更换本机模型，先查看已安装标签，再在 PowerShell 中设置环境变量。同一个试用目录保留同一份历史。

```powershell
$env:YQ_TRIAL_MODEL = "qwen3-8b-fast:latest"
.\Start-Local.cmd
```

找不到数据库程序时，在当前 PowerShell 设置 `YQ_TRIAL_PG_BIN` 为包含 `pg_ctl.exe`、`initdb.exe` 和 `psql.exe` 的目录。默认数据位于 `%LOCALAPPDATA%\YunqiAgent-Homecoming-II\trial`。可用 `YQ_TRIAL_ROOT` 指向另一个独立空目录。目录含原话、数据库和本机连接凭据，请按私人资料保护。别把目录发给别人。试用记录 `trial-days.json` 只按版本、本地日期计入站条数。使用天数无法证明你喜欢它。

## 试着正常说话

可以只说半句。明显未完的片段通常最多等下一条 2.2 秒，整组合并上限 5.2 秒，最多 6 条，完整问句直接处理。只有同一会话、同一发信人的文字会合并。不同话题、附件、斜杠命令和较长停顿可能分开处理。明确要求分条且回复确实有两三行时可分开发。停下旧稿不会撤销已经完成的操作。

提到某个计划、试过的步骤、没做成的结果或放弃之后重新开始，都可以直接说。要留一条确认过的长期事实，用下列命令。命令中的示例文字请替换成你自己的。

| 操作 | 发送的消息 |
|---|---|
| 确认一条事实 | `/记住 新约定的完整内容` |
| 核对记录 | `/记忆` 或 `/记忆 片段` |
| 更正一条唯一匹配的当前记忆 | `/更正 旧片段 => 完整新事实` |
| 删除当前会话中的匹配片段 | `/忘记 旧片段` |
| 同时指定几个明确别名 | `/忘记 旧片段 || 别名一 || 别名二` |
| 允许新核验结果主动联系 | `/主动 开` |
| 查最近一次主动联系的依据 | `/主动 依据` |
| 撤销待发跟进，保留以后接收的设置 | `/主动 撤销` |
| 关闭主动联系 | `/主动 关` |

**遗忘会实际删除或清理数据。** 每个有效片段至少两个字符。请尽量用具体的原文，别用过宽的词。明确的“请忘记…”等说法也会触发。无法仅凭意思找全所有旧改写。清除相关内容后，已关联的待办和匹配内容的待发提醒也可能被清理。关闭主动联系不会取消你明确设置的提醒。

短答只会确认本人刚要求先核对、已经成功送达且未过期的单项完成操作。清单版本变化、间隔其他命令或超过十分钟时需要重新说明。模糊待办不会自动变成操作授权。更改提醒只允许定位到原私聊中唯一匹配的一条。

## 启用真实飞书之前

主程序是 `yunqiagent.exe`。不要把 `local` 里的试用程序当作真实飞书服务。新装时先准备独立 PostgreSQL 数据库和 pgvector，连接和模型使用已经授权的环境变量或私有配置。按以下示例在当前窗口设置独立 HOME。不要把真实密钥写进脚本、命令历史、Git 或交付包。

```powershell
$env:HOME = Join-Path $env:LOCALAPPDATA 'YunqiAgent-Homecoming-II\feishu'
New-Item -ItemType Directory -Force -Path "$env:HOME\.yunqiagent" | Out-Null
.\yunqiagent.exe migrate
.\yunqiagent.exe serve-feishu --bind 127.0.0.1:17942 --allow-chat $env:YQ_CHAT_ID
```

运行前，确保 `DATABASE_URL` 已指向新库，`YQ_LLM_BASE_URL`、`YQ_LLM_MODEL`、`YQ_LLM_API_KEY` 指向你许可接收私聊的服务。飞书凭据通过 `YQ_FEISHU_APP_ID`、`YQ_FEISHU_APP_SECRET`、`YQ_FEISHU_VERIFICATION_TOKEN` 提供。启用加密时还需 `YQ_FEISHU_ENCRYPT_KEY`。上例的 `YQ_CHAT_ID` 是你在当前窗口提供的明确私聊目标。第二个已授权目标再加一项 `--allow-chat`。无个人白名单就不启动。不要使用真实群聊测试。

由自己控制的 HTTPS 反向代理转发到 `/feishu/event`。**同一应用只能有一个有效回调入口**。先用单独测试应用，正式切换时停旧入口并核对在途投递，避免两个版本同时消费。不要让试用实例连接旧驻留测试或生产数据。若平台应用或私聊对方身份发生变化，程序拒绝复用已绑定的旧身份。

## 从 RC1 升级和回滚

1. 升级前固定到 RC1 034。保留原程序与配置。先完成在途核对，在维护窗口备份数据库、原 HOME 下的 `.yunqiagent`、人格文件及通知目录。备份要放在受保护的位置。以下命令使用已设置的 PostgreSQL 连接环境，库名和快照路径由你指定。不要在生产库上运行测试脚本。
2. 将快照恢复到另一个空库，检查分区、扩展、权限和记录。只在副本执行新程序迁移。成功后应为 036，原 001–034 校验值保持不变。先做功能验收，再切换唯一回调。旧库有新写入时需要重新同步后再切。
3. 回滚先停新版，核对 `review`、`interrupted_review` 及外部实际已执行的提醒。恢复 034 快照到独立库，换回原配置与 RC1 程序，恢复唯一回调。不能让 RC1 直接打开 036。快照之后的聊天、待办、撤销、遗忘和投递记录需要单独核对，否则会丢新数据或让旧资料复活。

```powershell
pg_dump -Fc -f $env:YQ_BACKUP_FILE $env:YQ_RC1_DB
createdb $env:YQ_RC2_DB
pg_restore --exit-on-error --no-owner -d $env:YQ_RC2_DB $env:YQ_BACKUP_FILE
# 确认 DATABASE_URL 已切到刚恢复的副本，再执行
.\yunqiagent.exe migrate
psql -X -d $env:YQ_RC2_DB -c "select max(version) from _sqlx_migrations where success"
# 仅需要回滚时，在新建的回滚库恢复旧快照
createdb $env:YQ_ROLLBACK_DB
pg_restore --exit-on-error --no-owner -d $env:YQ_ROLLBACK_DB $env:YQ_BACKUP_FILE
```

Gemini 的 031 是另一条迁移历史。不要在该库上套用这条升级路径、拼接两套 SQL 或手改校验表。

## 让小云在合适的时候联系你

默认关闭。真实飞书进程须明确启用 Life（例如启动前设置 `$env:YQ_LIFE_ENABLED='true'`）。用户在本私聊发送 `/主动 开`，操作员另外授权一个具体指标。仅授权这一项，不能让聊天模型自行注册数据源。以已验证私聊、已有授权的数值观测为前提，命令结构如下。单位、标签、来源、数值和阈值都应来自实际测量。**不要为了测试向真实用户推送虚构数据。**

```powershell
.\yunqiagent.exe state observe $env:YQ_SUBJECT $env:YQ_METRIC --value $env:YQ_BASE_VALUE --evidence observed --source $env:YQ_SOURCE
.\yunqiagent.exe state watch-metric $env:YQ_CHAT_ID $env:YQ_SUBJECT $env:YQ_METRIC --topic $env:YQ_TOPIC --unit $env:YQ_UNIT --min-change $env:YQ_MIN_CHANGE
# 本人聊到此主题且确实留待以后时，才会保留关注。下一次实测后写入正确的旧版本号
.\yunqiagent.exe state observe $env:YQ_SUBJECT $env:YQ_METRIC --value $env:YQ_NEW_VALUE --evidence observed --source $env:YQ_SOURCE --expected-revision $env:YQ_PREVIOUS_REVISION
# 需要撤回这一项授权时
.\yunqiagent.exe state unwatch-metric $env:YQ_CHAT_ID $env:YQ_SUBJECT $env:YQ_METRIC
```

仅比较同源数值变化，差值达到阈值不意味着原因已证实。指标定义、样本口径、来源标识与单位由操作员维护。用 `state world` 核对现有版本。没有可信基线时不会凭空给出改善结论。没有新增观测时不生成追问。原有的精确目标核验也继续受相同门禁保护。

自主联系限本地 07:00–22:00 内，同时受自定义勿扰、忙碌、预算与权限约束。每日上限是同一数据库所有私聊合计一次，保守地把回执不确定的尝试也算进去。试用端主动输出只在本机。真实试用期请记录你主动打开小云的时间、是否有上下文缺失、哪句让你想聊下去。没有自然机会的主动联系保持待验。
