# 云栖和小云 · Homecoming III RC3a

这是隔离试用候选版。运行时代码冻结在 1274ca7，命令行仍显示工作区版本 0.1.0。Windows x64 是 GNU Rust 1.99.1 的开发构建，关闭了调试符号和增量编译，未做代码签名。文件名相近的旧版不要混用。先看《rc3a-results.md》中的真实回答和失败记录，再决定是否迁移。

## 先在这台 Windows 上试聊

打开 Windows-x64 下的 Start-RC3.cmd。需要 Python 3.10 或更高版本、带 pgvector 的 PostgreSQL 命令行程序、Ollama 及已在本地安装的对话模型。默认使用 rafw007/qwen35-claude-coder:4b。本轮也试过 qwen3-8b-fast:latest。可在启动前设置 YQ_TRIAL_MODEL 和 YQ_TRIAL_PG_BIN。不会下载模型。先用 Check-Local.cmd 可以在一次性数据库里做合成试聊。

试聊器会启动仅监听 127.0.0.1 的专用数据库、Ollama 和模拟飞书私聊。首次预热可能较久。每次回车发一条，输入 /退出 正常收尾。个人试用数据和口令文件保存在 %LOCALAPPDATA%\YunqiAgent-Homecoming-III\trial-a。它和 RC2 的试用目录分开，保留该目录才能下次接续。不要分享试用目录，也不要让两个实例同时打开它。未打开真实 QQ 或飞书。试聊器使用 local 下的专用回环构建，不可拿它部署生产。

可以试着先说「纸样是 27 毫米，铜片才是 29 毫米」，退出重开后问「我刚才说哪一种更薄？」。再试 /原话 纸样、/更正 27 毫米 => 纸样改为 28 毫米、/忘记 纸样，检查它是否能跟上变化。遗忘范围见迁移与隐私说明，模型仍有可能答错。

## 从上一版继续

本包中的 Start-RC3.cmd 固定使用全新的 trial-a 目录，和仓库的 scripts/Start-RC3a.cmd 内容一致。RC3 目录不会自动升级。使用已有对话应先停掉旧服务，备份并还原到独立副本，参阅 rc3a-migration.md。过往版本中的 rc3-start.md 和 rc3-results.md 只记录历史里程碑。

QQ 上线前配置 YQ_ONEBOT_ALLOW_USERS、YQ_ONEBOT_ALLOW_GROUPS 或 YQ_OFFICIAL_ALLOW_USERS、YQ_OFFICIAL_ALLOW_GROUPS。群聊需要发信人和群同时获准。受信私聊与普通聊天白名单分开，不能为了通过启动检查把所有人设为管理员。完整参数、飞书校验和 Telegram 边界见 rc3a-channels.md。运行时一个数据库每种入口只配置一个权威名单。现有名单和配置不会自动修改。

## 自己配置运行

Windows-x64/yunqiagent.exe 是常规程序。运行时需要 PostgreSQL、pgvector 和兼容模型服务。先准备一个空的隔离数据库或旧库的独立副本。使用私有配置目录，避免读取已有机器人配置。按需设置 DATABASE_URL、YQ_LLM_BASE_URL、YQ_LLM_MODEL、YQ_LLM_API_KEY，避免把口令粘贴到共享终端或写入版本库。已有数据库先读 rc3a-migration.md。操作前确认所有配置指向试验资源。

在 Windows-x64 目录执行以下命令。REPL 和 TUI 是本机操作员入口，可调用系统工具，仅在授权的工作目录试用。

    .\yunqiagent.exe migrate
    .\yunqiagent.exe doctor
    .\yunqiagent.exe repl
    .\yunqiagent.exe repl --continue

指定 UUID 时可用 repl --session 或 tui --session。TUI 会打印本次接续参数。同一个外部 UUID 在桌面、TUI、REPL 分开处理。旧桌面没有可靠的会话来源映射，因此新桌面不会自动导入旧版全局记忆或无归属历史。原始数据保留在旧库。桌面 memories 请求须指定 session，否则返回空列表。

普通聊天不需要 Worker。按需查看 serve --help、serve-official --help、serve-feishu --help、serve-telegram --help 与 serve-api --help。使用环境已有的白名单，默认不开可信私聊主机操作。先核对允许接触的用户、群、提醒目标和服务监听地址。API 仅对可信调用方开放，共用一个令牌的客户端可自选会话标签，标签不是用户认证。禁止将它当成公网多租户身份系统。

## Linux x86_64 可复现构建路径

在 Linux 构建主机上安装 C/C++ 工具链、pkg-config、ca-certificates、Git 及 rustup。可在 Debian 或 Ubuntu 使用 build-essential、pkg-config、libssl-dev 和 ca-certificates。解压源码后在含 Cargo.lock 的根目录运行以下命令。

    sh scripts/rc3-linux.sh
    ./target/release/yunqiagent doctor

脚本锁定仓库要求的 Rust 1.90.0 和 Cargo.lock，默认并发 2，可设置 CARGO_BUILD_JOBS=1。产物在 target/release/yunqiagent。构建需要已缓存的依赖或可用的 Rust 下载源。小内存机器宜在相同架构和兼容 glibc 的构建机编译，单独复制二进制和配置。未在 Linux 上实际完成编译，不能承诺二进制逐字节一致。推荐先用隔离库执行 migrate 和 doctor，再按所需入口部署为独立低权限用户。不要直接执行旧的生产切换脚本。

## 核对与接续

SHA256SUMS.txt 覆盖交付目录内的静态文件。源码包不含 .git，完整分支历史另在 Git bundle 内，可以用 git clone -b feat/homecoming-iii-rc3 YunqiAgent-RC3a.bundle yunqi-rc3 恢复。签出的源码请保留 .gitattributes，不要用编辑器重存旧 SQL。长测仍在运行时，证据包内只有导出时的快照，以独立的 live status 为准。
