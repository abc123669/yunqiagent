# 小云 · 归途 RC1

2026-12-24 夜间候选。程序源码为本地分支 dev/homecoming-20261224 的 712a0ac57d3ec2e47f39e4d24bf086ec37d1f169，起点 b417c8d1f0af431896f9fd19c97967f3f4951077。后续文档提交不改变程序。迁移最高 034。Windows x64 GNU 未签名调试构建，版本命令仍显示仓库的 0.1.0，请按外附 SHA256SUMS.txt 确认包。试用请先用独立数据库和自己的飞书私聊。

## 最短启动

Windows 包内附 `homecoming.ps1`。在解压目录运行 `.\homecoming.ps1` 只校验程序哈希和版本，不连接数据库、不上线。该命令已在隔离目录实测。按下文配置环境变量后，可选用 `-Action Migrate`、`-Action Feishu -ChatId oc_你的会话` 或 `-Action Resume -ChatId oc_你的会话`。脚本默认关闭 Life，需开启时显式加 `-EnableLife`。也可直接执行下列程序命令。


1. 准备 PostgreSQL 17 与 pgvector，在新库使用有权执行迁移的账户。解压 Windows 包。在同一个 PowerShell 窗口设置配置，尖括号替换为本机的值。真实口令可由自己的密钥管理器注入，避免写进命令历史和源码。为这份候选版使用专属 HOME，已有自定义人格时，把备份中的 persona.toml 复制到该目录下的 .yunqiagent 文件夹。

```powershell
$env:HOME = Join-Path $env:USERPROFILE 'YunqiHomecoming'
$env:DATABASE_URL = 'postgres://<用户>:<口令>@127.0.0.1:5432/<试用库>'
$env:YQ_LLM_BASE_URL = 'https://<兼容模型服务>/v1'
$env:YQ_LLM_MODEL = '<模型名>'
$env:YQ_LLM_API_KEY = '<模型凭据>'
$env:YQ_LIFE_ENABLED = 'false'
.\yunqiagent.exe migrate
.\yunqiagent.exe doctor
```

2. 在飞书后台启用应用机器人和消息接收事件 im.message.receive_v1。把受控 HTTPS 反向代理的 /feishu/event 转发到本机 http://127.0.0.1:8790/feishu/event。只允许自己已经核对过的私聊 chat_id。如果验证令牌或聊天 ID 不正确，先在终端诊断。

```powershell
$env:YQ_FEISHU_APP_ID = '<应用 ID>'
$env:YQ_FEISHU_APP_SECRET = '<应用密钥>'
$env:YQ_FEISHU_VERIFICATION_TOKEN = '<校验令牌>'
# 仅在应用后台启用了回调加密时配置下一项
# $env:YQ_FEISHU_ENCRYPT_KEY = '<回调加密密钥>'
.\yunqiagent.exe serve-feishu --allow-chat '<oc_个人会话ID>'
```

3. 暂无飞书凭据时，直接运行 `.\yunqiagent.exe repl` 验证本地模型和数据。REPL 是有主机权限的本机操作员入口。需要接续已经完成过至少一轮的私聊时，在另一个采用相同 HOME、数据库和模型配置的本机窗口显式运行下列命令。

```powershell
.\yunqiagent.exe repl --session 'feishu:<oc_个人会话ID>'
```

`--continue` 只续接迁移后保存的本地 REPL 会话。/new 开始新的本地 UUID，离开远程接续时会回到操作员工具面。不要在两端同时修改同一份清单。版本冲突会拒绝旧写入，已发生的外部操作无法由数据库回滚。HTTP 接口的 default 标签现在独立，不再接管最新私聊。已有明确标签沿用 UUIDv5，旧版无法归属的全局记忆不自动分给任何人。旧版从未入库的清单无法恢复。

## 可以直接试的五件事

| 操作 | 预期 |
|---|---|
| 在飞书说“还有件事想跟你说”，接着连发两句短消息 | 对未完开场短暂等候，单段最长 650 ms，总计不超过 1.55 秒。普通直接问题不加这段等待 |
| 生成中说“等一下，改成三行” | 抑制未发片段。已获平台确认的文字进入历史。已经发生的工具调用不会撤销 |
| 说“收到，先别回。”，接着问另一个问题 | 首句不调模型、不冒气泡。后一句正常处理 |
| 建三条待办，完成第二条，重启服务后再问进度 | 同一会话恢复全部条目和已完成状态。持久化失败时当前轮不作为成功交付 |
| 让小云设一条定时提醒，用其他会话查询 | 其他会话不能列出或改动它。目标缺失或未确认时检查 review，避免重复下单 |

连发及改口使用有界规则，仍有漏判可能。处理中的请求可等到完成或最长 120 秒。提醒、附件和文字回执是不同链路。私聊、群聊分别是独立范围，同群的获授权成员共享群会话，请勿把私人材料放入群聊。飞书、Telegram、serve-api 只提供 memory、todo、time、ask、remind；Shell、任意文件读写、修改核心人格和委派均关闭。QQ 及独立 Hub、Master、Worker 的原有入口保留。不要为试用启动这些服务。

## 记忆与删除边界

下列操作是直接命令，不经模型，命令原文不进入 sessions。自然语言要求遗忘时，请以明确命令及回显为准。

- `/记住 布样寄到北门` 记录本人确认的事实。模型自己写的内容默认待核实。
- `/记忆 布样` 显示当前会话最近 20 条匹配结果和来源状态。省略片段可查看最近条目。
- `/更正 北门 => 布样寄到东门` 要求匹配唯一记忆。旧值留在失效修订中，新值成为当前事实。旧值的向量随数据库触发器失效。
- `/忘记 布样` 按原文片段精确匹配当前范围，删除匹配记忆、相关修订与候选，删除命中消息所在整轮及本会话所有摘要。短片段可能命中多轮，先查看再删除。清理后退出旧进程也只使用已提交内容重建摘要。

删除不涵盖不同措辞、待办、提醒、授权目标、工具审计、其他入口旧全局记录、平台和模型方留存、WAL 或备份。待处理飞书回调正文只保留至领取；进程长期停用时 queued 可继续留在库中。平台侧的旧消息需按平台规则另行管理。恢复旧备份可能带回删除前的内容，恢复库必须隔离检查并重新执行删除后再接入。跨备份不可复活、并发工具写入与自然语言遗忘尚未封版。

## 主动联系与提醒

定时提醒独立于 Life。主动联系需要服务端启用 Life 及个人私聊明确开启两项条件。先在启动窗口设置 `$env:YQ_LIFE_ENABLED='true'` 与 `$env:YQ_LIFE_CAP_SHARES='1'`，然后重启 serve-feishu。在自己的私聊中发 `/主动 开`。关闭用 `/主动 关`。撤销当前所有待发跟进用 `/主动 撤销`，也能识别“解决了，不用管了”等有限明确说法。核对上次已获平台确认的观测版本用 `/主动 依据`。这些操作不取消已设提醒。

每个数据库按服务器本地日为飞书保留一个发送机会，22 时至次日 7 时不发，配置和节律还可以进一步限制。只有同意之后新建、经操作员授权并完成核验、当前观测仍支持的目标可能进入投递。无合格目标应保持安静。全局兴趣、旧分享和一般草稿不会通过该出口发出。当前只支持有证据的目标跟进，尚不能从任意闲聊自动发起可靠研究。

授权前应核实目标、模型可见的数据及本人意愿。已有的 `state authorize-check` 或 `state authorize-task-result` 使用 `--memory-session feishu:<会话UUID>`，会向配置的模型提供该范围的相关记忆。UUID 从显式接续的 REPL 启动横幅读取，或按下列方式由原始 chat_id 计算。不要把 chat_id 本身当成 UUID。

```powershell
python -c "import uuid,sys;print(uuid.uuid5(uuid.NAMESPACE_URL,'yunqiagent-serve-api:feishu:'+sys.argv[1]))" '<oc_个人会话ID>'
.\yunqiagent.exe state authorize-check --help
```

## 排障与恢复

只在操作员终端查询，避免把会话内容或密钥发到群里。以下 SQL 只列状态。

```sql
SELECT outcome, count(*) FROM feishu_inbox GROUP BY outcome;
SELECT role, tool_calls->>'delivery' AS receipt, count(*)
FROM sessions WHERE role IN ('pending','delivery','assistant') GROUP BY 1,2;
SELECT id, due_at, status, repeat_rule FROM life_reminders
WHERE status IN ('pending','review','delivering') ORDER BY due_at;
SELECT local_day, outcome FROM companion_contacts ORDER BY local_day DESC LIMIT 7;
```

- queued 经重启复核白名单后可领取，revoked 不会再处理。processing 长时间未结束或 sessions.pending 表示需要核对执行结果。处理完成的回调去重记录在启动时清理 30 天以前的行。
- explicit_silence 为明确要求静默。superseded 或 partial 表示被后来的改口截住。empty、error、timeout 是模型或处理故障。unconfirmed、review 表示回执未确定。accepted 只表示平台接口接受。attachment_processed 只表示走完附件分支。
- 对 review，请先查平台和原会话。确认为漏发才重新设置，重复规则需要另行核对下次时间。不要批量把 review 改回 pending。processing 在崩溃后不自动重放。操作前后的数据库、平台与手机不存在统一原子事务。

## 升级与回滚

停掉所有旧版写入进程，先用专门的测试库演练。为 pg_dump、createdb、pg_restore 配好 PGHOST、PGPORT、PGUSER 和本机安全凭据。备份旧版本程序、配置、密钥文件、人格与整个 HOME/.yunqiagent，单独加密保管。以下命令以不同的新库名为例。

```powershell
pg_dump -Fc -f before-homecoming.dump <旧库名>
createdb hc_trial
pg_restore --exit-on-error -d hc_trial before-homecoming.dump
# 将 DATABASE_URL 切到 hc_trial
.\yunqiagent.exe migrate
.\yunqiagent.exe doctor
```

历史迁移文件保持仓库原始字节。已有数据库中若记录的是同一旧脚本的 LF 或 CRLF 校验值，程序会逐条核验。其他校验冲突应停止升级，不要改写数据库校验值。迁移 030 保留原有重复规则，031 增加 review，032 增加带版本的会话清单，033 增加主动联系许可和投递记录，034 增加入站回调记录。验证新库后再切换指向。回滚先停新进程并备份当前库，在另一个空库还原升级前快照，切回对应旧程序与配置。新旧程序不能共用升级库。预升级备份无法把旧版内存里的未落库待办一并带回。升级后的新增聊天、删除和投递回执不会自动合并回旧库，先核对差异并关闭旧版外发，防止旧提醒重放。已知旧版有跨范围召回问题，回退时只作离线恢复。

## 编译与复测

源码根目录执行 `cargo build --locked -p yq-cli`，构建产物位于 target/debug。仓库锁定 Rust 1.90.0。本机该工具链不完整，本轮实际使用 stable-x86_64-pc-windows-gnu 1.99.1、MinGW、Git for Windows 的 usr/bin，CARGO_PROFILE_DEV_DEBUG=0、CARGO_INCREMENTAL=0。跨平台包和 1.90.0 CI 仍待验证。详见 [验收记录](homecoming-results.md)。

```powershell
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --workspace --locked --no-fail-fast -- --test-threads=1
```

运行真库测试必须指向可丢弃的独立空库。部分仓库用例会清表。每行另建空库并设置 YQ_TEST_DATABASE_URL。

```powershell
cargo test --locked -p yq-db --test homecoming_upgrade -- --ignored
cargo test --locked -p yq-cli homecoming_ -- --ignored --test-threads=1
cargo test --locked -p yq-life --test homecoming -- --ignored
$env:HC_IDLE_SECONDS='7200'
cargo test --locked -p yq-life --lib homecoming_idle_scheduler_never_generates -- --ignored
```
