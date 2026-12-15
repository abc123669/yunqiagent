# YunqiAgent 3.0 多架构二进制发行包

这是 YunqiAgent 3.0 的命令行主程序与 Worker 二进制发行包（非图形安装器）。解压后两个程序放在同一目录，请配套升级与回退；切换现网前务必先做数据库快照与隔离演练。

工作区版本号为 `__PACK_VERSION__`。这一包的发布标记是 `__PACK_TAG__`。请注意：DIST-04 的跨物理机断连与 2/6/24 小时真实掉电浸泡目前尚未在双机硬件上完成验收。

发布页：<https://github.com/abc123669/yunqiagent/releases/tag/__PACK_TAG__>

上面的版本号、标签名和发布链接由打包脚本按 `--version` / `--tag`（或环境变量 `PACK_VERSION` / `PACK_TAG`）校验一致性后填入；缺省是 `3.0.0` / `v3.0.0`。

## 里面有什么

- `yunqiagent`（Windows 上是 `yunqiagent.exe`）：主程序。迁移、配置、REPL、TUI、统一跨端网关（`gateway`）、Hub、Master、Life、人格与记忆审计都在这里。Master 是子命令 `master`，不是第三个文件。
- `yunqiagent-worker`：本机执行器。连上 Master 之后跑任务。必须和主程序来自同一次发布。
- `LICENSE`、`LICENSE-NOTICE`、`LICENSE-APACHE`：采用 **BUSL-1.1（Business Source License 1.1）** 许可——非商用场景默认自由使用，商用需授权（联系方式见 `LICENSE-NOTICE` 与仓库 README）；**Change License = `Apache-2.0`**（全文见 `LICENSE-APACHE`），**Change Date = 各版本发布日 + 4 年**。
- `SHA256SUMS`：包内全部文件的 SHA-256 校验清单（含 Linux/macOS/Windows 校验命令说明）。
- `docs/quickstart.md`：**最快上手**——三条命令开始对话。想马上聊，读这一页。
- `scripts/quickstart.sh`（Linux）、`scripts/quickstart.ps1`（Windows）：一条命令起库、迁移、进 REPL。
- `docs/first-usable.md`：迁移、Hub、Worker、Master 与冒烟的完整口径。
- `BUILD.txt`：版本、编译目标和提交号。

## 怎么跑

Linux 在解压目录先校验完整性与版本号：

```bash
sha256sum -c --strict SHA256SUMS
chmod +x yunqiagent yunqiagent-worker
./yunqiagent --version
./yunqiagent-worker --version
./yunqiagent --help
./yunqiagent-worker --help
```

Windows 在该目录打开 PowerShell：

```powershell
Get-FileHash -Algorithm SHA256 .\yunqiagent.exe, .\yunqiagent-worker.exe
.\yunqiagent.exe --version
.\yunqiagent-worker.exe --version
.\yunqiagent.exe --help
.\yunqiagent-worker.exe --help
```

最快到「能对话」：装 Docker，然后在解压目录

```bash
bash scripts/quickstart.sh        # Linux
```

```powershell
powershell -ExecutionPolicy Bypass -File scripts\quickstart.ps1   # Windows
```

它会起一个只监听 `127.0.0.1` 的 pgvector 容器、问你模型地址 / 模型名 / 令牌、跑迁移，然后进 REPL。细节和没有 Docker 时的走法见 `docs/quickstart.md`。

配置目录统一按 **`HOME` → `USERPROFILE`** 回退顺序解析（`<home>/.yunqiagent/config.toml` / `worker.toml`）：Windows 上不设 `HOME` 时，主程序（`yunqiagent`）与 Worker（`yunqiagent-worker`）均会自动落到 `%USERPROFILE%\.yunqiagent\`，不再出现配置分叉；如需显式覆盖配置根目录，可自行设置 `HOME`。

> **3.0.0 诚实边界（GAP-09 / GAP-10 / GAP-12）**：
> - **Windows 为实验性支持**：Windows 发行包与 `scripts/quickstart.ps1` 目前仅经过 CI 编译与静态检查，尚未在真实 Windows 宿主机完成端到端冒烟；进程树回收（Job Object）在 Windows 侧目前仅覆盖 `yunqiagent-worker`，主程序 `bash` 工具、备份与 Hub 适配器仍只回收直接子进程。
> - **`yq-plugin` 为实验性独立库（未接入运行时）**：3.0.0 主二进制不自动加载 `plugins/`，插件运行时热插拔规划在 3.1；可选 `--features wasm` 需 `rustc >= 1.97`（与主工作区锁定的 `1.90.0` 隔离）。
> - **`yq-mcp`（MCP 客户端，GAP-12）不纳入 3.0.0 / 3.0.x**：3.0.0 不包含 MCP 客户端且不加载 `mcp_servers.toml`，正式归入 **3.1** 路线图与 `yq-plugin` 扩展运行时一并交付（详见仓库 `docs/mcp-roadmap.md`）。

Linux 包在 GitHub 的 `ubuntu-24.04` 上用 `x86_64-unknown-linux-gnu` 编译，需要 glibc 2.39 或更新（Ubuntu 24.04 这一代）。更旧的系统会无法启动。Windows 包用 MSVC。若提示缺少 `VCRUNTIME140.dll`，安装微软 Visual C++ 2015–2022 可再发行组件。

数据库和冒烟按 `docs/first-usable.md` 做。不要运行 `systemd/install-official.sh`。密钥只留在本机，不要把 `config.toml` 或 `.env` 打进压缩包。

## 桌面

本仓库没有单独的 Linux 图形桌面，这个包里也没有。`yunqiagent tui` 是终端里的全屏界面（ratatui），不是图形程序。

Windows 图形客户端不在本仓库，这个包不附带窗口程序。如果你已经有那套 Windows 桌面客户端，它通过 `yunqiagent desktop-stdio` 连接：标准输出是一行一条 JSON（NDJSON），日志在标准错误，可以走本机 stdio 或 SSH。没有那套客户端时，用上面的命令行即可。

[v0.2.18](https://github.com/abc123669/yunqiagent/releases/tag/v0.2.18) 的 AppImage 和 Windows exe 是另一条桌面源码（`archive/v0.2.18-desktop`），不能和本包的两个程序混用。
