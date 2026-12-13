# YunqiAgent 3.0 · 同行验证包

本包标识 `__PACK_TAG__`，不是生产发布或安装器。CLI 与 Worker 需来自同一次构建，编译目标和构建模式见 `BUILD.txt`。`profile=dev` 是本机调试包，仅供内部检查，不要对外分发。长时驻留和跨物理机故障仍待验收。

在本机隔离 PostgreSQL + pgvector 上设置 `DATABASE_URL` 后运行 `./yunqiagent migrate`，再运行 `./yunqiagent companion desk`。按 F2 打开手帐。此入口不依赖模型和外部 Worker；聊天配置另见下方。请先阅读 [同行手册](docs/companion-3.md) 和 [验证记录](docs/companion-3-evidence.md)。

## 里面有什么

- `yunqiagent`（Windows 上是 `yunqiagent.exe`）：主程序。迁移、配置、Hub、Master 都在这里。Master 是子命令 `master`，不是第三个文件。
- `yunqiagent-worker`：本机执行器。连上 Master 之后跑任务。必须和主程序来自同一次发布。
- `LICENSE-MIT`、`LICENSE-APACHE`：双许可。
- `docs/companion-*.md`：同行手册、时间线和验证记录；其中的测试脚本在对应版本源码中。
- `docs/quickstart.md`：**最快上手**——三条命令开始对话。想马上聊，读这一页。
- `scripts/quickstart.sh`（Linux）、`scripts/quickstart.ps1`（Windows）：一条命令起库、迁移、进 REPL。
- `docs/first-usable.md`：迁移、Hub、Worker、Master 与冒烟的完整口径。
- `BUILD.txt`：版本、编译目标和提交号。

## 怎么跑

Linux 在解压目录：

```bash
chmod +x yunqiagent yunqiagent-worker
./yunqiagent --help
./yunqiagent-worker --help
```

Windows 在该目录打开 PowerShell：

```powershell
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

配置在家目录的 `.yunqiagent/config.toml`。Windows 上请先设置 `HOME`，指向你要放配置的用户目录。没有 `HOME` 时，主程序会把配置写到当前目录的 `.yunqiagent`，Worker 还会看 `USERPROFILE`，两边可能不是同一个地方。

若 Linux 包在 GitHub 的 `ubuntu-24.04` 上用 `x86_64-unknown-linux-gnu` 编译，按该环境准备 glibc 2.39 或更新（Ubuntu 24.04 这一代）。更旧的系统会无法启动。Windows 包用 MSVC。若提示缺少 `VCRUNTIME140.dll`，安装微软 Visual C++ 2015–2022 可再发行组件。

数据库和冒烟按 `docs/first-usable.md` 做。不要运行 `systemd/install-official.sh`。密钥只留在本机，不要把 `config.toml` 或 `.env` 打进压缩包。

## 桌面

本仓库没有单独的 Linux 图形桌面，这个包里也没有。`yunqiagent tui` 是终端里的全屏界面（ratatui），不是图形程序。

Windows 图形客户端不在本仓库，这个包不附带窗口程序。如果你已经有那套 Windows 桌面客户端，它通过 `yunqiagent desktop-stdio` 连接：标准输出是一行一条 JSON（NDJSON），日志在标准错误，可以走本机 stdio 或 SSH。没有那套客户端时，用上面的命令行即可。

[v0.2.18](https://github.com/abc123669/yunqiagent/releases/tag/v0.2.18) 的 AppImage 和 Windows exe 是另一条桌面源码（`archive/v0.2.18-desktop`），不能和本包的两个程序混用。
