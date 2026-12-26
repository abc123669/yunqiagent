# 最快上手：一条命令开始对话

这一页只干一件事：让你的机器上出现一个**能对话**的 `yunqiagent`。三步之内跑起来；哪一步需要你自己准备东西，页面上直接写清楚。

它不替代 [first-usable.md](first-usable.md)（那份讲迁移、Hub、Worker、Master 和服务），也不改台账里的验收状态。

维护署名：云栖。本文件与仓库同许可（BUSL-1.1，详见根目录 `LICENSE` 与 `LICENSE-NOTICE`）。

## 你需要准备什么

| 东西 | 必需 | 说明 |
| --- | --- | --- |
| `yunqiagent` 二进制 | 是 | 用预发布包，或自己编译（见文末）。单个文件，不用安装。 |
| Docker | 二选一 | 脚本用它起一个带 pgvector 的 Postgres。没有 Docker 就走「手动路径」，自己装 PostgreSQL + pgvector。 |
| 模型 API | 是 | 任意 OpenAI 兼容接口：地址、模型名、令牌。没有令牌只能跑到报错，聊不起来。 |

数据库不是可选项：记忆、会话、用量都落在 PostgreSQL 里，`repl` 启动时会连库。这是这一版的结构，不是配置问题。

## 路径 A：有 Docker（推荐）

### 1. 拿到二进制

3.0.0 发行包：<https://github.com/abc123669/yunqiagent/releases/tag/v3.0.0>

- Linux：`yunqiagent-3.0.0-linux-x86_64.tar.gz`（另含可选 `linux-arm64`）
- Windows：`yunqiagent-3.0.0-windows-x86_64.zip`（另含可选 `windows-x86` / `windows-arm64`）

解压，进去。包里同时有 `scripts/quickstart.sh`、`scripts/quickstart.ps1` 和这一页。

```bash
tar xzf yunqiagent-3.0.0-linux-x86_64.tar.gz
cd yunqiagent-3.0.0-linux-x86_64
```

### 2. 跑那一条命令

Linux / macOS（WSL 同理）：

```bash
bash scripts/quickstart.sh
```

Windows PowerShell（在解压目录里）：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\quickstart.ps1
```

它会依次：

1. 找到同目录的 `yunqiagent`；
2. `docker run` 一个 `pgvector/pgvector:pg17` 容器，名字 `yunqiagent-pg`，只监听 `127.0.0.1:5432`，数据放命名卷 `yunqiagent-pgdata`；
3. 等 `pg_isready` 通过（最多 90 秒）；
4. 问你模型地址 / 模型名 / 令牌；
5. `yunqiagent migrate`；
6. 进 `repl`。

第一次运行会先拉镜像（约 100 MB）。容器已经存在时脚本直接复用，口令从容器里读，不会再问数据库口令。

### 3. 说第一句话

看到 `你 >` 就可以打字了。`/exit` 或 Ctrl-D 退出。

```
═══════════════════════════════════════════
  yunqiagent REPL
  会话 ID: ...
═══════════════════════════════════════════
你 > 你好，介绍一下你自己
```

想用全屏界面（ratatui）换成：

```bash
bash scripts/quickstart.sh --tui
```

`--tui` 只是把第 6 步换成 `yunqiagent tui`，前面几步完全一样。

## 路径 B：没有 Docker，用本机 PostgreSQL

要求：PostgreSQL 16 或 17，并且装了 `vector` 扩展（pgvector）。`001` 迁移会执行 `CREATE EXTENSION vector`，没有扩展就会在这里失败，这是预期行为。

```bash
export DATABASE_URL='postgres://你的用户:你的口令@127.0.0.1:5432/你的库名'
bash scripts/quickstart.sh --no-db
```

`--no-db` 跳过 Docker 那一步，直接用你给 `DATABASE_URL`。其余流程一样：问模型配置 → 迁移 → REPL。

安全口径：库只监听 `127.0.0.1`；口令和令牌只留在你机器上，不要贴进 issue、PR 或聊天。

## 模型 API 怎么填

脚本问三项：地址、模型名、令牌。地址是**OpenAI 兼容**的 `…/v1`，常见写法：

| 场景 | 地址 | 模型名 |
| --- | --- | --- |
| 自建 NewAPI / one-api 中转 | `http://127.0.0.1:3000/v1` | 你那台网关上配的名字，例如 `deepseek-chat` |
| DeepSeek 官方 | `https://api.deepseek.com/v1` | `deepseek-chat` |
| OpenAI 官方 | `https://api.openai.com/v1` | `gpt-4o-mini` 之类你自己的可用模型 |
| 其它 OpenAI 兼容服务 | 服务方给的 `…/v1` | 服务方的模型名 |

模型名以你那家服务商的实际清单为准；填错时第一句话就会返回 4xx/5xx，把错误原样贴出来看。

三项也可以先用环境变量给，脚本就不再问：

```bash
export YQ_LLM_BASE_URL='https://api.deepseek.com/v1'
export YQ_LLM_MODEL='deepseek-chat'
export YQ_LLM_API_KEY='sk-...'
bash scripts/quickstart.sh
```

同理，`POSTGRES_PASSWORD` 可以先设；不设时容器口令随机生成并只存在于容器里。

## 想固定下来：写配置文件

脚本不写配置文件，每次靠环境变量。若直接运行 `./yunqiagent config` / `repl` / `migrate` / `gateway` 且检测到空配置或空库，程序会自动打印**首次启动引导**（包含生成模板、开启生活系统与隐私可关闭声明）。要固定配置，用模板：

```bash
./yunqiagent config --init                  # 写到 $HOME/.yunqiagent/config.toml（权限 0600，已存在不覆盖；默认 [life].enabled = false）
./yunqiagent config --init --enable-life    # 可选：生成模板同时一键开启生活系统（[life].enabled = true）
./yunqiagent config                         # 打印当前生效值（含 [life] 状态），口令和短密钥都打成 ***
```

模板里至少改 `[database].url` 和 `[llm].api_key`。环境变量会盖过文件同名项：`DATABASE_URL`、`YQ_LLM_BASE_URL`、`YQ_LLM_API_KEY`、`YQ_LLM_MODEL`、`YQ_GATEWAY_TOKEN`、`YQ_AUTO_COMPACT`、`YQ_LIFE_ENABLED`。

### 生活系统（`[life]`）默认策略、一键开启与隐私边界

- **出厂默认策略**：`[life].enabled = false`（默认关闭）。在未经你主动开启前，不会在后台定时唤醒、不会主动联网或发消息，也不产生任何后台 Token 费用与 DB IO（`AppConfig`、`LifeConfig` 与默认配置模板保持完全一致）。
- **如何开启与受控试跑**：
  - 生成配置模板后，一键开启：`./yunqiagent life enable`（或在初始化时直接运行 `./yunqiagent config --init --enable-life`）；
  - 建议先跑一轮受控试跑 `./yunqiagent life run-once` 验证数据库与模型可用，再用 `./yunqiagent life status` 查看今日唤醒与预算用量；常驻服务需重启 `yunqiagent serve` / `serve-official` 生效。
- **隐私边界与随时可关闭声明**：
  - **本地可控、无遥测**：记忆、会话、心迹与所有凭据只保存在你自己的 PostgreSQL 与本机 `~/.yunqiagent/config.toml`（Unix 权限 `0600`），绝不向第三方上报遥测，密钥绝不进项目目录；
  - **联网与外发边界**：开启 `[life]` 后，后台探索仅以只读 GET 请求访问 `[life].whitelist` 白名单公开域名，并受每日唤醒/调用/Token/分享上限（`[life.caps]`）与勿扰窗（`[life.quiet_hours]`）硬约束；对外主动分享需显式配置收件人；
  - **随时关闭与清空**：执行 `./yunqiagent life disable`（或设置环境变量 `YQ_LIFE_ENABLED=false`）即可立即关闭，关闭态零后台唤醒、零 DB IO、零模型调用；如需清除历史心迹记录，执行 `./yunqiagent life clear all --yes`。

### 3.0.0 常用扩展入口（可选）

跑通对话后，可按需在 `~/.yunqiagent/config.toml` 或命令行开启以下 3.0 能力：

- **本地/内网跨端网关（`yunqiagent gateway`）**：运行 `./yunqiagent gateway` 默认监听 `127.0.0.1:7430`（提供 `GET /health`、`POST /api/v1/chat`、`/api/v1/status`、`/api/v1/sessions`、`/api/v1/audit`、`/ws`）。如需监听非回环地址，**必须**配置 `--token`、`[gateway].auth_token` 或 `YQ_GATEWAY_TOKEN`，否则 fail-closed 拒绝启动。
- **多模态视觉（`[vision]`）**：配置 `[vision]`（`enabled = true`、`detail = "auto"`、`max_images = 4`）即可让视觉模型接收 `image_url` / 本地图片 base64；关闭或文本模型自动优雅降级。
- **远程聊天分级授权（`[remote_auth]`）**：配置 `[remote_auth].admin_users` 后，本人在远程私聊可直接调用只读工具，写操作通过 `/request-write <tool> <desc>` + `/confirm <code>` 二次确认放行（群聊永不自动提权）。
- **长上下文自适应压缩（`[compaction]`）**：默认开启（迁移 `029` 跨重启无损恢复），可按需在 `[compaction]` 或 `YQ_AUTO_COMPACT*` 调整上下文窗口与水位比例。

Windows 上 3.0.0 已统一按 **`HOME` → `USERPROFILE`** 回退顺序解析配置目录（CLI 与 Worker 一致）：不设 `HOME` 时自动使用 `%USERPROFILE%\.yunqiagent\`；如需显式指定其它用户目录，可按需设置：

```powershell
$env:HOME = "C:\path\to\custom-home"
```

> **Windows 实验性支持提示**：Windows 发行包与 `scripts/quickstart.ps1` 目前仅经 CI 编译与静态检查，尚未在真实 Windows 宿主机完成端到端冒烟，且 Windows 进程树回收（Job Object）目前仅覆盖 `yunqiagent-worker`。

## 出问题先跑一遍自检（`3.1.0` 新增 `doctor`）

配置写坏、库没起、迁移落后，这三件事以前各表现成一句底层报错。现在有一条只读命令把它们一起说清：

```bash
./yunqiagent doctor
```

每项一行结论，末尾一句总结；有硬阻塞时退出码是 1。它不建表、不迁移、不改配置，也不打印连接串和密钥。

```text
yunqiagent 自检（只读，不建表、不迁移、不改配置）
✅ 配置目录    /home/you/.yunqiagent
✅ 配置文件    /home/you/.yunqiagent/config.toml 可解析
✅ 数据库地址   已填（doctor 不打印连接串）
✅ 模型配置   已配密钥（模型 deepseek-chat，网关 http://127.0.0.1:3000/v1）
✅ 人格文件   没有 persona.toml，用内置默认人格
✅ 数据库连接   连上了
✅ pgvector   已安装 vector 扩展
✅ 迁移版本    30 / 30（已是最新）
8 项检查：8 项通过、0 项提醒、0 项失败、0 项跳过
```

`⚠️` 是能用但会走降级路径（例如没填 `api_key` 就只能跑迁移和 Hub 冒烟）；`❌` 是必须先修；`⏭️` 表示前置条件没满足、这次没法判断（不是通过）。
## 看到什么算跑通了

按顺序核对，每一步都有明确的「成功长相」：

1. **二进制能跑**：`./yunqiagent --help` 印出子命令列表，含 `repl`、`tui`、`migrate`、`config`。
2. **容器起来了**：`docker ps` 里 `yunqiagent-pg` 是 `Up`，`docker exec yunqiagent-pg pg_isready -U yunqi -d yunqiagent` 回 `accepting connections`。
3. **迁移过了**：脚本打印「数据库迁移完成」。
4. **自检全绿**：`./yunqiagent doctor` 末尾那行是「0 项失败」。
5. **能对话**：`repl` 里第一句话有回复，不是报错。

## 确认 worker 在跑

`repl` 只需要数据库，不需要 worker；但用 `hub submit` 委派任务、或让 `serve` 接分布式任务时，worker 必须活着。重启完别只看「命令没报错」，一条命令确认：

```bash
systemctl --user is-active yunqiagent-worker      # 单元名见 deploy-runbook.md 第五节
# 系统级安装改成：
# sudo systemctl is-active yunqiagent-worker
```

回 `active` 就是起来了。回 `inactive` / `failed` / 报 unit 不存在时，按顺序看三条，每条都有明确的长相：

1. `systemctl --user status yunqiagent-worker --no-pager | head -20` —— 最后几行通常就是起不来的原因（缺 `DATABASE_URL`、缺 `YUNQIAGENT_PROVIDER_KEY`、二进制路径不对）。
2. `journalctl --user -u yunqiagent-worker -n 50 --no-pager` —— 完整启动日志，`Started` 之后紧跟退出码就是崩溃。
3. `ls -l ~/.local/bin/yunqiagent-worker` —— 二进制在不在、有没有执行位。

进程活着不等于连上了：在能连到同一个 Master（和同一个库）的机器上跑一次 `./yunqiagent workers`，输出里那台 worker 的 status 列应是 `online`，executors 列能看到它注册的执行器（每行是「worker_id、显示名、系统、状态、执行器、workspaces」用制表符分隔）。输出为空、或连库就报错，说明 worker 还没连上 Master / 库不在这一台 —— 先确认 `DATABASE_URL` 指的是同一个库，再回到第 1、2 条看 worker 侧的日志。

> 只有同时满足「unit 是 active」和「`workers` 里是 online」，才算 worker 真的在跑。

## 常见报错

| 现象 | 原因 | 怎么办 |
| --- | --- | --- |
| `没有找到 docker` | 机器上没有 Docker | 装 Docker Desktop / Engine，或走路径 B。 |
| `docker 命令在，但守护进程没有响应` | Docker 装了没启动 | 启动 Docker Desktop，确认 `docker ps` 能跑。 |
| `docker run 失败` / 端口被占 | 5432 已被别的 Postgres 占着 | 先停掉旧的，或 `POSTGRES_PORT=5433 bash scripts/quickstart.sh`（同时改 `DATABASE_URL` 的端口）。 |
| `无法连接数据库…pool timed out` | 连接串指不到库 | 核对 `DATABASE_URL` 的主机、端口、用户、库名；路径 A 下先看 `docker ps`。 |
| 迁移在 `001` 失败 | 库里没有 `vector` 扩展 | 用带 pgvector 的库（镜像 `pgvector/pgvector:pg17` 自带）。 |
| 第一句话返回 401 / 403 | 令牌不对或没有权限 | 核对令牌与服务商的控制台；令牌只填在 `YQ_LLM_API_KEY` 或配置文件里。 |
| 第一句话返回 404 | 地址少了或多了 `/v1` | 地址要以 `/v1` 结尾，后面不要再带 `/chat/completions`。 |
| `Missing environment variable: YUNQIAGENT_PROVIDER_KEY` | `hub submit --wait` 在本进程里起执行器，不继承 serve 的 systemd 环境 | 见 [`deploy-runbook.md`](deploy-runbook.md) 第七节；或去掉 `--wait` 交给 serve 领取。 |
| `global/pg_filenode.map: Permission denied` | PostgreSQL 数据目录属主不是 999（容器内 postgres 的 uid） | 停容器 → `chown -R 999:999 <pgdata>` → 起容器，详见 deploy-runbook 第七节。 |

Linux 包的一个无关警告：在 Ubuntu 24.04 上编译的二进制，在较旧的 glibc（例如 Debian 12 的 2.36）上启动时会打印一行

```
weak version `GLIBC_2.39' not found (required by ./yunqiagent)
```

这是**弱符号**提示，实测程序照常启动、`--help`、`config`、`repl` 都能跑。如果你那边直接报 `version GLIBC_2.39 not found` 并退出，那是硬性缺符号，换 Ubuntu 24.04 一类的系统，或用源码编译。

## 已经有一台在跑的机器，要升级

看 [`deploy-runbook.md`](deploy-runbook.md)：预检、`rsync -a` 的 mtime 坑、编译耗时、
迁移自检、三服务重启、真实任务验收，以及三个真机才会遇到的坑（缺 `YUNQIAGENT_PROVIDER_KEY`、
PostgreSQL 数据目录属主错配、`E0432` 其实没重编）。

## 从源码编译（不走二进制包）

```bash
cargo build --locked -p yq-cli -p yq-worker
YQ=target/debug/yunqiagent bash scripts/quickstart.sh
```

`rust-toolchain.toml` 已将仓库编译工具链锁定为 **`1.90.0`**（附 `rustfmt`、`clippy`，避免 arm64 上新版 LLVM 崩溃）；根清单声明 `rust-version = "1.85"`、edition 2024。首次进入仓库由 rustup 自动切换至 `1.90.0`。脚本会自动在 `./target/release/`、`./target/debug/` 里找二进制，找不到时用 `YQ=` 指定。

## 哪些还需要你在真机上确认

下面这些**我这边没有真实环境**，只能说「按设计应该如此」。你跑通之后如果哪条不对，直接贴报错，我改。

> 2026-12-11 的真机部署已经补上了其中 1–3 的真实验证（编译、迁移 v11→v23、服务重启、
> 一条真实 Hub 任务），过程与坑都写进了 [`deploy-runbook.md`](deploy-runbook.md)。
> 但**那是另一台机器的结果**，不是你在自己机器上跑通的证据；下面的清单按你的机器重新核对。

1. **Docker 起库**：沙箱里没有 Docker 守护进程，`docker run`、`pg_isready` 轮询、复用已有容器这三段只在逻辑上验证过（`--print-only` 打印的就是会执行的命令）。真机部署用的是已有容器，不是这条路径。
2. **迁移成功**：3.0.0 内嵌 **29 个**纯追加迁移（`001`–`029`）；40 条真库集成用例（含 `001`→`029` 升级与 `024`–`029` 伙伴/压缩表）已在隔离 PostgreSQL 16 + pgvector 实跑 40/40 通过，但在你自己的机器上仍建议核对 `migrate` 打印的「内嵌迁移 29 个」和「数据库版本 x / 29」。
3. **真实模型对话**：沙箱没有真实令牌。真机上 official 已连上 QQ 网关、模型就绪，但 `repl` 的端到端回复仍建议你自己说一句确认。
4. **Windows**：`scripts/quickstart.ps1` 在沙箱里没有 PowerShell 可跑，只做了静态检查。按路径 B 的命令手工跑是更稳的退路。
5. **全屏 TUI**：`--tui` 需要真终端；沙箱里没有 TTY。

## 已知边界

- 这一版 `repl` / `tui` **必须**有 PostgreSQL。需要一个不依赖数据库的纯对话模式，是另一件事，不在这版里。
- 桌面图形客户端不在本仓库；`desktop-stdio` 是给已有 Windows 客户端做 NDJSON 桥的。
- `serve` 是 OneBot11 WebSocket，不是 HTTP API；第一天先别开。如需本地/内网 HTTP + WebSocket 接口，请使用 `yunqiagent gateway`（默认仅监听 `127.0.0.1:7430`，非回环强制鉴权）。
- DIST-04 的 soak / 跨机 / 断电，SEC-05 的工作区边界，LIFE-01 的真实 QQ 送达，SEC-04 的线上验收，全部**未关闭**。跑通这一页不代表它们验收了；完整的「上线必备项与可标注边界项」逐条清单见 [`docs/release-criteria.md`](release-criteria.md)。
