# YunqiAgent 轻量化审查：结果与复验

**建议：个人新安装从 SQLite 开始；现有 PostgreSQL 用户不换库、不迁移未完成任务。** 两个入口共用模型传输。个人版能记住明确保存的事实、延续会话、定时回顾并从反馈调整下一次选择；它不是另一个含分布式执行的全功能版本。完整服务版保留 QQ、Hub、Master/Worker 和授权验证。运行与备份命令见[个人版手册](personal-mode.md)。

**基线**：main [1db5621](https://github.com/abc123669/yunqiagent/commit/1db5621689bdc1f7ab516f6a65c1c41364a2ece7)。**实测的最终运行时代码**：[d949119](https://github.com/abc123669/yunqiagent/commit/d9491196dbc7aea7c1473ab75375c074d7c2306e)，Git tree `953ff765b16272c2d0a08851c07925bdabc1456b`；后续只改验收、CI、部署辅助及说明。本报告不是 RC4.2、Apex 或 Autopilot 的合并声明，原主分支和生产数据没有改动。

## 为什么分开，而非把 PostgreSQL 换成一个连接串？

原 main 有 19 个工作区包，锁文件共 465 个条目；两者都不是实际默认编译量。普通 CLI 编入 17 个内部包。逐份核对 manifest、迁移、命令路由和高风险写入路径后，把个人模式缩到 **yq-local、yq-llm、yq-redact**。这使单人陪伴不再依赖已启动的数据库服务、Docker 或 Worker。

| 子系统 | 本轮处理和验证边界 |
|---|---|
| 存储、检索与使用统计（db、memory、usage） | 旧库仍有 pgvector/HNSW、分区、JSONB、行锁与迁移账本，不适合透明地换驱动。个人库用自带 SQLite 与中文二字词索引，明确保存/遗忘、重开、档案隔离、WAL 在线备份有实际验证；不认领异库或未知文件。 |
| 模型与陪伴（actor、core、llm、redact、life、local） | 拆掉基础模型传输对完整 Agent 装配层的硬依赖；两个入口不重复写 SSE 客户端。个人入口默认不取远程资料、无任意系统操作。完整版修复实际经验路由、阅读证据、错误回执和退避。 |
| 执行（distributed、master、worker、hub、heartbeat） | 保留完整服务；修复已批准任务无法被领取的问题，实际走到 Master 验证并读回终态。硬断网、物理 Worker 和无人值守长期驻留不由本地替身代证。 |
| 交互及扩展（cli、tui、onebot、qq、qqofficial、plugin） | 保留原完整 CLI 组装和注册，不把这些库塞进个人安装。递归检查旧入口 95 个命令路径在完整版仍全部存在，个人版单独 19 个路径。命令存在不等于线上 QQ 等全部实测。WASM 原本就是 opt-in，不把其成本归到普通构建上。 |

## 真实断点与修复

- **获批但永远领不到。** 在原版真实 CLI 和新建 PG 数据库，批准 1、入队 1、带 workspace ID 0、满足 Master 工作区谓词 0。两个认知委托入口现在解析已登记的唯一工作区 ID 和相对目录；审批前重查权限、证据、到期时间，旧 NULL 行不自动重放。测试从真实 CLI 批准到 `lease_next`、fenced start、终态回执：有独立文件证据才成功，退出码 0 但验收项缺失则失败，未授权任何验收标准则 `needs_review`。只有显式绑定的目标收到该回执，不能据此完成发起目标。
- **叫做“经验”，实际没改变下一次行动。** 旧版把 `authorized_fact_match` 当固定策略；主要排序函数在评测使用。现在记录实际走的是直接观察还是先检索本档案再观察。生产路径使用候选排序；可复用、重复独立成功的同范围直接路由能省去一次可选记忆读取，不跳过核验。隔离重连后，证据范围不符、过期、撤销或仅旧版无出处记录均不可作为可信捷径。读取候选本身不赚正反馈。这是两条已知路由的经验，不是任意技能学习。
- **Life 连败锁死 / 读了等于没读。** 三次失败曾导致以后每次都跳过，部分失败还显示 completed。现在失败有明确回执，持久冷却到期可恢复。抓取内容不再只留下标题和 URL；有来源的短摘录能在下一次真实规划请求中用到；摘录只能充当资料，不能授予外发或委派权限。另修 UTC+8、夏令时切日的活动归属。
- **个人模式有一个真正能持续工作的循环。** 所有者启用后，独立 `life reflection run` 读取同档案的材料，在一笔短事务写出带可追踪来源 ID 的重叠主题或重复笔记观察。没有新材料可以不发，不追补关机期间的多轮陈旧回顾。反馈对照让完全相同的固定材料选择不同回顾策略。只有显式 `chat --reflection` 才把该观察给模型；撤回后中途旧结果也不能写回。
- **验收不能拿生产数据凑数。** 旧阶段脚本硬编码开发机路径和代理，可能向运行库写样本，失败后仍打印验收完成。现在个人测试不接真实模型，完整测试自建隔离 PG；失败立即退出。迁移与 doctor 复用完整谱系预检。并发迁移用数据库原迁移锁包住预检与执行；脏记录、不同校验和、缺口、未知版本和已有对象却无账本均拒绝，原数据及账本不动。

## 资源：同一台 Linux x86_64 云机实测

Rust/Cargo 1.90.0、3 个编译任务、相同预下载的 registry、空 target、原生 dev 配置、只编指定 CLI。各跑一次，不含下载、测试、容器镜像或其他平台产物。target 按 inode 去重，以下大小用十进制 MB。用户历史反馈约 70 GB/5 小时，**不是此次对照的分母**，这次没有重现该构建配置。

| 构建 | 时间 | target | 可执行文件 | normal/build 包数 |
|---|---:|---:|---:|---:|
| 原 main 完整 CLI | 226.435 s | 2468.81 MB | 287.25 MB | 264 |
| 完整 CLI，中间配置样本 | 186.709 s | 850.21 MB | 65.05 MB | 264 |
| 个人 CLI，冻结源码 | 77.054 s | 391.45 MB | 18.71 MB | 154 |

只减调试产物即可显著缩小完整 CLI 的 target。保留 diagnostics profile 供断点调试，release 配置不变。再按需编译个人版，**target 比原完整 CLI 减少 84.1%，二进制减少 93.5%，单次冷构建缩短 66.0%**。不把功能较少的个人版称为同功能加速；完整 CLI 的中间样本也不是最终发布快照。

空闲 REPL 均实际启动并读到提示符，不调用模型。旧完整 REPL **加上其独占 PostgreSQL 全进程** PSS 中位 67,330 KiB，新 SQLite 个人 REPL 11,116 KiB（−83.5%）；RSS 加和 119,492 / 11,872 KiB。PSS 减少共享页面重复计数。这是 5 个空闲采样，不是满载内存，也不是“单个数据库引擎的开销”。

两个档案共 **2,002 次真实 CLI 写记忆**，相同二字中文名“岚桥”对应相互矛盾的合成标记。2 次命中只将本档案标记放到模型请求，2 次无匹配均不带标记；跨档案泄漏标记 0。四个独立进程从启动到 loopback 回复为 115–118 ms，数据库干净关闭后 864,256 B。这里验证的是模型实际收到了什么，不是模型的一般回答准确率。

## 验收结果及复现

- 完整工作区：**1,483 passed / 0 failed / 49 ignored**。其中 47 条需显式开启的测试另在 37 组隔离 PG/pgvector 中执行（10 + 28 + 9 passed），覆盖短驻留、冷却恢复、前台抢占、压缩、预算、验收回流、跨档案向量索引及发布者/订阅者边界。另外两条需要真实 OpenCode 服务，或会扫描并启动可用的外部 Agent，本次未执行。没有把跳过算通过。
- 独立个人图 3 条单测 + 7 条 CLI 集成通过；无 core 装配的传输层 107 条、共享文本与脱敏 19 条通过。这些是不同特性图复验，**不可与 1,483 相加作为独立测试数**。两个 SQLite 在线备份测试通过，workspace 全 targets 和独立个人版 strict Clippy 均通过。
- PostgreSQL 17.12 + pgvector 0.8，全新隔离库、loopback 网络、固定无害执行器；未使用用户的工作节点或付费模型。12 秒驻留配置通过不是 24 小时驻留。真实 Windows/ARM、QQ/飞书、外部 LongCat、正式集群和硬断网/断电不在这批验证内。

```sh
bash verify_phase1.sh personal
# 需要本地 postgres/initdb/createdb/psql + pgvector；会建独立数据库，不选用现有 DATABASE_URL
PG_BINDIR=/path/to/postgresql/bin bash verify_phase1.sh full
# 双档案、跨进程的观察；仅访问临时库及 loopback 合成模型
python3 scripts/measure-personal-recall.py target/debug/yunqiagent-local
# 先 cargo fetch --locked，指定本机全新专用目录
python3 scripts/measure-build.py --target-dir /tmp/yq-measure-new --package yq-local --bin yunqiagent-local --jobs 3
```

[结构化原始测量、计数和归档 SHA-256](benchmarks/slim-linux-x86_64.json)。回滚使用原 main 提交与同谱系原库备份。SQLite 不会自动接管旧 PG 数据和未确认任务。
