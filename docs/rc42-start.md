# 云栖 Homecoming IV RC4.2 使用说明

从 RC4.1 的 6c967fc 继续，独立分支为 feat/homecoming-iv-rc4-2。运行时代码 c7b168f。控制台的工作区版本仍为 0.1.0，请以 VERSION.json 的版本、提交及 SHA-256 区分交付物。数据库沿用 048。未经授权不要把候选程序指向生产库或接入真实回调。

## Windows 本机体验

解压完整 Windows-x64，再运行 Check-Local.cmd。通过后可用 Start-RC42.cmd 保留试用记录。输入 /退出 结束。试用数据单独位于 %LOCALAPPDATA%\YunqiAgent-Homecoming-IV\trial-rc42，不能复制旧试用或生产配置覆盖。试用用的是 local 下的回环飞书版本，单独启动 PostgreSQL 和 Ollama。它用于体验聊天，不具备操作员文件权限。不要把回环版本用于正式服务。

依赖为 Python 3.10+、PostgreSQL 17 命令行及 vector 扩展、Ollama 和已下载的本地对话模型。可设置 YQ_TRIAL_PG_BIN、YQ_TRIAL_MODEL。默认试用模型 rafw007/qwen35-claude-coder:4b。包里不含模型、数据库服务、聊天数据或密钥。

## 标准程序与原生 Windows 文件操作

使用 Windows-x64/yunqiagent.exe。Linux 包内同名无后缀程序为 x86_64 静态 musl 构建，尚待 Linux 实机验证。两者均需独立 PostgreSQL 加 pgvector、模型服务及有效配置。操作员从受保护的进程环境提供 DATABASE_URL、YQ_LLM_BASE_URL、YQ_LLM_MODEL、YQ_LLM_API_KEY。检查模型声明的上下文长度、输入上限及输出上限，确有需要再用 YQ_MODEL_LIMITS 约束。桌面默认沿用文本协议，明确支持 OpenAI 原生工具的端点可以在启动前设置 YQ_TOOL_PROTOCOL=native。该选项不会改变授权范围。

1. 在新建的隔离数据库上用 migrate 初始化，用 doctor 查看环境。3.0 旧库不能直接使用这个命令升级。
2. 使用独立用户目录。配置文件在非空 HOME 下的 .yunqiagent，Windows 缺失 HOME 时回退 USERPROFILE。在 [hub] 段设置 interactive_workspace 为可丢弃的绝对路径。先核对启动时的工作区边界，再用 repl、tui 或 desktop-stdio。操作员入口只供可信本机用户。
3. 文件任务可明确给出原件路径、备份路径、修改内容和核对要求。write 使用 path 加 copy_from 可以按字节生成一个不存在的副本。普通文本使用 path 加 content，edit 使用 path、old_string 和 new_string。工作区同时约束来源和去向。cmd.exe /c 没有获得额外权限，系统自带的 WSL Bash 桩仍不能执行 Unix 脚本。无需为本轮的单文件备份、修改、恢复安装 WSL。
   如果模型仍在请求 cp 或其他 shell 命令，可以直接说明“这是原生 Windows，不用 shell。请用 write 的 copy_from 备份原件，成功后再用 edit 修改，最后读回来核对”。如果第一次尝试已经生成了文件，先核对现状，避免覆盖有效副本。
4. 已有普通文件改写前，程序在用户目录 .yunqiagent/backups/日期 下生成带 SHA-256 后缀的 gzip 快照并校验。普通文件上限 100 MiB，旧的目录归档仍依赖原工具链。自动清理策略为 7 天。快照是本地明文数据的压缩副本，需要用户目录访问控制和磁盘保护。遗忘聊天不会改动文件备份。
5. 需要手动恢复时，选择对应快照及一个尚不存在的新路径。先验证内容，再决定是否替换当前文件。快照文件名中的校验值用于检测损坏，不能替代可信备份保管。发布新文件需要目标卷支持硬链接，建议本地 NTFS。权限、备用数据流等文件系统元数据不作为字节副本的一部分。

~~~powershell
.\yunqiagent.exe restore-file --backup $snapshot --output $newFile
Get-FileHash -Algorithm SHA256 -LiteralPath $newFile
~~~

## QQ 及个人记忆

OneBot 入口为 serve，官方入口为 serve-official。分别配置 YQ_ONEBOT_ALLOW_USERS、YQ_ONEBOT_ALLOW_GROUPS 和 YQ_OFFICIAL_ALLOW_USERS、YQ_OFFICIAL_ALLOW_GROUPS。群聊同时验证群和成员。旧映射冲突或历史缺少绑定时应由管理员核对原始映射，不能通过删除映射、改 UUID 或放开所有账号解决。建议先关闭主动联系和主机工具。

明确的单项追加保留原有清单和进度。提醒由当前会话接收，未指定精确时间时核对小云复述的时刻。引用与转发是资料，短同意只可推进仍然有效的已绑定确认。未确认的外部副作用先对账再重试。OneBot 主管进程仍应持续收集 stderr。队列过载会丢诊断行，真实操作回执保存在数据库中。

需要核对依据时，可以用 /记忆、/原文 关键词、/前后 编号。明确的私聊记忆可以写成“记一下：书签在抽屉”。自然更正可以写成“请把「书签在抽屉」改成「书签在文件袋」”。遗忘可以写成“忘掉「书签在文件袋」这条记忆吧”。目标不唯一时先核对原文。指定完整新事实可以用 /更正 唯一旧片段 => 完整新事实，/忘记 后跟要清理的片段。手动命令可以影响多条记录，使用前先查。纠正会保留标有历史状态的修订，遗忘会清理相关修订和可追溯派生。外部平台、日志、未标来源的同义改写与离线备份不保证同步清除。

## 旧版迁移

见 rc4-legacy.md。两条历史库必须核对 SQLx 谱系、身份映射及范围，使用只读一致性快照、独立新库和单独保管密钥的加密归档。需要旧提交时从随附 Git Bundle 克隆。升级或回退前备份当前二进制、数据库、配置和本地映射。已经发送的消息和外部动作需要另行核对。正式切换需要真实脱敏副本、平台验收及目标机器压力和驻留验证。

~~~powershell
git clone -b feat/homecoming-iv-rc4-2 YunqiAgent-RC4.2.bundle yunqi-rc42
git -C yunqi-rc42 fsck --full
~~~
