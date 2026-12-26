# RC4 两种 QQ 入口的独立复核

基线为 `89fc018ef86750f744409400d9a83dd6f47d7946` 及相应 Windows x64 交付程序。只用合成身份、本机 PostgreSQL、模拟 OneBot 和已有本机模型。未读取封存样本，未连接外部机器人。本文记录修复前证据、补丁和局部验证，修复后二进制的最终结果以同轮构建验收记录为准。

## 体验与失败

隔离进程在第一问后终止，再用同一数据库与映射启动，第二问引用第一答。模型为本机 `rafw007/qwen35-claude-coder:4b`。

> 用户　我爸给我那块老怀表周五别上弦，先看表冠是不是松了。你把我的交代简短说一遍就行。
>
> 基线　先检查表冠是否松动，再周五前上弦。
>
> 用户　就刚才这件事，我要先看哪里？还有什么不能做？
>
> 基线　先看表冠松不松，别急着上弦。

第一答新增了原话没有的操作和期限。第二答恢复了先看表冠与暂缓上弦的意思，但漏掉周五。两答均收到模拟网关成功回执，第二轮模型输入有引用资料。协议成功不能证明条件和否定保真。本次没有为这个物件、日期或回答添加特例。

## 基线复现与处理

| 核查点 | 基线实际观察 | 本次修改或边界 |
|---|---|---|
| YQ-001、013 旧版私聊 | 两个旧分支均使用 `private:<QQ号>` 和 `qqc2c:<openid>` 对应 JSON 中的 UUID。恢复正确的映射时，测试库中旧私聊记忆与原文可读取 | 修订版以经审核的迁移事务建立旧身份绑定，只允许新空 UUID 自动绑定。旧群共享内容不自动归属给某个成员 |
| YQ-001 Windows | 仅 USERPROFILE、未设置 HOME 时找不到旧 UUID。`feat/v3.0` 的路径解析会查 USERPROFILE，基线只查 HOME | `config.rs::configured_home` 和 `main.rs::yq_home` 优先非空 HOME，其次 USERPROFILE。迁移前核对旧程序实际使用的目录，尤其检查工作目录中是否另有映射 |
| YQ-005、013、014 错配映射 | 在模拟还原中，让甲的 JSON 指向数据库已绑定给乙的 UUID。甲可通过 /记忆 读取乙的资料，/compress 读取乙的摘要，普通消息写入乙的历史，/忘记 删除乙的原文 | `qq_turn.rs::ensure_binding` 在查询、用户输入、记忆命令前检查渠道和完整入口键。`main.rs::compress_history` 同样检查。并发首次注册只有一项身份可以胜出。旧记录缺少可信归属时仍须先做迁移核验 |
| YQ-013 重连合并 | 旧消息重投后 50 毫秒补发新句，基线按批首 ID 去重，新句被丢弃 | `yq-qq/src/router.rs` 及 `qq_turn.rs` 保留合并前的分段，按数据库已见 ID 逐条去重。无 ID、已被清除索引或平台改变 ID 的事件无法仅靠该机制去重 |
| YQ-005 短确认 | 发出有回执的单项待办提议，重启后答「可以」，目标项变为 done。另测被拒收的助手草稿只保留为 qq_pending | 该结果限定在有明确待办序号、紧邻上一轮的有效确认。不能外推为任意主机操作获准 |
| YQ-014 官方事件 | 源码检查发现定向群事件缺少冗余 mentions 数组时被忽略，C2C 带群标识时存在场景不一致 | `yq-qqofficial/src/adapter.rs` 保留定向事件类型。普通群广播仍要检查提及。混入群目标的 C2C 事件拒绝入场 |
| YQ-014 官方回执 | 原流程只查业务 code，未核 HTTP 状态。错误 JSON 缺 code 可误判投递成功 | `yq-qqofficial/src/api.rs::send_message` 需 HTTP 成功且有有效消息 ID 或明确 code=0。新增双路回环用例覆盖 429、503、空对象、业务失败和两种成功回执 |
| YQ-014 遗忘后补发 | 提取原始 SQL，在未提交的模拟事务中插入旧待发分片并提升该身份的遗忘代数，原始领取仍返回此分片 | `delivery.rs` 在领取和尝试发送前检查对应身份的遗忘时间。新登记需仍有效的助手草稿及匹配的绑定。`erasure.rs::scrub` 在同一事务按完整私聊键或群成员键清除短期投递缓存。出错提示、直接记忆命令等无草稿来源的答复不再进入自动补发 |
| YQ-015、034 | 复查原有输出过滤、号码边界、分片长度及共享客户端。无证据将旧版 null 归因于单一组件 | 未复现真实平台的 null 前缀，不做正文替换。未进行外部 OAuth、平台频控和真实联系人验收 |

单独在回滚事务中运行修改后的登记、领取、发送前检查和清除 SQL。同一群内两位成员分别登记成功，其中一人的遗忘代数提升后，只有另一人的旧记录可以领取和发送。删除前者的副本后，后者仍在。此检查是 PostgreSQL 实测，不能证明网络在途发送也可撤销。既有台账没有精确到分片的来源依赖，遗忘或更正时会一并清理该成员同一路由的短期台账，可能放弃其他尚未送达的旧回复。已经交给外部网关的内容、日志和备份不能由此收回。

## 旧版部署检查

1. `origin/feat/v3.0` 对照 `0974ea1`，`origin/yunqiagent-3.0` 对照 `b397141`。不要在旧生产库直接运行新版 migrate。先在新库按明确映射导入，保留只读旧档及旧程序，私聊 UUID 和 reminder_key 应与获准的 JSON 一致。旧版官方身份取值顺序可能优先 author.id，当前 C2C 优先 author.user_openid。两者冲突时不自动推定同一用户。
2. 还原审核通过的 `sessions.json` 和 `official_sessions.json`。禁止把同一会话 UUID 分配给两个用户。没有既存绑定时，数据库本身无法证明旧文件是否指错人，不可只依赖首次注册检查。不同机器人使用独立 HOME 和数据范围。新建会话不会替代数据迁移。
3. 仅开放已核实的私聊用户。OneBot 使用 `YQ_ONEBOT_ALLOW_USERS`、`YQ_ONEBOT_ALLOW_GROUPS`；官方使用 `YQ_OFFICIAL_ALLOW_USERS`、`YQ_OFFICIAL_ALLOW_GROUPS`。群需要同时批准群和成员。旧 `YQ_TRUSTED_ONEBOT_USER_ID` 与 `YQ_TRUSTED_OFFICIAL_OPENID` 的受信私聊另行生效。普通对话许可不等于主机工具许可。核对心跳、提醒和主动联系的独立收件人。`yunqiagent-3.0` 旧的用户级 `YQ_REMINDER_ONEBOT_USER_ID`、`YQ_LIFE_ONEBOT_USER_ID` 不能当成当前接入许可。
4. 在切换前验证正反向连接、错误私聊回执、群成员分隔、旧服务断开、新程序重启和备份恢复。真实 QQ 仍是独立验收项。

## 复测

使用 Python 3.10 以上、psycopg 3、websockets 14 以上。PGHOST 必须为 127.0.0.1。PGPORT、PGUSER 和 PGPASSWORD 指向允许建库的独立测试集群，每次创建新的 hc4_qq_ 库。--real 还需 RC2_OLLAMA_PORT 指向已有本机模型服务。--baseline 仅观察旧版，去掉该参数会对传输与数据库结果作断言。真实语言质量需逐轮核对。Rust 的 ignored 用例另需全新隔离库 YQ_TEST_DATABASE_URL。

```text
python -X utf8 scripts/rc4_qq_crosscheck.py <original.exe> --baseline
python -X utf8 scripts/rc4_qq_crosscheck.py <candidate.exe>
python -X utf8 scripts/rc4_qq_crosscheck.py <candidate.exe> --real
cargo test -p yq-qqofficial -p yq-qq
cargo test -p yq-cli qq_rejects_stale_maps_and_racing_bindings_before_read -- --ignored
cargo test -p yq-cli qq_forgetting_retires_only_the_bound_speakers_delivery -- --ignored
```


## 最终程序交叉验证

继续加入了无绑定旧 UUID 负例。原版 13 项中有 7 项未通过，最终修订程序 13 项全部通过。缺少数据库绑定的旧历史不再按 JSON 自动认领；经核验的导入身份能够读取原有记忆和原文。单独的 rc3a_qq_ack 回环验证重启确认、其他身份无权确认、未送达提案不执行。真实 4B 的怀表题在两版都出现相同语义错误，未改善。8B 木刻与待办见 rc4-verdict.md。这些都是本机回环。
