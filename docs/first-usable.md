# YunqiAgent 3.0.0 可用指南：从源码跑 CLI、Gateway、核心和服务

这一页给朋友与操作员用。目标是：不装桌面、不开 TUI，用命令行配上本机数据库，跑通迁移（`001`–`029`）、Hub 冒烟与 3.0 核心入口（`gateway`、`[vision]`、`[remote_auth]`、`[compaction]`）。可以直接下二进制包，也可以自己编译。

**只想尽快聊上？** 看 [quickstart.md](quickstart.md)：解压二进制包后一条命令起库、迁移、进 REPL。这一页是完整口径（Hub、Worker、Master、服务、已知缺口）。

它不是验收记录。DIST-04 的 soak、SEC-05 的 shell 边界、LIFE-01 的真实 QQ 送达，都还按台账保持未关闭。见文末「已知缺口」。

维护署名：云栖。本文件与仓库同许可（BUSL-1.1，详见根目录 `LICENSE` 与 `LICENSE-NOTICE`）。

## 在范围内

- 两个二进制。预发布包见下面「二进制包」，也可以从本仓库编译：
  - `yunqiagent`：`crates/yq-cli`，里面有迁移（`001`–`029`）、配置、REPL、TUI、统一跨端网关（`gateway`）、记忆与睡眠整理、Hub、Master、Life、人格管理、OneBot / Kenkin / 官方 QQ 服务。
  - `yunqiagent-worker`：`crates/yq-worker`，本机发现执行器，以及连上 Master 之后跑任务。
- 配置住在家目录的 `config.toml`，或用环境变量临时覆盖。密钥不要进仓库。
- 本机 PostgreSQL，必须带 pgvector。迁移 `001` 会执行 `CREATE EXTENSION vector`。
- 不碰模型、不碰 QQ 也能做的冒烟：`--help`、`config`、`worker discover`；有库之后再加上 `migrate`、`hub scan`、`hub tasks`、`mem list`。

## 不在范围内

- 桌面桥 `desktop-stdio` 和全屏 `tui`。它们在二进制里，但不是这条线的前提。
- 跨端 HTTP + WebSocket 网关 `yunqiagent gateway`（默认 `127.0.0.1:7430`，非回环强制鉴权）、轻量本机 HTTP 接口 `serve-api`（默认只听回环、必须带 `YQ_API_TOKEN` ≥16 字符、支持可选 `--tls-cert`/`--tls-key` 与每会话限速）、手机入口 `serve-telegram` 与 `serve-feishu` 均已纳入 `3.1.0`，但都不是第一天冒烟的前提。`serve` 仍是 OneBot11 WebSocket，`serve-official` 仍是 QQ 开放平台机器人；Hub 里 OpenCode 标成 `http`，是去连外部已经启动的 `opencode serve`（默认 `http://127.0.0.1:4096`），那个端口不属于 `yunqiagent`。
- 二进制包只含上面两个程序、许可证和说明，没有 Linux 图形桌面，也没有 Windows 图形客户端。`desktop-stdio` 仍在 `yunqiagent` 里，给已经另有 Windows 桌面客户端的人做 NDJSON 桥。旧的 [v0.2.18](https://github.com/abc123669/yunqiagent/releases/tag/v0.2.18) AppImage / exe 是另一条桌面源码，不要和这个包混用。台账开头说的「完整包」是当时的源码归档，不是这个发布。
- `systemd/install-official.sh` 在 3.0.0 已清理旧主机硬编码并改为默认 fail-closed（未传 `--i-understand-override` 拒绝执行，支持 `--dry-run` 与全路径参数化），同时 `systemd/` 已补齐 `yunqiagent-gateway.service` 与 `yunqiagent-worker.service` 模板。但**已有现网服务的升级切换仍禁止未经人工 diff 审查直接覆写系统 unit**，发布约束见 [release-rollback.md](release-rollback.md) 与 [deploy-runbook.md](deploy-runbook.md)。
- `verify_phase1.sh` 不是这条入口。它假定特定磁盘、代理和本机容器用户。
- `scripts/release-cutover.sh` 是隔离环境的检查和打印脚本，不是安装器。见下文「和发布脚本的关系」。
- **插件系统（`yq-plugin`，GAP-09）**：在 3.0.0 中定位为**实验性独立库组件**，**未接入 `yunqiagent` 主运行时**（不会自动扫描或加载 `plugins/`），运行时热插拔接入计划于 3.1。可选 `--features wasm` 因 `wasmtime 51` 要求 `rustc >= 1.97`，默认关闭且与工作区 `rust-toolchain.toml`（`1.90.0`）隔离。
- **MCP 客户端（`yq-mcp`，GAP-12）**：经 B11 架构与安全评估，**不纳入 3.0.0 / 3.0.x**，正式归入 **3.1 路线图**与 `yq-plugin` 运行时热插拔一并交付（3.0.0 仓库不含 `crates/yq-mcp`，不会读取或加载 `mcp_servers.toml`，详见 [mcp-roadmap.md](mcp-roadmap.md)）。
- **Windows 实验性支持（GAP-10）**：3.0.0 已统一 CLI 与 Worker 的 `HOME` → `USERPROFILE` 配置目录回退顺序，但 Windows 发行包与 `scripts/quickstart.ps1` 仅经过 CI 编译与静态检查，尚未在真实 Windows 宿主机完成端到端冒烟；且 Windows 进程树 Job Object 回收目前仅覆盖 `yunqiagent-worker`，主程序 `bash` 工具、备份命令与 `yq-hub` 在 Windows 上仍只回收直接子进程。

## 二进制包

发行标签 [`v3.0.0`](https://github.com/abc123669/yunqiagent/releases/tag/v3.0.0)（以 Release 页实际上传的多架构产物为准）：

- Linux x86_64：`yunqiagent-3.0.0-linux-x86_64.tar.gz`（另含可选 `linux-arm64`）
- Windows x86_64：`yunqiagent-3.0.0-windows-x86_64.zip`（另含可选 `windows-x86` / `windows-arm64`）

解压后先看包里的 `PACK-README.md`。两个程序要来自同一个包。Linux 没有单独的桌面图形程序；`tui` 只是终端界面。Windows 图形客户端不在本仓库，有那套客户端时才用 `desktop-stdio`。Linux 包在 `ubuntu-24.04` 上编译，需要 glibc 2.39 或更新。

工作区版本现为 `3.0.0`。打包发布不会自动把 DIST-04 标成已验收（双物理机断连与 2/6/24h 真实掉电浸泡仍待硬件验收）。

要自己重打：在仓库根目录运行 [`scripts/package-first-usable.sh`](../scripts/package-first-usable.sh) `--build --version 3.0.0`。包内 `PACK-README.md` 的标签和发布链接由 `--version` 或 `PACK_VERSION`（默认 `3.0.0`）填入。只有 `git push` 匹配 `v3.*`、`v2.*` 或 `v*-first-usable` 的标签时，[`.github/workflows/release-packs.yml`](../.github/workflows/release-packs.yml) 才会发 GitHub Release（正式标签如 `v3.0.0` 发正式 Release，带 `-` 后缀如 `v3.0.0-rc.1` 自动标 `--prerelease`）。Actions 里手动 `workflow_dispatch` 只上传产物，即使点在某个标签上也不发 Release。不要 force-push `main`。

发布步骤：

1. 含发布变更与门禁通过的提交就是要标记的那一次提交。
2. `git tag -a v3.0.0 <提交> -m "YunqiAgent 3.0.0 release"`
3. `git push origin v3.0.0`
4. 等 Release packs 工作流变绿。资产出现在上面的标签页，旁边有一份压缩包的 `SHA256SUMS`。

## 准备

1. Rust。仓库根目录已提供 [`rust-toolchain.toml`](../rust-toolchain.toml)，**锁定工具链为 `1.90.0`**（附 `rustfmt`、`clippy` 组件，避免新版 LLVM 在 arm64 树莓派上的已知崩溃）；根清单 `Cargo.toml` 声明 `rust-version = "1.85"`、edition 2024。首次进入仓库由 rustup 自动拉取 `1.90.0`。另：可选特性 `yq-plugin --features wasm`（默认关闭）因 `wasmtime 51` 要求 `rustc >= 1.97`，[`.github/workflows/ci.yml`](../.github/workflows/ci.yml) 仅对该单一步骤临时使用 `1.97.0`。
2. 带 pgvector 的 PostgreSQL。仓库自带的是 [`docker-compose.yml`](../docker-compose.yml)，镜像名 `pgvector/pgvector:pg17`，端口只绑 `127.0.0.1:5432`。
3. 一个不会提交进 git 的数据库口令和 LLM 令牌。下面的示例只用占位符。

## 编译

在仓库根目录：

```bash
cargo build --locked -p yq-cli -p yq-worker
```

`Cargo.lock` 在仓库里，加上 `--locked`。产物：

- `target/debug/yunqiagent`
- `target/debug/yunqiagent-worker`

要给隔离演练留一份更小的二进制时，把上面的命令加上 `--release`，产物改到 `target/release/`。Master 用的是 `yunqiagent` 里的 `master` 子命令，不是第三个二进制。Worker 是另一个文件。

后面的命令假定你还在仓库根目录，并且已经：

```bash
export YQ=target/debug/yunqiagent
export YW=target/debug/yunqiagent-worker
```

拷到别的目录再调用也可以，只要两个文件来自同一次编译，并把这两个变量指过去。

## 最小配置

配置路径统一按 **`HOME` → `USERPROFILE`** 顺序解析为 `<home>/.yunqiagent/config.toml`（两者均未设置或为空白时，CLI 退回当前目录 `./.yunqiagent/config.toml`，Worker 明确报错）。CLI（`yunqiagent`）、Worker（`yunqiagent-worker`）、`persona`、`checkpoint`、备份与提醒目录现已共享同一套解析口径，Windows 上不设 `HOME` 也会自动落到 `%USERPROFILE%\.yunqiagent\`；若需显式覆写目录，仍可设置 `HOME`。

不连数据库也可以生成模板。已存在的文件不会被覆盖。

```bash
"$YQ" config --init
"$YQ" config
```

`config` 不带 `--init` 时会打印当前生效项，数据库口令打成 `***`，短密钥也打成 `***`。不要把这份输出或 `config.toml` 贴进 issue、PR 或聊天。

打开 `~/.yunqiagent/config.toml`，至少改这两处：

- `[database].url`：指向你的本机库。模板里的 `<用户名>:<密码>` 是占位，不是可用口令。
- `[llm].api_key`：只有要跑 `repl` 或真实模型时才填。冒烟迁移和 `hub scan` 不需要它。默认 `base_url` 是 `http://127.0.0.1:3000/v1`，`model` 是 `deepseek-chat`。没有网关就不要跑 `repl`。

`[hub]` 默认 `enabled = false`。第一天保持关闭。`serve` 在它为 false 时不会拉起 Hub 常驻消费者。`default_workspace` 留空时，Life 和 `companion_delegate` 用进程当前目录当边界；当前目录若是文件系统根 `/`，这两条委派会直接失败。要试这条边界时，把它设成一个已经存在、而且不是 `/` 的目录。操作员自己的 `hub submit` 不走这条边界。

`[life]`（生活系统 / 心迹）同样默认 `enabled = false`（零后台唤醒与费用、无遥测；空配置或空库首启会自动打印引导）；如需开启可执行 `"$YQ" life enable`（或 `"$YQ" config --init --enable-life`），随时可用 `"$YQ" life disable` 或 `YQ_LIFE_ENABLED=false` 关闭、`"$YQ" life clear all --yes` 清空记录。完整的上线必备项与可标注边界清单见 [`docs/release-criteria.md`](release-criteria.md)。

也可以不写文件，用环境变量。名称和 `.env.example` 一致，复制后自己改，不要把填好的 `.env` 提交：

- `DATABASE_URL`
- `YQ_LLM_BASE_URL`、`YQ_LLM_API_KEY`、`YQ_LLM_MODEL`（可选）

环境变量会盖过文件里的同名项。

## 数据库

在仓库根目录，自己设口令再起容器。文件头里那条带 `/mnt/kingston-data` 的 `docker run` 是作者机器上的旧记录，不要照抄。

```bash
export POSTGRES_PASSWORD='换成你自己的口令'
docker compose -f docker-compose.yml up -d
```

默认用户 `yunqi`，库名 `yunqiagent`，只监听本机。对应连接串：

```text
postgres://yunqi:<你的口令>@127.0.0.1:5432/yunqiagent
```

把这串写进 `[database].url` 或 `DATABASE_URL`。本机没有 compose 插件时，自己准备一台带 pgvector、只监听 `127.0.0.1` 的 PostgreSQL，连接串按实际用户和库名写。不要为了绕过 compose 去改系统 unit。

然后：

```bash
"$YQ" migrate
```

成功时打印内嵌迁移数量（3.0.0 共 29 个迁移：`001`–`029`）和「数据库迁移完成」。没有 `vector` 扩展时，`001` 会失败，这是预期，换带 pgvector 的库再跑。

## 自检：`doctor`

库连上、迁移跑完之后，先敲这一条只读命令，它逐项说清这台机器还差什么：

```bash
"$YQ" doctor
```

检查八项：配置目录、配置文件能不能解析、数据库地址是不是还留着模板占位符、模型密钥填没填、人格文件、库连不连得上、`vector` 扩展、迁移版本。每项一行结论，后面跟一句「下一步」；有硬阻塞（配置文件写坏、库连不上）时退出码是 1，脚本里 `"$YQ" doctor && ...` 就能当门禁。

它**只读**：不建表、不迁移、不改配置，也不打印连接串和密钥——要修就按每项后面的提示自己敲命令。`⚠️` 是能用但会走降级路径（例如没填 `[llm].api_key` 时 `repl` 用不了、迁移和 `hub scan` 照跑）；`⏭️` 是前置条件没满足、这次没法判断，不是通过。

## 冒烟

### 不需要数据库

```bash
"$YQ" --help
"$YQ" config
"$YW" discover
```

`discover` 只看 PATH 里有没有 `codex`、`claude`、`hermes`。什么都没有时，打印「没有检测到可运行的 Codex、Claude Code 或 Hermes CLI。」这是空结果，不是程序坏了。它不读数据库，也不打印凭据。

### 需要数据库

先完成上面的 `migrate`。

```bash
"$YQ" hub scan
"$YQ" hub tasks
"$YQ" hub capacity
"$YQ" mem list --limit 5
```

`hub scan` 会再确保 Hub 相关迁移已经加上，然后探测 PATH。探测的名字比 Worker 多两个：`opencode` 和 `dsh`。一个都没有时，打印「（探测全空：PATH 中没有 codex/claude/hermes/opencode）」。空表是成功的冒烟。

`hub tasks` 在新库上应为空。`mem list` 同样可以为空。

`hub capacity` 是只读诊断：每个已登记执行器一行，打印类型、启用位、是否在路由白名单、并发上限、当前活跃（`starting` + `running` 执行行）和还能领几个，另带 `hub scan` 时探测到的版本、探测时间和路径，末尾单列「未回填执行器的 auto 领取」。它不改状态、不参与派发；版本 / 探测时间 / 路径是快照，注册表不会自己失效，探测时间过旧时把可用位按过时信息看待。`--json` 输出同一份数据，供脚本消费。

不要把 `hub submit --wait` 当成第一天的冒烟。默认 `hub submit` 只把任务写成 `queued` 并返回，不启动执行器。`--wait` 会真的领取这一条任务并等待外部程序。没有对应 CLI 时不必跑。

**行为变更（2026-12-09）：** `--wait` 在并发位已满时不再立即返回 `queued`，而是每 200ms 轮询等空位，一直等到领到任务、任务被取消或进入其它终态；等待期间任务留在队列里，按 Ctrl-C 只会退出等待，不会让任务开始执行。满载只在 stderr 提示一次。这条路径仍然是本机验证用途，不是 serve 的默认提交方式。

### 可选：本机 Master

这不是第一天必做，也配不成一套「本机 Worker 已连上」的冒烟。Master 必须显式给地址，不会绑 `0.0.0.0`。数据库已经能连上之后，可以单独听回环：

```bash
"$YQ" master --local-only --bind 127.0.0.1:7428
```

`--local-only` 只接受回环地址。不带这个开关时，`--bind` 只接受 Tailscale 地址，公网和通配地址会被拒绝。不给 `--bind`、也没有 `YQ_MASTER_BIND` 时，进程直接退出，提示必须指定地址。

`provision-worker --name <名字>` 在有库之后会把凭据写到 `~/.yunqiagent/worker-tokens/<id>.token`（权限 600）。终端只打印路径和 Worker ID，不打印令牌正文。

先不要接着跑 `yunqiagent-worker init` 去连 `127.0.0.1`。`init` 写文件时按 Tailnet 地址校验 `--master-url`，回环地址会被拒绝，错误是 `master_url host is outside the Tailscale address range`。`run --local-only` 读配置时才接受回环，但 `init` 写不进这样的 URL。要配 Worker，用你自己的 Tailscale 地址，旗标以 `"$YW" init --help` 为准：必填 `--worker-id`、`--name`、`--master-url`、`--credential-file`，工作区写成 `--workspace id=/已经存在的目录`。不带 `--local-only` 的 `run` 同样只接受 Tailnet 上的 `ws://`。

听一个回环端口不是跨机器验收，也不是断电验收。

## 服务、Gateway、HTTP API 与多渠道入口（3.0 / 3.1）

`3.1.0` 同时提供完整跨端网关 `yunqiagent gateway`（默认 `127.0.0.1:7430`，HTTP + WS）与轻量本机 HTTP 接口 `serve-api`（`POST /v1/chat`、`GET /healthz`、`GET /v1/notices`，默认只听回环、必须带 `YQ_API_TOKEN` ≥16 字符，配 `--tls-cert`/`--tls-key` 才允许监听非回环地址，内置多会话标签、限速与 60s 常驻提醒投递），以及手机入口 `serve-telegram`（长轮询、文字/图片/语音转写与提醒回推）和 `serve-feishu`（事件订阅回调、可选 `Encrypt Key` AES-256-CBC 解密、文字/图片/语音转写与提醒回推）。

| 命令 | 实际做什么 | 第一天 / 安全处理建议 |
| --- | --- | --- |
| `yunqiagent gateway [--bind <addr>] [--token <tok>]` | 统一跨端 HTTP + WebSocket 网关（`/health`、`/api/v1/status`、`/api/v1/sessions`、`/api/v1/sessions/:id/messages`、`/api/v1/chat`、`/api/v1/audit`、`/api/v1/memory/:id/restore`、`/ws`） | 默认监听 `127.0.0.1:7430`。**监听非回环地址时若 `auth_token` 为空会 fail-closed 拒绝启动**；跨机暴露必须配 `--token`、`[gateway].auth_token` 或 `YQ_GATEWAY_TOKEN` 并前置 TLS/Tailscale，建议同时开启 `[hub].interactive_workspace`。同 `session_id` 并发聊天自动走会话互斥锁（返回 HTTP `409` / WS `busy`），HTTP 读超时 15s（`408`）、请求体上限 1 MiB（`413`） |
| `yunqiagent serve` | OneBot11 服务，外加心跳 | 先别开。模板里的反向端点是 `0.0.0.0:6700`，会听所有网卡。非回环要配 `YQ_ONEBOT_ACCESS_TOKEN`。主机工具默认只给 `YQ_TRUSTED_ONEBOT_USER_ID` 指向的私聊，或按 `[remote_auth]` 分级授权 |
| `yunqiagent serve-kenkin` | 连 Kenkin 的反向 WebSocket | 需要你自己的令牌，写在 `[kenkin]`，不要提交 |
| `yunqiagent serve-official --probe` | 用官方机器人凭据取 token 并查机器人信息，然后退出 | 有自己的 AppID / Secret 才跑。成功只说明网关认这个机器人，不是 Life 分享已经送到 QQ |
| `yunqiagent serve-api` | 本机回环上的 HTTP 对话接口（`POST /v1/chat`、`GET /healthz`、`GET /v1/notices` 收件箱） | 先 `export YQ_API_TOKEN=$(openssl rand -hex 24)`；非回环地址默认会被拒绝启动，要对外请同时配 `--tls-cert` / `--tls-key` |
| `yunqiagent serve-telegram` | Telegram 机器人入口：手机上加机器人就能对话，与 `serve-api` 共用同一个 Agent、同一张 `sessions` 表 | 先 `export YQ_TELEGRAM_TOKEN=123456:AA…`，并**至少给一个 `--allow-chat <chat_id>`**；不给白名单直接拒绝启动（机器人背后挂着 `bash` 与文件工具）。重启后会先丢弃停机期间积压的消息，不重放 |
| `yunqiagent serve-feishu` | 飞书机器人入口：手机飞书里跟应用机器人说话，与 `serve-api` / `serve-telegram` 共用同一个 Agent、同一张 `sessions` 表 | 先把 App ID / Secret 放进 `YQ_FEISHU_APP_ID` / `YQ_FEISHU_APP_SECRET`（或 `--secret-file`），把飞书后台「事件订阅」里的 Verification Token 放进 `YQ_FEISHU_VERIFICATION_TOKEN`（后台勾了 `Encrypt Key` 就再加 `--encrypt-key` / `YQ_FEISHU_ENCRYPT_KEY`，否则每条回调都会被拒），并**至少给一个 `--allow-chat <chat_id>`**；缺白名单或缺令牌都直接拒绝启动。回调地址必须 HTTPS，对外套反向代理，本进程只监听回环 |
| `yunqiagent master` | Worker 的 WebSocket 控制面（协议 v3） | 见上一节，只绑你显式给出的地址 |

官方机器人凭据放在 `[qq_official]` 的 `app_id` / `client_secret`，或环境变量 `QQ_OPEN_APPID` / `QQ_OPEN_SECRET`。Life 主动私聊收件人是 `YQ_LIFE_OFFICIAL_C2C_OPENID`。这些都留在本机。

### 3.0.0 新增配置段速查（`~/.yunqiagent/config.toml`）

全字段均为 `#[serde(default)]`，老配置文件缺段即可平滑升级：

- **`[qq_official]`**（兼容 `[qqofficial]` 别名）：`app_id`、`client_secret`、`sandbox = false`、`markdown = true`。默认开启 QQ 官方 Bot API v2 原生 Markdown（`msg_type = 2` + `markdown.content`）富文本直发（被动回复与主动推送均支持，仅对 QQ 不支持的 GFM 表格做缩进列表适配，并采用空行段落级语法安全分片；单片超限不可安全切分时整体降级纯文本）；设为 `markdown = false` 时完全回退旧的纯文本降级路径（`markdown_to_plain`）。
- **`[gateway]`**：`bind = "127.0.0.1:7430"`、`auth_token = ""`（可用 `YQ_GATEWAY_TOKEN` 或 `--token` 覆盖）、`enable_outbox_push = true`（将 `partner_outbox` 路由到 `gateway` 的主动事件实时推送给 `/ws` 客户端）。
- **`[vision]`**：`enabled = false`、`detail = "auto"`（`auto` / `low` / `high`）、`max_images = 4`（`1..=8`）。开启后支持 OpenAI Vision `image_url` 与本地图片 base64 编码直传（例如 Gateway `/api/v1/chat` 的 `images` 字段）；未启用或模型不支持视觉时自动优雅降级为文字描述。
- **`[remote_auth]`**：`admin_users = []`（支持 `user_openid` / `c2c:<openid>` / `private:<qq>` / `<qq>`）、`readonly_tools`（默认 `read`/`search`/`fetch`/`memory`/`todo`/`ask_user`/`persona`）、`confirm_write_tools`（默认 `write`/`edit`/`bash`/`delegate`/`distributed_task`）、`confirm_ttl_secs = 300`。私聊管理员直通只读工具（群聊永不自动提权），写操作通过 `/request-write <tool> <desc>` 生成一次性短码 `CFM-xxxx` 并回复 `/confirm <code>`（或 `确认 <code>`）核销；非授权用户仍保持最小权限（`memory`/`todo`/`ask_user`）。
- **`[compaction]`**：`enabled = true`、`context_window`、`trigger_tokens`、`target_tokens`、`trigger_ratio = 0.70`、`target_ratio = 0.35`、`masking_trigger_ratio = 0.48`、`masking_min_chars = 500`、`masking_keep_recent = 4`、`keep_recent_messages = 8`、`max_summary_chars = 3200`、`spill_masked_outputs = true`、`spill_dir`、`pre_compaction_flush = true`、`model_windows = {}`；并支持 `YQ_AUTO_COMPACT` / `YQ_AUTO_COMPACT_CONTEXT_WINDOW` / `YQ_AUTO_COMPACT_TRIGGER_TOKENS` / `YQ_AUTO_COMPACT_TARGET_TOKENS` / `YQ_AUTO_COMPACT_TRIGGER_RATIO` / `YQ_AUTO_COMPACT_TARGET_RATIO` / `YQ_AUTO_COMPACT_MASKING_RATIO` / `YQ_AUTO_COMPACT_KEEP_RECENT` / `YQ_AUTO_COMPACT_SPILL_DIR` 覆盖。Stage 1 零模型成本遮罩旧工具输出，Stage 2 压缩前自动提取高价值记忆并做六槽位滚动摘要，迁移 `029` 持久化检查点实现五端跨重启恢复且零污染 KV-cache 固定前缀。

## 已知缺口

下面每条都还开着。编译通过、`migrate` 成功、`hub scan` 印出空表，都不能把它们改成已验收。

- **DIST-04。** 协议和租约控制已经在代码里，2 小时 / 6 小时 / 24 小时 soak、跨物理机器、断电都没有验收。入口和「怎样才算通过」写在 [soak-acceptance.md](soak-acceptance.md)，这一轮做到哪一步写在 [rd-status.md](rd-status.md)。[#24](https://github.com/abc123669/yunqiagent/pull/24) 只是让两条真库用例可以在 CI 里跑。
- **SEC-05。** [#25](https://github.com/abc123669/yunqiagent/pull/25) 给无人值守路径加了工作区边界，仍然是部分修复。边界打开时，read / write / edit 拒绝越出工作区的路径，bash 的当前目录钉在工作区根，命令文本里能静态看见的字面路径（绝对路径、`..`、`~`、重定向目标、`--flag=value` 取值、`-C/etc` 这种贴在短选项后的值）也必须在工作区内（单独的 `/` 例外，`awk -F/` 这类字段分隔符很常见），否则执行前就被拒绝；含变量或通配展开的路径无法静态求值，按越界拒绝。heredoc 正文按数据跳过，但同一行把正文交给 `bash` / `sh` / `python3` 时仍逐词检查。`bash -c '…'`、`eval '…'` 里的脚本参数也按同一套规则再检查（最多 4 层），命令位置前面的 `FOO=1` 赋值前缀不会让 `sudo` 或 `bash -c` 躲过检查。解释器从 stdin 读到的静态文本一样检查：`bash <<< '…'` 的 here-string、`echo '…' | bash` 这类 `echo` / `printf` 管道喂入；接收方不是解释器或已经给了脚本文件时，stdin 仍是数据。`env` / `command` / `exec` / `nohup` / `nice` / `time` / `timeout` / `taskset` / `chrt` 这类透明包装命令会先剥掉，按里面那条真命令检查（`env bash -c '…'` 或 `env sudo …` 藏不住）。非 shell 解释器的内联代码（`python3 -c '…'`、`perl -e`、`ruby -e`、`node -e`、`php -r`、`lua -e`、`awk '…'`）也会按词边界取出 `/…`、`~/…`、`../…` 候选，走同一条越界检查（`//` 整除和 JS 注释不误判）。赋值给会被执行的变量的内容（`GIT_SSH_COMMAND=…`、`GIT_PAGER` / `PAGER` / `EDITOR`、`LESSOPEN`）以及 `git -c core.pager=…` 这类会被 git 交给 shell 的配置值也按命令文本检查；参数里再起的命令（`find -exec` 的子命令、`xargs` 后面的命令）同样按这套规则检查。选项取值本身就是命令的写法同样检查：`tar --to-command` / `-I`、`git --upload-pack` / `--exec`、`sort --compress-program`、`rsync -e` / `--rsh`、`script -c`、`flock -c`、`ssh -o ProxyCommand=…`，`tar --to-command='cat /etc/passwd'` 这种不再能借「一个带空格的字面路径」溜过去。位置参数就是命令的工具（`flock <file> cmd`、`watch '…'`、`strace` / `ltrace` / `valgrind` 后面那条命令）同样按这套规则检查。`env -S '…'` / `--split-string='…'` 拆出来的字符串同样按命令文本检查。`git bisect run` / `git submodule foreach` / `git difftool --extcmd=` / `git filter-branch --tree-filter=` 里再起的命令也按这套规则检查。2026-12-11 起，脚本文件内容也会在文件存在时读一遍：`bash deploy.sh`、`python3 run.py`、直接执行的 `./run.sh`（按 shebang 判断语法，需要执行位）都按同一套规则检查，上限 256 KiB；文件还不存在时，解释器拿到的脚本文件和 `./x.sh` / `./gen.py` 这类名字认得出的脚本直接拒绝（同一条命令里刚写出来再执行正是这样绕过边界的），`./target/debug/yq` 这种还没 build 的编译产物照旧放行。2026-12-11 起 vim 的脚本文件也按 ex 命令逐条检查：`vim -S script.vim`、`vim -u vimrc` 与 ex 的 `:source file` 执行的是文件里的命令，`vim -S evil.vim`（正文 `!cat /etc/passwd`）此前只看路径；`-u NONE` / `NORC` / `DEFAULTS` 不读文件。解释器选项里预加载的代码同样检查：`python3 -m pkg.mod` 的模块入口与 `node -r ./hook.js` 的 hook 文件会按脚本内容读一遍，工作区里找不到的模块与裸模块名照旧放行。`sed -f script.sed` 与 `awk -f prog.awk` 的程序文件也一样：sed 文件按 sed 语法找 `e` / `s///e` / `r` / `w`，awk 文件按候选路径扫描（`system(…)`、`getline < "…"`、`print > "…"`），文件还不存在时同样拒绝。`ssh -F config` 指到的配置文件也读一遍：`ProxyCommand` / `LocalCommand` 与 `Match exec "…"` 按命令文本检查，`Include` 的简单路径跟着读，`-F none` 不读文件。`perl -I. -MEvil` / `ruby -I lib -r evil` 预加载的模块文件也按脚本内容检查：写成路径的 require（`-r./evil.rb`）直接查，模块名按 `-I` 目录找 `Foo/Bar.pm` / `foo.rb`，找到才读，来自 site-packages 的模块照旧放行。`tclsh script.tcl` / `wish` / `expect -f script.exp` 的脚本文件也按候选路径检查：exp 里的 `spawn` / `exec` 起的是真实进程，`expect -c '…'` 的内联命令同样按候选路径查。2026-12-11 起 `make` 读到的 Makefile 也按命令文本检查：不带参数时按 `GNUmakefile` / `makefile` / `Makefile` 的顺序找工作区里的 Makefile，TAB 配方（剥掉行首 `@` / `-` / `+`）、行内配方 `all: ; …`、`$(shell …)` 与 `NAME != …` 都逐条检查，`include` 的简单路径跟着读（相对 Makefile 所在目录），`-f evil.mk` 指到的文件同理；`-f -` 与带变量/通配的 include 按算不准拒绝。git 自己执行的钩子脚本也读一遍：`git commit` / `merge` / `push` / `checkout` / `switch` / `rebase` / `am` / `gc` 会跑 `.git/hooks/` 下同名的可执行文件（没有 shebang 时用 `sh`），`-c core.hooksPath=…` 指到别处时按它找，`--no-verify` 跳过钩子时不读。这仍然只是意外拦截，不是操作系统沙箱：运行时才拼出来的字符串、独立执行身份都不在检查范围，Windows 侧进程树也还没做。REPL、TUI、桌面、授权私聊，以及操作员的 `hub submit`，默认没有这条边界。细节在 [upgrade-ledger.md](upgrade-ledger.md) 的 SEC-05 一节。
- **LIFE-01。** [#28](https://github.com/abc123669/yunqiagent/pull/28) 把占坑和送达分开记了，仍然是部分修复。`confirmed_at` 只表示出口 Future 返回了 `Ok`，不是 QQ 平台回执。没有真实 QQ / OneBot 送达，也没有 soak，就不能当成投递已经证明。要看完整行为，读 [upgrade-ledger.md](upgrade-ledger.md) 的 LIFE-01 一节。不要把还不会写 `outcome` 的旧二进制和这一版同时对着同一个库跑。
- **SEC-04。** [#27](https://github.com/abc123669/yunqiagent/pull/27) 已把检查点、工具证据和控制台诊断接进共享脱敏。没有线上或 soak 验收。同一轮回灌给模型的工具结果原文和会话正文不在那条范围。
- 当前 Codex、Claude Code、Hermes、OpenCode、DeepSeek Harness 都是 `unproven`。`yunqiagent reconcile-task <uuid> --confirmed-safe-to-replay` 不会把它们重新入队。清理现场后提交新任务。说明见 [release-rollback.md](release-rollback.md)。

## 和发布脚本的关系

朋友这一页到 `migrate` 和 `hub scan` 就可以停。隔离切换才用 [`scripts/release-cutover.sh`](../scripts/release-cutover.sh)。

它默认只检查和打印。子命令是 `preflight`、`backup`、`isolated-verify`、`print-cutover`、`print-rollback`。只有对明确的隔离目标加上 `--apply` 才会写备份或迁隔离库。它不下载二进制，不调用 `reconcile-task`，也不去改 `/etc/systemd`。

`preflight` 要求你自己指出四个已经存在的文件，以及备份目录。Master 指向这次编译的 `yunqiagent`，Worker 指向 `yunqiagent-worker`：

```bash
export NEW_MASTER_BIN=/绝对路径/yunqiagent
export NEW_WORKER_BIN=/绝对路径/yunqiagent-worker
export OLD_MASTER_BIN=/绝对路径/上一版/yunqiagent
export OLD_WORKER_BIN=/绝对路径/上一版/yunqiagent-worker
export YQ_OPS_BACKUP_DIR=/绝对路径/隔离备份目录
export YQ_ISOLATED_DATABASE_URL='postgres://yq_test@127.0.0.1:5432/yq_isolated_restore'
scripts/release-cutover.sh preflight
```

没有旧二进制时不要编一个 URL。先只做上面的源码冒烟。真要切换时，按 [release-rollback.md](release-rollback.md) 在隔离环境走，Master 和 Worker 必须来自同一提交，并且一起换、一起回。先不要对真实生产执行 `--apply`。

## 相关文档

- [upgrade-ledger.md](upgrade-ledger.md)：问题状态。以那里的「部分修复 / 未验收」为准，不以本页的冒烟为准。
- [release-rollback.md](release-rollback.md)：隔离发布和回滚。
- [soak-acceptance.md](soak-acceptance.md)：soak 与跨机缺口。
- [rd-status.md](rd-status.md)：DIST-04 软件控制做到哪一步。
- [stage3-acceptance.md](stage3-acceptance.md)：更早的阶段验收记录，不是这一页的通过标准。
- [multi-agent-lanes.md](multi-agent-lanes.md)：并行修改时的车道。本页不改变车道分工。
