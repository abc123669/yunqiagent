# Homecoming IV RC4.1 · 交叉审查候选

**封版结论为暂缓。** 原始 RC4 已安全保存，交叉修订版可做隔离试用、旧库副本演练和小范围上线前验收。未批准、也未执行生产切换。程序运行时为 af088486af0c13d91a945caae75dbfe9845c8e5a，Windows 与 Linux 均使用这个源码树。命令行沿用工作区版本 0.1.0，请用 VERSION.json 和文件散列辨别版本。

## 先体验小云

Windows 用户先解压整个 Windows-x64 目录。Check-Local.cmd 在临时库做合成试聊。Start-RC4.cmd 打开长期保留的本机试用，输入 /退出 正常退出。它使用 local 下的回环构建、独立数据库和 Ollama，不向真实平台发消息。数据位于 %LOCALAPPDATA%\YunqiAgent-Homecoming-IV\trial-crosscheck，不会沿用 RC3a 或生产目录。涉及密码的试用目录不要分享。

本机试用需要 Python 3.10 或更高版本、带 vector 的 PostgreSQL 命令行程序、Ollama 与本地模型。可设置 YQ_TRIAL_PG_BIN、YQ_TRIAL_MODEL。默认使用 rafw007/qwen35-claude-coder:4b。没有打包模型权重、PG 服务或用户凭据，不会自动下载模型。试用使用的是独立编译的本地回环程序，只替换飞书平台构造器，不能用它部署正式服务。

## 部署前需核对

1. 对 3.0 先执行 rc4-legacy.md 里的只读 plan。不得拿新程序直接连接旧库 migrate。实际搬迁只允许临时新库。对已运行过 RC3a 048 的用户没有新增 SQL，仍需保留原二进制、HOME、配置和同一时间点备份。不要把 RC3a 的升级脚本用于旧 3.0。
2. Windows 以非空 HOME 为先，缺失时用 USERPROFILE。旧程序曾退回工作目录，切换前须核对这三个位置，尤其是 sessions.json、official_sessions.json 和 persona.toml。新程序拒绝让缺乏绑定的历史 UUID 通过一份映射直接认领。有老数据时须经核实的导入，不能靠更换用户 ID、删除 JSON 或清库解决。
3. 每个数据库每个入口使用一套权威授权名单。OneBot 的 YQ_ONEBOT_ALLOW_USERS 与 YQ_ONEBOT_ALLOW_GROUPS、官方 QQ 的 YQ_OFFICIAL_ALLOW_USERS 与 YQ_OFFICIAL_ALLOW_GROUPS 都需要明确配置。群需同时允许群和成员。开发用的受信私聊例外可运行主机工具，不可用于普通放行。先禁用 Life、主动联系、心跳与自动委托，单独核清遗留的投递。
4. 正式程序用 Windows-x64/yunqiagent.exe 或 Linux-x64/yunqiagent。它们需要 PostgreSQL 加 pgvector 和已配置的模型。由私有服务环境提供 DATABASE_URL、YQ_LLM_BASE_URL、YQ_LLM_MODEL、YQ_LLM_API_KEY。只向获准的服务提供聊天数据。不同提供商的窗口、输出与思考预算要按实际部署配置 YQ_MODEL_LIMITS，不能将单次接受的请求长度当成官方上限。
5. 在隔离的全新库或合格副本上运行 migrate、doctor。对 3.0 只由迁移工具在新库上执行初始化。操作员可用 repl、tui 或 desktop-stdio。受限入口用 serve、serve-official、serve-feishu、serve-telegram、serve-api，详细参数见各自 --help。禁止暴露本机操作员入口或把 API 标签当账户认证。
6. 和当前版本对比，未绑定自由文本的简短回应只允许对话或受限查询。即使 15 分钟内只有一条建议，也不自动获得任意工具权限。可按系统明确确认的待办操作继续。若涉及外部修改，请给出明确对象与动作并重新核对实际结果。

## Linux 构建和验收

已交付 Linux x86_64 静态 musl ELF，包含标准 CLI，与 Windows 一样使用 release、opt-level 2、8 个代码生成单元、关闭 LTO。使用 GNU Rust 1.99.1、x86_64-unknown-linux-musl 标准库、rust-lld 与 Zig 0.13.0 的 C 编译工具在 Windows 上交叉编译。只验证 ELF 结构与散列，未在 Linux 内核启动，未做真实 4 GiB 限额验收。不要将这一二进制直接替换服务。

在 Linux x86_64 构建机可采用相同 Rust 版本、rustup、musl-tools、常规 C 工具链、pkg-config、Git 和 CA 证书，从含 Cargo.lock 的源码目录构建。需要访问依赖源或预先准备离线缓存。

~~~sh
rustup target add --toolchain 1.99.1 x86_64-unknown-linux-musl
CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=8 CARGO_PROFILE_RELEASE_OPT_LEVEL=2 \
  cargo +1.99.1 build -j 2 --release --target x86_64-unknown-linux-musl --locked -p yq-cli
target/x86_64-unknown-linux-musl/release/yunqiagent --version
~~~

可选的 glibc 构建路径仍见 scripts/rc3-linux.sh。使用提供的 tar.gz 解包，丢失权限时补 chmod 0755 yunqiagent。以不具有管理员权限的独立系统用户在隔离环境启动，测试证书链、DNS、时区、文件锁、硬链接、工具目录边界、异常退出及服务重启。小内存机器优先选择远程推理，并把 PG、应用、缓存和推理的总内存一起核算。

## 如何恢复完整源码

普通源码 ZIP 可用于阅读与构建。迁移实验要读取两个旧提交，请用 Git Bundle 克隆，保留旧版对象和双父历史。

~~~sh
git clone -b feat/homecoming-iv-rc4-crosscheck YunqiAgent-RC4.1.bundle yunqi-review
git -C yunqi-review fsck --full
~~~

参阅 rc4-verdict.md、rc4-47.md、rc4-legacy.md 和 rc4-handoff.md。证据中仅有合成测试与只读审计计数。请勿将容器快照、环境变量、备份密钥或真实用户聊天打进二次分发包。
