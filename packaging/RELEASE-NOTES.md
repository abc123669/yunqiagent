这是 YunqiAgent 第一版可用的命令行与 Worker 二进制包（预发布）。

不是 2.0 正式版，也不会取代 [v0.2.18](https://github.com/abc123669/yunqiagent/releases/tag/v0.2.18) 的 Latest。DIST-04 的长时间 soak、跨物理机器和断电都没有验收。不要把本页当成验收。

## 资产

- Linux x86_64：`yunqiagent-*-linux-x86_64.tar.gz`
- Windows x86_64：`yunqiagent-*-windows-x86_64.zip`
- 旁边的 `SHA256SUMS` 是这两个压缩包的校验，不是包内文件的校验。包内另有一份 `SHA256SUMS`。

每个包里有 `yunqiagent`、`yunqiagent-worker`（Windows 为 `.exe`）、`LICENSE-MIT`、`LICENSE-APACHE`、`docs/first-usable.md`、中文 `PACK-README.md`。

## 桌面范围

- Linux：没有单独的图形桌面程序。`tui` 是终端全屏界面。
- Windows：本仓库不包含图形客户端。已经另有 Windows 桌面客户端时，用 `yunqiagent desktop-stdio`（标准输出为 NDJSON，日志在标准错误）。
- v0.2.18 的 AppImage / exe 是旧桌面线，不要和这两个二进制混用。

用法见包内 `PACK-README.md`。从源码编译、配置数据库和冒烟见 `docs/first-usable.md`。
