# Homecoming IV RC4.2 使用说明

运行时代码 `c7b168f`，数据库沿用 048。控制台工作区版本仍为 0.1.0，以 VERSION.json 的提交及 SHA-256 区分交付物。未经授权不要把候选程序指向生产库或接入真实回调。验收记录见 [rc42-verdict.md](rc42-verdict.md)。

## Windows 本机体验

准备 Python 3.10+、带 vector 扩展的 PostgreSQL 17 命令行、Ollama 和已下载的本地模型。可用 `YQ_TRIAL_PG_BIN`、`YQ_TRIAL_MODEL` 指定路径和模型。

解压完整 Windows-x64 包，依次运行 `Check-Local.cmd`、`Start-RC42.cmd`，输入 `/退出` 结束。试用目录 `%LOCALAPPDATA%\YunqiAgent-Homecoming-IV\trial-rc42` 不可用旧配置覆盖。回环飞书版独立启动 PostgreSQL 和 Ollama，无操作员文件权限，不接生产库或真实回调。

## 标准程序与原生 Windows 文件操作

使用 `yunqiagent.exe`（Windows-x64）；Linux 包内同名无后缀程序为 x86_64 静态 musl 构建，尚待 Linux 实机验证。两者均需独立 PostgreSQL 加 pgvector、模型服务及有效配置。操作员从受保护的进程环境提供 `DATABASE_URL`、`YQ_LLM_BASE_URL`、`YQ_LLM_MODEL`、`YQ_LLM_API_KEY`。检查模型声明的上下文长度、输入上限及输出上限，确有需要再用 `YQ_MODEL_LIMITS` 约束。桌面默认沿用文本协议；明确支持 OpenAI 原生工具的端点可在启动前设置 `YQ_TOOL_PROTOCOL=native`，该选项不改变授权范围。

1. 在新建的隔离数据库上用 migrate 初始化，用 doctor 查看环境。3.0 旧库不能用这个命令升级。
2. 使用独立用户目录：非空 HOME 下的 `.yunqiagent`，Windows 缺失 HOME 时回退 USERPROFILE。在 `[hub]` 段把 `interactive_workspace` 设为可丢弃的绝对路径，先核对启动时的工作区边界，再用 repl、tui 或 desktop-stdio。操作员入口只供可信本机用户。
3. 文件任务可给出原件路径、备份路径、修改内容和核对要求：`write` 用 path + `copy_from` 按字节生成副本，普通文本用 path + content，`edit` 用 path、old_string、new_string。工作区同时约束来源和去向。若模型请求 shell 命令，可直接说明“这是原生 Windows，不用 shell”，改用 write/edit 原语。
4. 改写前程序在用户目录 `.yunqiagent/backups/日期` 下生成带 SHA-256 后缀的 gzip 快照并校验。普通文件上限 100 MiB；自动清理 7 天。快照是本地明文数据的压缩副本，需要用户目录访问控制和磁盘保护；遗忘聊天不会改动文件备份。
5. 手动恢复时选择对应快照及一个尚不存在的新路径，先验证内容再替换当前文件。快照文件名中的校验值用于检测损坏，不能替代可信备份保管。

    .\yunqiagent.exe restore-file --backup $snapshot --output $newFile
    Get-FileHash -Algorithm SHA256 -LiteralPath $newFile

## QQ 及个人记忆

OneBot 入口为 serve，官方入口为 serve-official。分别配置 `YQ_ONEBOT_ALLOW_USERS`/`YQ_ONEBOT_ALLOW_GROUPS` 与 `YQ_OFFICIAL_ALLOW_USERS`/`YQ_OFFICIAL_ALLOW_GROUPS`；群聊同时验证群和成员。旧映射冲突或历史缺少绑定时由管理员核对原始映射，不能通过删除映射、改 UUID 或放开所有账号解决。建议先关闭主动联系和主机工具。

明确的单项追加保留原有清单和进度。提醒由当前会话接收，未指定精确时间时核对小云复述的时刻。引用与转发是资料，短同意只可推进仍然有效的已绑定确认。未确认的外部副作用先对账再重试。队列过载会丢诊断行，真实操作回执保存在数据库中。

记忆命令：`/记忆`、`/原文 关键词`、`/前后 编号` 查询依据；`/记住 事实` 记录本人确认的事实；自然更正写“请把「旧」改成「新」”；遗忘写“忘掉「片段」这条记忆吧”。目标不唯一时先核对原文。手动命令可影响多条记录，使用前先查。纠正保留标有历史状态的修订；遗忘清理相关修订和可追溯派生。外部平台、日志、未标来源的同义改写与离线备份不保证同步清除。

## 旧版迁移

见 [rc4-legacy.md](rc4-legacy.md)。两条历史库必须核对 SQLx 谱系、身份映射及范围，使用只读一致性快照、独立新库和单独保管密钥的加密归档。升级或回退前备份当前二进制、数据库、配置和本地映射。正式切换需要真实脱敏副本、平台验收及目标机器压力和驻留验证。

    git clone -b feat/homecoming-iv-rc4-2 YunqiAgent-RC4.2.bundle yunqi-rc42
    git -C yunqi-rc42 fsck --full
