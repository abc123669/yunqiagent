# YunqiAgent 第一版可用二进制包

这是命令行和 Worker，不是安装器，也不是 2.0 正式版。解压后两个程序放在同一目录，要一起用、一起换。不要拿这个包去切换生产。

工作区版本号是 `0.1.0`。这一包的标记是 `__PACK_TAG__`，用来和旧桌面安装包 `v0.2.18`、源码预发布 `v2.0.0-dev` 分开。DIST-04 的长时间 soak、跨机和断电都还没有验收。

发布页：<https://github.com/abc123669/yunqiagent/releases/tag/__PACK_TAG__>

上面的标签名和发布链接由打包脚本按 `--version` 或环境变量 `PACK_VERSION` 填入；缺省是 `v0.1.0-first-usable`。

## 里面有什么

- `yunqiagent`（Windows 上是 `yunqiagent.exe`）：主程序。迁移、配置、Hub、Master 都在这里。Master 是子命令 `master`，不是第三个文件。
- `yunqiagent-worker`：本机执行器。连上 Master 之后跑任务。必须和主程序来自同一次发布。
- `LICENSE-MIT`、`LICENSE-APACHE`：双许可。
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

Linux 包在 GitHub 的 `ubuntu-24.04` 上用 `x86_64-unknown-linux-gnu` 编译，需要 glibc 2.39 或更新（Ubuntu 24.04 这一代）。更旧的系统会无法启动。Windows 包用 MSVC。若提示缺少 `VCRUNTIME140.dll`，安装微软 Visual C++ 2015–2022 可再发行组件。

数据库和冒烟按 `docs/first-usable.md` 做。不要运行 `systemd/install-official.sh`。密钥只留在本机，不要把 `config.toml` 或 `.env` 打进压缩包。

## 桌面

本仓库没有单独的 Linux 图形桌面，这个包里也没有。`yunqiagent tui` 是终端里的全屏界面（ratatui），不是图形程序。

Windows 图形客户端不在本仓库，这个包不附带窗口程序。如果你已经有那套 Windows 桌面客户端，它通过 `yunqiagent desktop-stdio` 连接：标准输出是一行一条 JSON（NDJSON），日志在标准错误，可以走本机 stdio 或 SSH。没有那套客户端时，用上面的命令行即可。

[v0.2.18](https://github.com/abc123669/yunqiagent/releases/tag/v0.2.18) 的 AppImage 和 Windows exe 是另一条桌面源码（`archive/v0.2.18-desktop`），不能和本包的两个程序混用。
