# Engineering quality · 2027-01-01

本轮以 `quality/executable-contracts-20270101` 的 d10063f 为基线，保留上一轮 SQLite 与 PostgreSQL 的运行入口、原数据谱系和可回滚 Git 历史。它不是重新实现另一个 Agent。

## 修复的实际故障

- 手动 Life wake 与定时运行原先存在绕过同一持久 claim 的路径。两独立连接并发、实际 loopback 请求及重开复验验证了单次动作。探索重定向边界不再只是说明文字。504/timeout 不再渲染成“门锁着/越权”。
- Master 的 terminal receipt、lease renewal 绑定当前 attempt、Worker 和 epoch；取消与失败的优先级、依赖入队与父任务终态由事务保护。Worker 验收只接受同一真实 attempt worktree；SQLite 个人任务与完整服务仍分权限。
- steer 不再自动重投不确定命令。旧 Worker 的队列接收和新 Worker 的实际 stdin 写入不可混称；写入也不代表任务完成。超时按未派发或可能已执行区分，后者禁止自动重试。真实数据库测试另外暴露可空 provider ID 被解码成非空 String、导致成功回执事务回滚的旧缺陷，已经修复。
- 隔离 Hub CLI 的异步失败和取消曾竞争出非法 failed→cancelled；取消未领取任务现在与执行领取使用同一行锁，已经领取的任务不能被 CLI 当成“未开始”取消，原终态不覆写。
- SQLite 拒绝孤立 WAL/SHM/journal 配错新主库；在线备份有时限、原子发布且不覆盖任何原文件。v1/v2 迁移用原已发布 DDL fixture，不再用当前 schema 自证历史兼容。SSE 完整行直接解码，不逐行移动 Vec 剩余数据。
- 旧迁移文件除了同树 checksum 清单，还有 CI 从可信父提交比较 Git 原始内容；隔离 PG runner 随机独立库、严格筛选测试名并检查实际通过次数，拒绝模型凭据和外部 Agent PATH。

## 机器验收

- 27 项 module-wide Clippy 豁免降为 0。必要的参数数量豁免只留在具体接口和原因上；常量守卫变成编译时检查。
- 按职责和测试模块分离：CLI main 8,177→4,490 行、LLM client 3,981→857 行、Life lib 2,689→1,138 行；现有大型安全解析模块拆出原测试，但不为行数盲切生产解析逻辑。结构测试禁止整模块豁免并限制大文件增长。仍存在较大的 shell_guard、CLI、Hub/Worker 实现，应随相应行为变化继续分解，而非为通过数字改变安全边界。
- `bash scripts/quality.sh` 是实际入口，执行 workspace 与独立个人 strict Clippy、fmt、rustdoc -D warnings、脚本/迁移/依赖边界、CLI 语法树与真实性能 fixture。模型流式交互和 DB 使用隔离 loopback/合成数据。
- 独立 LLVM instrumentation：个人 crate 1,347/1,462 行（92.13%，包含该 crate 的编译测试代码）；本次个人编译图中的项目源码 2,155/3,574 行（60.30%）。CI 钉当地 crate ≥90% 行覆盖，不把其数值冒充全 workspace。全 workspace instrumentation 作为手动 CI 作业，非每次重复巨大编译。
- 两个源码 mutant（去掉人工批准、去掉遗忘期间 generation fence）均由真实 CLI 的预期断言杀死；原版与恢复版都跑同一测试。无编译失败/超时计入 killed。不是整个项目的变异得分。

## 编译与运行边界

Linux x86_64 新云机、Rust/Cargo 1.90.0、3 jobs、空 target/缓存 registry、不下载依赖期间的 dev 构建。新脚本显式传 host target、从 Cargo 实际 artifact 记录 SHA-256，故以下不能与上一台 VM 的冷构建直接当成同一次对照。

- 个人版 80.846 s；target 392,230,494 B；可执行文件 18,867,224 B；154 个 normal/build 包，内部只 local/llm/redact。
- 个人 REPL 真正到达输入提示符后取 5 次样本：中位 PSS 11,454 KiB / RSS 12,224 KiB，无模型调用。不是满载峰值。
- 同一实际 CLI 2,002 条双档案合成备忘，2/2 两字短词命中、2/2 未匹配控制、串档 0；数据库干净关闭 880,640 B。真实接收的模型请求经 loopback 核对，不把模拟回复当作真实 LongCat 的理解能力。资源硬门禁约束 Linux 独立 binary ≤25 MiB、正常构建图 ≤154 包、66 条固定记忆 fixture ≤384 KiB；不以易受机器噪声影响的 wall-clock 充当门禁。

Linux 的原生完整 `scripts/quality.sh` 实际通过，独立 personal 15 项、完整工作区 1,499 passed / 0 failed / 50 ignored；50 个原默认跳过用例中的 49 项另在一次性 PostgreSQL 17.12 + pgvector 0.8 真库逐条通过，剩余 Linux OpenCode 实例用例不运行。Windows 的另一个真实桌面 launcher 用例也不纳入本机验收。。完整可选 `--features sqlite` CLI 与 standalone 实际通过同一新库的写、读、档案隔离和遗忘。CLI 表面合同分别 95 条旧服务命令路径和 26 条个人路径。迁移历史门禁确认原 main 的 30 个迁移与质量基线的 31 个迁移内容不变。

[结构化测量数据与冻结源码](benchmarks/quality-20270101-linux-x86_64.json)。这些测量仅针对记录的提交和试验条件，不代替产品的多端长时间驻留、正式模型回复质量、真实外部 Agent、正式服务或断电实测。Windows/macOS 的个人原生 CI 已接入标准流程，实际结果以对应 GitHub Actions job 为准；本机 Linux 测试不能替代它们。

合并前第一轮全量 Linux 验证源码： [dcef0ab](https://github.com/abc123669/yunqiagent/commit/dcef0ab9870a384cf2763bd2e1a05adfee621782)；当时随源码继承全部真实通过记录。PG 测试中发现的 nullable provider 解码、旧 steer 措辞断言及 Hub 取消竞态均已修复，最终 49/49，未将早期失败轮算作通过。

## 原生 CI 的真实可移植性修正

[PR #219](https://github.com/abc123669/yunqiagent/pull/219) 第一轮已完成 Windows 原生个人版、LLVM coverage、mutation 与 Linux 全量质量/WASM，但 MacOS 真测试暴露系统临时目录的父路径别名被 SQLite NOFOLLOW 拒绝，Ubuntu 真库 runner 则缺少实际 PostgreSQL 客户端。Linux 上用真实父目录 symlink 复现旧错误后，Unix 只规范父路径、仍拒绝最终数据库 symlink、悬挂链接、无效尾部分隔符及孤儿日志；创建后重新核对父目录身份。Windows 路径保持原有逻辑。新增原生 CLI 回归，Linux 独立个人版最新 16/16、strict Clippy 均通过。CI 安装实际 PostgreSQL client；客户端选择保持命令的 argv0，新增符号链接 wrapper 回归（脚本契约 12 条）。最终各原生平台及实际 CI 结果以 PR 对当前 head 的检查为准。

第二轮 PR 已实际通过 macOS 与 PostgreSQL CI、完整质量/WASM、LLVM 和 mutation；Windows 的 loopback 测试发现一个仅发生在测试服务器的非阻塞 socket 竞态：Winsock 接受的连接继承 listener 非阻塞模式，普通 Unix 不应被假定是其通用语义。现在所有该类 fixture 明确切回阻塞流并保留读写时限；未改变生产模型传输。最新 Linux 独立个人和无 core 的传输层测试均通过。

父目录规范化后再次使用独立实际 CLI 测得 2,002 备忘同档案命中 2/2、无匹配控制 2/2、串档 0、数据库 880,640 B；空闲 PSS 11,434 KiB，RSS 12,172 KiB，开发版二进制 18,886,920 B。不重复冷构建，不把之前的时间当成这次重测。
