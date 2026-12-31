# YunqiAgent：个人版与完整服务版

个人版是同一 Rust workspace 中的嵌入式 SQLite 入口；共用模型传输，不启动 SQL 服务、容器或 Worker。完整服务版继续使用 PostgreSQL/pgvector。两者的授权、数据、执行历史不互通。个人版不会自动读取 PostgreSQL 的凭据、会话、未完成任务或旧备份。

## 新建个人资料

需要 Rust 1.90 和 C 编译器（首次编译随程序打包的 SQLite）。在仓库目录运行：

```sh
cargo build --locked
cargo run --locked -- --profile yunqi mem add "宁波的展览安排在周六"
cargo run --locked -- --profile yunqi mem list
```

默认数据文件是 `~/.yunqiagent/local-agent.sqlite3`，也可以始终传 `--db <新的本地文件>`。把文件放在本机磁盘，不要放在 SMB/NFS 或同步盘上。不同 profile 隔离同一文件里的上下文，但不是不同 OS 用户之间的访问控制：能读取整个文件的人也能读取内容。Unix 上允许系统自身的父目录路径别名（例如 macOS），但仍拒绝最终数据库文件 symlink；旧版失败留下的未标记空文件也不会自动接管。SQLite 没有默认静态加密，设备加密、文件权限与备份保管仍然重要。

聊天要求明确设置 `YQ_LLM_BASE_URL`（带 /v1 的服务地址）、`YQ_LLM_MODEL`、服务要求时的 `YQ_LLM_API_KEY`。本机可以 HTTP，远程须使用 HTTPS。使用自己的已有模型配置，不要把密钥放在脚本、Git 或命令行历史里。备忘管理、回顾、收件及反馈不调用付费模型。

```sh
cargo run --locked -- --profile yunqi repl --session daily
cargo run --locked -- --profile yunqi chat --session daily "宁波的安排是什么？"
```

聊天会发送当前提问、同会话的近期历史与匹配本档案的备忘给配置的模型。它不会把每句闲聊都当作永久事实。一次流中断或遇到并发遗忘导致校验失败，不会把残缺/过时的回复保存成完成轮次。

## 可选：让它做一件真实的小事

```sh
cargo run --locked -- --profile yunqi life reflection enable
cargo run --locked -- --profile yunqi life reflection step
cargo run --locked -- --profile yunqi life inbox
cargo run --locked -- --profile yunqi life reflection history
```

回顾查找重叠话题和重复笔记，同一份材料不会被反复作为新成果。没有足够来源时收件箱可以为空。要持续工作，使用 `life reflection run` 并保持进程在线，`life reflection pause` 可撤销后续计划。按实际输出的标识使用 `life reflection feedback <结果ID> helpful|unhelpful`；反馈改变下次策略选择，不修改你的原始笔记。要与模型讨论某份回顾才执行 `chat --reflection <结果ID> '…'`，它不会自行向群聊发送。

`mem forget <ID> --clear-history` 也会删除该档案的历史，包括可能转述过的事实。请先核对 ID；上游模型保存的内容、过去复制的文件、系统备份不能靠本地删除收回。

## 让模型提出一个可核验的本地资料任务

这是个人版支持的一个明确工具，不会执行任意命令。先保存自己的相关备忘；只在显式输入任务时，才把当前用户请求和**本档案至多四条匹配备忘**交给已配置的模型选来源。普通 chat 仍不具有执行权限。模型须支持 OpenAI 兼容的流式原生工具调用；只有普通文字、猜测未知来源或其他工具时不会生成任务。

~~~sh
# ID 以实际输出为准。以下命令在同一个 --profile 和 --db 下运行。
cargo run --locked -- --profile yunqi mem add "宁波看展：周六在东门取票"
cargo run --locked -- --profile yunqi task propose "整理宁波看展资料"
cargo run --locked -- --profile yunqi task list
cargo run --locked -- --profile yunqi task show 1
cargo run --locked -- --profile yunqi task approve 1 --run
cargo run --locked -- --profile yunqi task show 1
~~~

报告是标明来源的本地原文摘录，不是模型写的分析。执行与核验不再请求模型。只批准而暂不执行，用 `task approve 1`；即使进程退出，也可以 `task run 1` 接续。同一已完成任务再 run 只重新核验，不会重做；`task cancel 1` 撤销并清除任务内容。提议后或等待批准期间源材料改变会拒绝执行。遗忘时会保守地一并清除本档案已派生的报告，不动别人的档案。它不能发消息给外部、调用 shell、访问主机目录，也不会悄悄把任务交给 Worker。

## 数据安全与回滚

1. **个人 SQLite：** `python3 scripts/backup-local.py live.sqlite3 backup-日期.sqlite3` 创建受限权限、经完整性和外键检查的快照，包含已提交但尚在 WAL 中的数据。不会覆盖任何已有文件。备份含所有档案的私有内容，请自行放在可信本机磁盘。
2. **恢复：** 用同一命令从备份生成另一个新文件，先 `--db <新文件> … mem list` 验证，再决定切换。恢复旧备份可能找回后来主动遗忘的内容。不要热拷贝单独的 `.sqlite3` 文件，也不要把正在使用的三个 SQLite/WAL/SHM 文件拼接起来。
3. **个人版 v2→v3：** 含资料任务的版本会在单个事务中添加本地任务表，可打开 v1/v2。更新前用上述在线方法保留 v2 快照；旧二进制拒绝 v3 库。如退回，用旧二进制开更新前快照，不要让两个版本轮流写同一个数据文件。
4. **原 PostgreSQL：** 本分支基于 main `1db5621`。先在隔离数据库恢复已验证的冷备或逻辑备份，核对完整迁移账本，再试新版本。**不同实验分支中相同编号不一定是同一迁移。** 不要将 Apex/Homecoming/Autopilot 库当成 main 的直接升级源，也不要混用两个版本对同一个库写入。
5. **退回老版：** 停新进程，检出原提交或使用已存的旧发行包，让旧二进制接回同版本、同谱系的原库/备份。不要用旧程序做逆向迁移。未切换时旧部署无需任何改变。

## 什么时候用完整服务版

需要跨节点任务、QQ/飞书等渠道、授权世界事实核验或 pgvector 时，请使用完整 CLI；不是所有功能都被转换成了 SQLite，也不会用 SQLite 模拟成功。完整 CLI 可选加 `--features sqlite` 后用 `yunqiagent local …` 进入相同个人实现。现有服务用户仍按 [first-usable](first-usable.md) 或发布包说明启动。

默认调试构建不保存增量编译缓存或完整调试信息。需要断点、变量符号和交互式开发时可用 `cargo build --profile diagnostics -p yq-cli`；发布 profile 保持不变。
