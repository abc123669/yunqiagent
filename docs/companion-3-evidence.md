# 同行 3.0 · 验证记录与下一阶段门槛

2026-12-13，Linux x86_64，Rust 1.90.0，PostgreSQL 17.12 + pgvector 0.8.0。基线是合并 #153 的 `ec4d72a`；本轮最终源码构建和下列针对性回归截至 `c83d035`。这是局部实测，不是生产验收或与其他产品的排名。测试只用了合成内容和独立数据库。

## 能复现的操作

在源码仓库根目录使用专用的、允许创建临时库的本机 PostgreSQL/pgvector 实例。设置 `PGHOST=127.0.0.1`、`PGUSER`、`PGPORT`，按本机需要另配口令。需要 Python 3、PostgreSQL 客户端命令和仓库工具链。以下命令按默认 Cargo 输出目录编写；使用 `CARGO_TARGET_DIR` 时相应更改二进制路径。

```bash
python3 -B scripts/check-source.py
cargo fmt --all -- --check
cargo check --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked -p yq-cli -p yq-worker
cargo test --locked -p yq-companion -p yq-tui --lib
cargo test --locked -p yq-cli --bin yunqiagent continuity::
cargo test --locked -p yq-llm --lib draft_boundary
python3 -B scripts/companion_smoke.py --binary target/debug/yunqiagent
python3 -B scripts/companion_pty.py --binary target/debug/yunqiagent
```

| 范围 | 本轮观察 |
| --- | --- |
| 工程 | 工作区 fmt、check、全目标 Clippy 拒绝警告通过；Linux 本地开发构建的 CLI 与 Worker 都报告 3.0.0 |
| 定向单测 | 同行内核 4、终端 8、CLI 时间线 12、模型请求边界 1，合计 25 项通过。未执行整个工作区全部测试 |
| 真实 CLI + 临时 PostgreSQL | 14 个场景全部通过。后台检查并发、错误审批和续聊走真实程序；对话部分的 HTTP 服务是本地记录器，验证送入模型的内容，不评判模型智能 |
| 终端 | Linux PTY 实际敲键通过。没有配置模型，默认不显示私人话题，F2 展开和收起，Ctrl+Q 退出 |
| 数据库专项 | 下列 4 项在各自新建的临时数据库中分别通过，无真实 QQ 接收者 |

数据库专项使用 `cargo test --locked -p yq-life --lib -- --ignored --exact TEST_NAME`，每次将 `YQ_TEST_DATABASE_URL` 指向不同的**空白、一次性**测试库。不要指向生产或共享数据。测试名称：

- `companion_tests::upgrade_028_preserves_claims_and_does_not_count_imports`：真实 SQLx 迁移 028 → 029 → 041 后再迁一次。旧抢占记录保留，不为旧完成状态虚造分渠道回执；导入 200 条二十年前的模拟片段，最近的实际互动数仍为 1。
- `companion_tests::group_traffic_cannot_turn_a_new_owner_into_an_old_friend`：500 条无本人归属的消息不增加互动计数。
- `tests::concurrent_flushes_deliver_each_reminder_once_against_real_db`。
- `tests::stale_claim_is_requeued_and_delivered_against_real_db`。后两项回归合并 #153 的抢占与过期恢复，不代表外部网络能提供恰好一次语义。

要复查某个问题，在 `companion_smoke.py` 后加 `--case` 和下表的名称，可以重复指定。

| 场景 | 检查什么 |
| --- | --- |
| `journey`、`changes` | 步骤依赖、旧版本提交、目标变化、撤销完成、目的重写、决定变更后隔离旧计划 |
| `attention`、`concurrency` | 回顾节奏、休息、过期反馈、多个检查者只留一张有效卡、并发编辑 |
| `handoff`、`controls`、`home` | 桌面桥与 REPL 接力、称呼区分、显式命令不调模型、过期或暂停不再接力 |
| `checkins`、`checkin_guards`、`checkin_concurrency` | 本机跨进程回访，原话编辑、删除、静音、改口和别名变更失效，竞争操作每个版本只有一次成功 |
| `notes`、`note_guards`、`note_concurrency` | 手记独立于聊天、关系、外发和转移包；改写和结清须指向当前原话，并发不留孤儿记录 |
| `receipt_recovery` | 真文件写入前失败可重试，截断 UTF-8 末行原样保留，游标不吞残片，新提醒只读一次，旧结果仍未知。另有短写及同步失败注入单测；仅 Linux，未模拟硬件掉电 |
| `receipt_lock` | Linux 另一个进程持有文件锁时，仍能读取已落盘的通知并退出；20 条未写入提醒在重试窗口前后分别投递 0、20 条，排队任务取消另有单测 |
| `returning`、`return_guards` | 本人给定起点与积压分开、LIFE 结果未知、旧计划和静音不泄露，读前读后八表一致，数据库默认只读可用，丢失视图不报零 |
| `return_scale` | 256 段合成旅程、2,048 步和 256 张跟进卡，静音后桌面与两种 CLI 时间窗口均显示 224 段，原卡片仍在；不预设机器耗时 |
| `tuning`、`almanac` | 不同日期与会话的表达偏好，重置及证据丢失；合成日期跨二十年，经历链接需确认，能解除或隐去 |
| `studio`、`tickets` | 材料范围、无工具、响应约束、预算变更、废案仍记账、抢票竞争、编辑及生成中撤回均不扩权 |
| `ticket_race` | 六轮四进程竞争同一份材料，含三轮本人准备与定期检查交错；核对请求数、单条用量、票据与草稿来源，收起后不会再自动准备；已到期不发请求，起草中到期只留用量不留正文 |
| `vault`、`restore` | 密文检查、错钥匙与篡改拒绝、第二个真实库恢复后保持改口顺序、步骤暂停、权限和任务不迁移 |
| `vault_quiet`、`vault_votes` | 静音别名不带走往事、偏好、关联旅程或被改口的旧决定；同日末次反馈删除或被改后换库不复活旧票。独立多日反馈保留，日期为合成 |
| `privacy` | 别名与旧记忆隔离、旧会话号不能带回静音内容或关联助手回复、缺列时允许新问题而不恢复旧上下文 |
| `quiet_recall` | 静音别名出现在其他话题原话、称呼和偏好中时，检查桌面与 REPL 回忆、普通聊天上下文、不抢待办冷却机会及人工历史可查 |
| `quiet_agenda`、`quiet_studio` | 静音字样出现在旅程目的、后续步骤、跟进依据或草稿标题，比较接力、今日、回来与模型输入。工作室跳过受影响的票，另一张仍可用；请求在途时静音只保留用量，不留正文 |

## 真实主模型：只做三次，不代替评测

在 `adb24e9` 的同一工作室协议上，用 `LongCat-2.5` 做三个**各一次**的请求。每个样本在新库从 `start → studio series → grant → tick → show → tick` 走真实 CLI。温度 0.4，最大输出 1,800，只有固定系统写作要求与预览所示的合成主题、用途。没有使用真实个人聊天、旧记忆或工具。脚本只连接明确指定的回环测试服务，不能用来连接任意外网地址。

```bash
python3 -B scripts/companion_probe.py --binary target/debug/yunqiagent \
  --port "$YQ_STUDIO_TEST_PORT" --model LongCat-2.5 \
  --case shadow --case hint --case invitation
```

这是可选的付费或本地模型检查。先独立准备兼容 `POST /v1/chat/completions` 的回环服务；如需验证，可用 `YQ_STUDIO_TEST_TICKET` 传给本地代理一次性短票，不要把供应商密钥交给这个脚本。脚本输出 JSON 行，包括实际采纳数、请求数、回报的用量、耗时和可人工检查的已接收正文。没有有效正文就报告失败，不试第二次。固定样本和协议可复跑，不承诺模型字句、延迟或用量固定。

| 样本 | HTTP | 输入 | 输出（其中推理） | 用时 | 人工核对 |
| --- | --- | ---: | ---: | ---: | --- |
| `shadow`：两张照片比较影子方向、长度，并提醒不要直视太阳 | 200 | 324 | 1664（1254） | 35.20 s | 同地点同物体、标时间和方向、列安全提醒。**仍缺拍摄角度、比例与方位基准**，在两张照片上直接比较长度并不严谨 |
| `hint`：直角边 6、8，给两层提示，不泄露斜边数值 | 200 | 327 | 1088（811） | 23.07 s | 分两层，从平方关系到开方和代回检查；未写出最终数值。第一层已经给出关系，启发性仍可调整 |
| `invitation`：80 字以内邀请，日期地点未定，询问周末 | 200 | 327 | 752（646） | 18.44 s | 正文 40 字，未编造时间或地点；“先不猜测”有照搬要求的痕迹 |

合计 3 个请求、输入 978、输出 3504（含推理 2711）、总计 4482 token，单次耗时相加 76.71 秒。3 份可供审阅，0 份结构拒收，0 个自动采纳步骤，3 次再次检查全部为 `idle`。这是三份样本，不是成功率承诺。推理用量来自服务回报的统计字段，不收集模型内部推理文本。

**保留反例。** 调整前的弱模型本地诊断中，Qwen3-0.6B 在影子样本让第 1 步依赖自己，并照抄“验收标准”，程序拒收、无步骤、没有自动重试。工作室改为默认要求一件具体作品加一个动作，审批绑定输出上限与写作要求，拒收的有效用量也记录。改后在该本地模型的直接测试用时 8.6 秒、报告 588 token，格式能过，但把中午的太阳位置写错了。结构、数据来源、可核验动作与事实真伪必须分开判断。它和上面的 LongCat 三个样本不是相同条件下的排行榜。

## 暂不声称通过的部分

1. 双物理机断网、断电、长达 2/6/24 小时驻留，以及真实 QQ 回执、离线窗口和部分投递。需要独立部署和可核对的收件端。
2. 不同提供方的语言理解、歧义改口、长期个人反馈的实际效果。合成时间戳不能证明陪伴了二十年，更不能证明意识。
3. 大库恢复、异常中断、密钥运维与迁移回滚；高并发、多用户权限模型、安全复核，以及 Windows / ARM 的完整构建测试。手帐是基于单主人信任边界的本地产品，不支持合并任意活库。
4. 正式分发需另做全仓回归、发行工作流与签名复核。这里不打版本标签、不替换稳定包，不触碰生产。
