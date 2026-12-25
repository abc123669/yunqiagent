# 用相同材料复测小云

## 直接重放

Windows 复测包中有三个仅用于本地回环的程序。它们从指定提交的 Git 归档独立构建。唯一源码替换是 `cmd_serve_feishu` 中的飞书客户端构造器，强制连接指定的 127.0.0.1 端口。测试脚本使用一次性标识、合成文本、私有目录和新库。不需要真实飞书密钥，也不要在这里填真实聊天、真实收件人或生产库。

先解压，使用 Python 3.10 以上。需要 PostgreSQL 17、pgvector 及 psycopg 3，独立复测可用 `python -m pip install "psycopg[binary]"` 安装后者。使用真模型的项目还需 Ollama 和已存在的本地标签。没有自动下载，也不需要注册云端服务。默认标签为 `rafw007/qwen35-claude-coder:4b`。本机另一个兼容标签为 `qwen3-8b-fast:latest`。启动前用环境变量 `LAB_MODEL` 与 `LAB_SECOND_MODEL` 可替换。换模型后结果需单列。复测前请避免多个副本同时抢占同一张显卡。

双击 **Start-Blind-Test.cmd** 可生成新的盲评和独立答案。默认输出到 `%LOCALAPPDATA%\YunqiAgent-Homecoming-II\tests` 下的新目录。每次新建一套 PostgreSQL，结束后仅清理当次临时数据。脚本先验证测试二进制与版本标记。没有自动验收人类评分的步骤。

也可以在复测包根目录逐项运行。把下列命令末尾的 `memory` 换成表中的项目。输出目录由脚本打印。若提示 PostgreSQL 路径，先将 `YQ_TRIAL_PG_BIN` 设为装有 pgvector 的 PostgreSQL bin 目录。

```powershell
python -X utf8 -B -u .\scripts\rc2_retest.py memory
```

| 项目 | 会发生什么 |
|---|---|
| `blind` | 20 对相同开场、相对发送间隔和历史。每组独立随机分配左右，浏览器本地评分。第 18 组的第一轮双方均注入相同的 422，检查失败说明 |
| `memory` | 20 正例、10 负例。读取封版后独立的 `rc2_transfer.json`。检查原始输出、出站、guard、检索和历史，人工检查矛盾。重复做过的题不再称为新留出 |
| `memory-replay` | 用 `rc2_acceptance.json` 检查修复前出现的错误。与新题单列 |
| `persona` | 降低自动压缩门槛，先用共同记录比较模型，再复用原会话切换模型。时间为回放。要有两个本机模型 |
| `story` | 单独测一次完整主动闭环和不同撤销结局。请在本地 07:00–22:00 运行，跨出该窗口可能被正确拦下。正向用本机模型，控制分支使用脚本回答 |
| `confirm` | 确认请求、过期、版本变化、重启、改口和工具完成后的故障。脚本模型 |
| `edges` | 实际 SQL 上锁等待时送入改口、分片退出、重复回调、两目标提醒、回执丢失。脚本模型，包含一次真实的分钟级等待 |
| `privacy` | 原话、派生、别名、摘要、同轮无关项和撤销。脚本模型，真实 PostgreSQL |
| `limits` | 两个合成用户、每日上限和两条正常提醒。保留无关联改写漏删的反例。请在本地 07:00–22:00 运行 |
| `legacy` | 同条件复现 RC1、Gemini、RC2 的路由差异。三个独立数据库。脚本模型 |
| `perf` | 两版各 100 条，另计预热和沉默。使用同一个本地推理端，运行期间尽量停掉其他大负载 |
| `all` | 顺序运行以上项目。结果分文件，任何一项失败保留已产生的文件 |

试用包里单独打开本地聊天只用 Python 标准库。复测包使用的数据库驱动是为读写合成初始记录和检查底层状态准备的。

## 从源码验证

在包含完整对象的独立 Git 仓库中，从根目录执行。样例均在 Windows GNU Rust 1.99.1 运行。使用独立 HOME、TEMP、TMP 和 CARGO_TARGET_DIR。Git 的 usr/bin 可追加到 PATH。源代码保留所有历史 SQL 的字节序列，请勿编辑老迁移。

```powershell
$env:RUSTUP_TOOLCHAIN = 'stable-x86_64-pc-windows-gnu'
$env:CARGO_PROFILE_DEV_DEBUG = '0'
$env:CARGO_BUILD_JOBS = '2'
$env:CARGO_INCREMENTAL = '0'
$env:RUST_TEST_THREADS = '2'
cargo fmt --all -- --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --locked --workspace
$env:CARGO_PROFILE_RELEASE_LTO = 'false'
$env:CARGO_PROFILE_RELEASE_CODEGEN_UNITS = '16'
cargo build --release --locked -p yq-cli
```

`scripts/rc2_lab_build.py <commit> <new-directory>` 可从 Git 对象重建本地测量版。三个程序的版本见复测包 `binaries.json`。构建 RC1 用 `712a0ac`，Gemini 用 `2bfb380`，RC2 用 `a747dbb`。源码 ZIP 没有 Git 对象，优先使用已提供的三个测试程序或 Git bundle。

## 独立真库与驻留

以下入口面向研发者。只在一次性安装、没有私人数据的本地 PostgreSQL 集群中运行。测试包含建库、清表和删库。准备 `PGHOST=127.0.0.1`、独立 `PGPORT`、`PGUSER`、`PGPASSWORD`、`PGDATABASE=postgres`、`PGCLIENTENCODING=UTF8`、`YQ_TEST_DATABASE_URL` 和 `HC_DISPOSABLE=yes`，其中 URL 指向这个临时集群。所有密码只通过安全的环境或凭据存储传入。为已有的 stage3 测试在此集群创建同临时口令且可建库的 yq_test 角色。

- `python scripts/homecoming_pg.py 新结果目录` 使用 Cargo 已构建的全工作区测试，筛选明确标为需要真库的忽略项，每例新建独立库。可追加测试名正则。
- `python scripts/rc2_restore.py 旧主程序 新主程序 新输出.json` 执行全新安装、034 带数据双跑升级、逐表摘要、036 备份恢复、恢复代际检查与 034 回滚。需要两版主程序，不使用 Gemini 的 031。
- `python scripts/rc2_jitter.py 旧主程序 新主程序 新目录` 运行八组 API 回环，分解进入模拟模型、真实等待和返回阶段。这里用指定延迟的回显，不能估计真实推理速度。Windows 还可用 `python scripts/rc2_timer_probe.py 旧主程序 新目录` 固定 RC1，只交换等待实现。
- `python scripts/rc2_soak.py 程序 新目录 --revision 完整提交号 --mode 模式 --cores 2,4` 需要 psutil，程序和 PostgreSQL 分别受测试进程继承的两逻辑核亲和性约束。改成机器允许的逻辑核编号。idle 用回环测试程序及同目录 LAB_REVISION，fault 和 residence 用正式程序。默认分别为 7200、7200、86400 秒。测试各自初始化全新的本机集群。应错峰启动，必要时把 TEMP 和 TMP 移到低负载磁盘。只读 `status.json`、`samples.csv` 和 `exit.txt`。测试目录内新建名为 STOP 的文件可中止该项，不能计为完成。
- `python scripts/rc2_verify_observation.py 结果目录 程序` 重算时长、二进制摘要、采样缺口、RSS、CPU、首末小时同负载和故障回合。完成且指标通过返回 0，观察中返回 2，不完整或失败返回 1。正在运行的采样文件是实时依据，ZIP 里的快照不会自动增长。

本轮未访问手机收件端。回环结果里 `client_visible` 为 null。模型推理在本机进行，资源统计只加应用和同库 PostgreSQL 进程的工作集，未把推理端当作应用的一部分。现场设备和真人试用需要另行记录。
