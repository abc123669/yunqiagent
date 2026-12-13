# 同行 · YunqiAgent 3.0

> **这是 3.0.0 源码的使用说明，不是生产发行公告。** 在独立 PostgreSQL + pgvector 副本试用。保留原库快照、旧二进制和恢复演练记录；不要把线上库当测试库。旧发布包里没有以下入口。

一个能陪伴很久的伙伴，至少该记得你说过什么、哪一句已改口、什么时候该停下来问你。在这个版本里，三件事分别有明确的凭据：原话、旅程状态、一次性的工作许可。它们不由模型互相推断。

## 从一件小事开始

用仓库固定工具链构建，按 [快速开始](quickstart.md) 配好专用测试库的 `DATABASE_URL`。数据库角色需能建表、创建或使用 vector 扩展。已拿到这一版本二进制时，直接从 `migrate` 开始。

```bash
cargo build --locked -p yq-cli -p yq-worker
export PATH="$PWD/target/debug:$PATH"
yunqiagent --version
yunqiagent migrate
yunqiagent companion desk
```

**不需要模型或 Worker**。在交互终端按 F2 展开私人手帐，左右键切页，再按 F2 收起，Ctrl+Q 退出。普通输入不会被发送给模型。若没有交互终端，运行 `yunqiagent companion home`。几个端共用**一个受保护的单主人数据库**，不是把几台机器独立的库自动合并。

在手帐输入下列单行命令。这里假设刚创建的旅程和步骤均从 1 编号；非空库请用实际返回的编号。

```text
/同行 开始 海岸手记｜为第一次看潮汐的孩子做一页图解
/同行 下一步 1 选两张有同一参照物的照片
/同行 下一步 1 写一段给初学者的文字
/同行 接力 1
/我们
```

关闭终端，换一个进程：

```bash
yunqiagent companion pickup
yunqiagent companion finish 1
yunqiagent companion pickup
yunqiagent companion pulse
yunqiagent companion inbox
yunqiagent companion --json show 1
```

第二次接力给出**此刻**的下一步，不是第一台设备离开时的旧截屏。接力默认有效 48 小时（`handoff 1 --hours 8` 可指定 1–168 小时），`clear` 撤销。手帐用 `/接着`。在已配置模型的普通聊天中，明确提到旅程或说“接着上次”也能取回现况。没有可用接力时，不靠模糊代词猜测。

## 记得你，也容许你改变

普通聊天仍走你配置的模型。下面每一句是一轮真实用户输入的**示例**，不是写进系统提示的设定：

```text
以后叫我南风。
我以后叫你星河。
以后聊到数学时，先给提示。
关于海岸手记，我决定用黑白照片。
关于海岸手记，改成彩色照片。
```

- `/我们` 看称呼、旅程和待审草稿，`/习惯` 查沟通偏好依据，`/回忆 海岸手记` 查现行决定，`/回忆 海岸手记最初怎么定的` 才回看历史。也可终端运行 `yunqiagent continuity history 海岸手记 --at 2030-01-02T00:00:00Z`，把时间换成想核对的时刻。原文删除或被改，不能证明的当前值不会自动回落到旧值。更多见 [相伴时间线](companion-continuity.md)。
- 明确偏好和一次性纠正分开处理。短期纠正需要不同会话、不同 UTC 日期反复支持，半衰期 30 天，最长回看 120 天。只改变深浅、先听还是建议、教学、反馈、追问等表达方式；不能学出付款、工具、发信许可。这里没有在线修改模型权重。
- 变更重要决定、关闭承诺、修改旅程目的时，旧步骤可能与现状冲突。`companion show 1` 可核对记录，`companion revise 2 --confirm` 表示你看过后仍认可第 2 步；`--title` 和 `--due` 可一起修订。`add 1 "提交自检表" --after 2` 可建同一旅程内的依赖。`reopen` 能纠正误完成，`complete` 只让本人在待办清空后收官。`start ... --goal UUID` 只读跟踪已有工程目标，不能替它背书。
- `/年轮 2026` 看本人讲过的经历。`pulse` 每次处理至多四条待整理经历，尝试在相隔至少一天的不同会话找罕见共同线索；`/年轮 联系` 只是提议。本人 `/年轮 关联 1` 后，回顾往事时才能沿这条联系多看一步。`/年轮 分开 1` 解除；`/年轮 隐去 3` 或 `/年轮 恢复 3` 控制一条经历。年份是记录时间 UTC，不是模型猜测的发生年份。

## 有理由才出现

```bash
yunqiagent companion watch --seconds 60
```

它在前台持续进行**本地**复查，Ctrl+C 停止。仅在依据变化或期限、旅程状态值得重新关注时生成跟进卡，不发外部消息，不要求每轮都找你说话。不要把轮询周期等同于提醒频率。

| 想做的事 | 命令（示例编号） |
| --- | --- |
| 读卡片、核对依据 | `companion inbox`、`companion why 1` |
| 以后可以更常提及 | `companion useful 1` |
| 这次没有帮助，同依据不要再提 | `companion dismiss 1` |
| 先休息两天，届时重新看现况 | `companion later 1 48` |
| 暂停或恢复旅程 | `companion pause 1`、`companion resume 1` |

表内命令均在 `yunqiagent` 后使用。反馈仅改变本旅程节奏，以默认 72 小时为例，第一次有用可缩到 36 小时，第一次少提则延至 144 小时。并发观察者通过数据库锁协调；过时卡片不能继续作为操作凭据。`companion --if-version V` 可保护支持版本检查的旅程编辑。独立的 LIFE 定时提醒有自己的目标渠道和回执，不因一条记忆里的“提醒我”自动创建或取消。外部结果不确定时也不伪造送达。

### 一句话也能单独约回访

不值得专门建一段旅程的小事，可以选一条仍有效的原话，过段时间回来核对。比如在本机普通聊天说“关于潮汐手记，我还要核对蓝色票根。”，再打开离线手帐：

```text
/回访 候选
/回访 约 12 2小时后
/回访 全部
/我们
/回访
/回访 稍后 3 +1d
/回访 收起 4
```

把 12 换成候选列表里的**原话号**。预约返回单独的**回访号**，示例为 3；延期后必须用新号，不能拿旧页面继续操作。时间也可用带时区的 RFC3339，最多 365 天。查看不会自动收起；收起不等于原事项完成。终端可运行 `yunqiagent companion checkin candidates`、`checkin plan 12 2h`、`checkin list --all`、`checkin later 3 +1d`、`checkin dismiss 4`，后四个同样放在 `yunqiagent companion` 后，支持 `--json`。

- 不用启动 `watch`。到期后，本机 `/我们` 只显示条数，`/回访` 再看原话、时间与入口。退出后重新打开仍可见。**不会弹窗、外发或替你执行，不新增或修改 LIFE 提醒。** 普通聊天不再主动提示已单独预约的同一条原话；主动问待办仍可核对。
- 仅限本机 REPL、桌面、TUI 的本人未结原话。不接受远程来源、导入记录或已有旅程。候选按最近原话列 32 条，预约列表按到期先后列 32 条。每条原话只能约一次；收起后若确有新计划，重新讲清楚。
- 后来改口、取消、完成、依据被删改、别名失去依据或静音，旧回访不再显示。取消静音不会重启之前的预约。回访记录只存编号、时间、状态，不复制原始发言，不随手帐密文转移。需要迁移 042，升级前请备份，所有写入端使用同一套新版本。

## 委托一件作品，而非交出所有权限

配置 OpenAI 兼容的**主模型**后才需要这一步。模型名称用供应商实际支持的标识；密钥只放在本地受保护的配置或环境中。先看预览，再人工核对目的地、模型、用途、下一步、期限、只读目标状态及上限。**不要自动把预览回填为批准。** 以下大写代号都需替换为这次由程序返回的实际值。

```bash
yunqiagent companion studio preview 1
yunqiagent companion studio prepare 1 --confirm CODE
yunqiagent companion studio show DRAFT
yunqiagent companion studio adopt DRAFT --review REVIEW
```

若不想采纳，使用 `studio dismiss DRAFT`。采纳只添加审过的本地步骤与验收条件，不执行操作，不发送作品，不把模型内容记成本人事实。一次请求不带会话历史、个人档案、完整计划或工具，拒绝重定向、工具调用、截断回复、无来源字段、循环依赖和明显占位验收条件。最多 1,800 个输出 token（取配置和此值中的较小者）；提供方可能把推理用量也计入限制。**格式通过不等于事实可靠**，使用作品前仍要复核。

想让伙伴在你离开后自己准备下一份：

```bash
yunqiagent companion studio series 1 --hours 48
yunqiagent companion studio grant 1 --hours 48 --confirm SERIES_CODE
yunqiagent companion watch --studio
```

- 这只为**逐项看过**的材料签发有限工作票，一次最多 6 项，时效 1–168 小时；没有下一步时可只为当前目的签一张。也可不用常驻进程，运行 `studio tick` 一次。每轮至多取一张已获准且轮到的票。
- 请求前先占票，网络失败也消耗该票。不回退模型，不自动重试。改模型、目的地、写作要求或输出上限，旧票不匹配；新增步骤不继承授权。暂停、重要依据变更或撤销会阻止旧委托继续。生成中撤销不能收回已发出的内容，但会阻止把迟到的回复发布为可采纳结果。
- `studio status 1` 查委托，`studio list` 看可审作品，`studio revoke 1` 撤销剩余许可。没有运行 `watch --studio` 或 `studio tick` 就没有自动生成。普通 `watch` 不花模型额度。这套规则只约束工作室，不代替其他模块各自的配置与授权。

## 换机器时，只带走应该留下的部分

```bash
yunqiagent companion vault key owner.yqvault-key
yunqiagent companion vault seal moving.yqvault --key owner.yqvault-key
yunqiagent companion vault inspect moving.yqvault --key owner.yqvault-key
```

示例文件名仅为演示。实际请放在**仓库外**的受保护目录，密钥和密文分开保管，禁止提交。独立随机 32 字节密钥，ChaCha20-Poly1305 认证加密，拒绝覆盖已有文件；Unix 新文件权限 0600，其他平台另查目录 ACL。密钥丢失无法代为恢复。密文本身不能替代全库备份。

在目标机先停止服务，将 `DATABASE_URL` 指向**单独的新空库**，核对 `inspect` 输出的计数和文件确认码，再执行：

```bash
yunqiagent companion vault restore moving.yqvault --key owner.yqvault-key --confirm FILE_CODE
yunqiagent companion list
```

只恢复符合规则的本人片段、偏好、已确认的联系、旅程与步骤。未完旅程暂停，原任务、提醒、Worker、工作票、模型回复与执行权限**不迁移**。导入片段不是新会话，不参与互动频率统计，不能用 `--continue` 恢复成聊天。不支持在两个正在使用的数据库间合并。格式上限 100,000 条、密文读取上限 128 MiB。

## 信任边界和撤回

- 本机终端、桌面桥、TUI 和持有数据库凭据的人都在信任边界内；共享机器、共享数据库不是多用户隔离。远程聊天默认不接入个人时间线。QQ 必须同时满足可信私聊绑定和 `YQ_CONTINUITY_BRIDGE` 精确匹配；群消息不能凭“我是主人”进入。远程不能用 `/同行` 更改日程。
- `yunqiagent continuity mute 海岸手记` 阻止该话题及已核准别名自动带回。续聊会跳过最近的敏感片段及随后关联回复，直到出现新的可信用户输入。`unmute` 撤销静音。静音、隐去不等于硬删除，也不会排空已打开的内存上下文、模型端历史、其他作品、独立记忆或历史备份。
- `YQ_CONTINUITY=off` 关闭自动时间线和聊天中的相关命令；数据库操作员仍能显式读取。工作室已有授权如需永久取消，应另用 `revoke`。停止程序不代表撤回已交付的消息。
- 改口、别名、偏好、往事识别是保守的语言规则和有来源的检索，并非对任意表述都能理解，也不证明主观意识或数十年实测。先查原话和状态，再决定是否采纳行动。

复现及待验收项见 [3.0 验证记录](companion-3-evidence.md)。
