# RC4 升级旧 3.0 数据库

## 适用范围与边界

这是离线迁移工具。旧机器人继续使用原库，RC4 使用另一座新库。它不修改旧表、原会话映射或 SQLx 记录，不启动机器人，不接通任何真实消息出口。生产切换需另行安排。本次只在临时 PostgreSQL 上测试。

| 源代码 | 实际 SQL | 无法原地升级的原因 |
|---|---|---|
| feat/v3.0，0974ea183c692363ad7d475d374c765b6ee909d1 | 001–029 | 028 为 partner_evolution，029 为 compaction_checkpoints |
| yunqiagent-3.0，b3971410f8b3cec30a247e5a5572c125673c0422 | 001–041 | 从 029 分叉。039 创建的 companion_threads 是视图，RC4 040 要创建同名表 |
| RC4，89fc018ef86750f744409400d9a83dd6f47d7946 的迁移集 | 001–048 | 通过候选程序的 migrate 初始化空库，并再次检查完整账本 |

只接收以上完整、连续、全部成功且逐条校验值匹配的迁移历史。指纹来自原 Git 对象和对应的 LF、CRLF 序列化。缺行、多出版本或未知校验值都会中止。不要为继续执行而编辑校验清单。旧库没有 SQLx 台账或经过人工改表时，要先独立核对其来源与结构。

## 环境和备份密钥

迁移机使用 Python 3.10+、psycopg 3、cryptography、pg_dump、pg_restore 和匹配版本的 pgvector。可在独立虚拟环境中安装依赖。本次 Windows 复测环境为 PostgreSQL 17.12、pgvector 0.8.7、psycopg 3.3.4、cryptography 47.0.0。命令示例以仓库根为当前目录。

~~~powershell
python -m pip install "psycopg[binary]==3.3.4" "cryptography==47.0.0"
~~~

通过现有凭据管理器向单次进程注入下列环境变量。不要把实际值写进命令参数、映射 JSON、仓库、工单或日志。

- YQ_LEGACY_SOURCE_DSN 指向旧库，只授予读取所需表、序列和备份的权限。程序强制只读、可重复读事务。旧库的 pg_dump 也设置默认只读，并使用同一个导出快照。
- YQ_LEGACY_ADMIN_DSN 指向隔离目标集群的维护库，例如 postgres。用专用迁移角色，允许新建数据库和安装所需扩展。应避免让该角色访问真实生产库。两个连接串都显式包含 host、port、user、dbname。远程主机要求 sslmode=verify-full。候选程序使用 TCP 连接目标库。
- YQ_LEGACY_BACKUP_KEY 由秘密管理器生成并保存，格式为 32 个密码学随机字节的标准 Base64。每份备份独立保管密钥和密钥版本。异地受控保存恢复副本，并先做解密演练。丢失密钥后无法解密。切勿把密钥放在备份旁。备份使用 AES-256-GCM 流式加密，恢复时先完整验签再向 pg_restore 传输。密文中仍包含受限制的旧数据，遵守原有遗忘、保留与销毁要求。

输出目录需位于访问受限的加密卷。Windows 需预先用 ACL 限制父目录。还原出来的归档库包含原始聊天、旧授权和队列。它撤销 PUBLIC 的 CONNECT，并默认只读；数据库所有者仍能修改该默认值。不要把归档库地址、管理员权限或原备份交给机器人。pg_dump 仅覆盖单个数据库，不备份集群级角色、配置文件、工作目录和 QQ 的本地映射。另行受控备份旧二进制、配置、人格和映射文件。

## 逐项确认身份

建立一份不进 Git 的本机 profile.json。下例只描述合成私聊。所有字段都必须填写。每个 profiles 项只代表一个已经核对过的会话，同一用户不同入口也不能合并。资料不明时不要创建映射，安全保留于受控归档。

~~~json
{
  "lineage": "feat/v3.0",
  "profiles": [{
    "source_session": "11111111-1111-4111-8111-111111111111",
    "channel": "onebot",
    "key": "private:10001",
    "owner_verified": true,
    "allow_unmarked": true,
    "history_ranges": [[1, 140], [152, 246]],
    "scopes": ["conversation:private:10001"],
    "exclude": ["应排除的标题", "应排除的别名"],
    "revisions": false,
    "anchors": true,
    "reminders": true
  }]
}
~~~

- source_session 为旧 sessions.session_id。history_ranges 为逐项核准的 sessions.id 闭区间，可多段。空列表不准入任何聊天行。scopes 为显式准入的记忆分区，空列表不准入记忆。拒绝全局、群组和其他身份的分区。exclude 补充人工核实的禁用词及别名，按 Unicode NFKC、大小写和空白规范化后核对，覆盖完整正文与图片说明。
- onebot 只接受 private:正整数，qqofficial 只接受 qqc2c:个人openid。--maps 指向离线保存的旧 sessions.json 与 official_sessions.json 所在目录。必须能验证原键与 UUID 一对一，多个键指向同一身份时拒绝导入。新库保留 UUID，记忆分区改成 conversation:通道:UUID，提醒归属写入 conversation_state.reminder_key。输出目录生成只含获准用户的映射文件，切换前将其部署在全新 RC4 用户目录，不能覆盖旧目录。
- 本地 repl、tui、desktop 的 key 格式为 通道:原始UUID。repl 沿用原 UUID，tui 和 desktop 按 RC4 local_id 算法重新分域，客户端仍提供旧外部 UUID。不要把 QQ 群、频道、跨端共享、网关或来源不明的数据冒充本地记录。
- feat/v3.0 没有逐条来源标记。经外部证据确认归属后，才可将 allow_unmarked 设为 true 并逐段批准历史。yunqiagent-3.0 应优先设 false，仅准入相符的 companion_origin。发现已标记来源冲突即中止。不能证明归属时，手工勾选 true 只是一项声明，无法证明旧库原本没有混入其他人。
- revisions 控制可见历史修订和已处理冲突，anchors 控制未关闭的同范围锚点，reminders 控制同键提醒。无法核实旧隐私边界时保持 false。显式批准整个分区意味着已审核其中无引用链的资料；不能把程序的过滤能力等同于能识别所有语义改写。

## 预演、导入与核验

~~~powershell
python -B scripts/rc4_legacy.py plan --lineage feat/v3.0 --mapping D:/private/profile.json --maps D:/private/old-home
~~~

plan 仅读源库，输出原表计数和可迁移计数。对于第二支将命令和 JSON 内的 lineage 一并改为 yunqiagent-3.0。对照身份、范围、排除项、提醒条数与历史时间，检查磁盘容量足以容纳旧库快照、恢复库、新库、索引和 WAL。停止旧服务、所有写入者及相关投递进程，冻结授权变化。--writers-stopped 是操作方的停写声明，脚本不会擅自停止服务。

~~~powershell
python -B scripts/rc4_legacy.py upgrade --lineage feat/v3.0 --mapping D:/private/profile.json --maps D:/private/old-home --archive legacy_restore_01 --green yunqi_rc4_01 --binary D:/rc4/yunqiagent.exe --output D:/private/cutover_01 --writers-stopped
~~~

archive 和 green 必须是两个尚不存在的数据库，输出目录也须全新。脚本拒绝已有库，不执行 DROP、TRUNCATE 或原地修复。流程如下。

1. 校验源账本和映射，在只读快照上生成 legacy-v3.pgdump.aes。恢复到 archive，核对源表行数、迁移记录和核心表全部行摘要。
2. 通过候选程序初始化 green。锁住空目标表，按明确列清单导入。每个范围流式复制并回读比较，保留可用原始时间、数值、向量及模型标识，校准自增序列。历史会话以原 ID 保存，没有可用的 source_epoch，旧工具调用、授权与回执均不复用。
3. 过滤已过期、冷归档、被替代或显式失效条目，排除旧导入、静音主题及可识别别名、被遮蔽事件、失效来源、撤回和过时决定。仅当所有记录的依赖都在同一身份已准入集合内，才准入派生项。环形、缺失、异主及上游被排除的依赖均不放行。未归属、草稿、工具协议、旧汇总和自动执行队列只在原库与密封归档保留。不可无损转换的 partner_*、companion_*、旧检查点与扩展字段也留在归档。
4. 旧提醒已送达和已取消状态照旧，pending、delivering 等一律转 review。应用不自动重送。核对远端实际回执和当前意愿后才可人工重新安排。程序不转移个人授权、跨端关系、执行器凭据、待办执行权或未确认任务。
5. 只有事务提交且映射写出后才生成 verified.json。核对哈希、导入计数、缺失项和 readback_verified，检查新映射及目标角色。以隔离出口回看旧资料，测试后续新增、纠正和遗忘，核对不同身份无法看到对方资料。切换前不要让真实消息进来。脚本不会替换实际配置或自动开放访问。

## 回滚

任何阶段中断时都保持原机器人与原库配对。没有 verified.json 就禁止切流。事务内写入会回滚；新建数据库、应用迁移、序列分配、文件及已提交的导入不一定回滚。保留故障现场，使用新名字重新演练，不把已有目标当作空库重跑。旧库可用且新库尚无真实写入时，停止新进程，核对旧配置、身份映射和投递状态后再恢复原版本。

原库不可用时在隔离环境从加密备份另建恢复库。

~~~powershell
python -B scripts/rc4_legacy.py restore --lineage feat/v3.0 --archive recovery_candidate_02 --backup D:/private/cutover_01/legacy-v3.pgdump.aes
~~~

恢复库仍默认只读。先对照 verified.json、账户权限、冻结点、原映射和原版本，再经审核重建所需角色和权限。不要将旧程序直接接到包含未确认投递的恢复库。如果新库已有实际写入，先冻结并备份双方，逐项合并新消息、纠正、遗忘、撤权、提醒与已执行副作用。无法证明状态时保留人工复核，不自动回放。旧原文或权限不应因回滚重新生效。

## 独立验证

~~~powershell
python -B scripts/rc4_legacy_lab.py D:/rc4/yunqiagent.exe I:/yunqi-iv/legacy/final_unique
~~~

演练仅使用自建回环 PG 和合成资料，额外要求 initdb、pg_ctl、Git 及本地完整历史对象。脚本从两条旧分支的固定提交读取实际原始 SQL 并在新库构造等价 SQLx 台账。没有启动旧机器人，未读取真实聊天。项目源码分发包如不含 Git 对象，请用带完整历史的仓库复跑。生产导入脚本只需自身和 rc4_legacy_checksums.json。rc4_legacy_schema.py 用于从固定 Git 对象再生成清单做独立对照。

截至本次演练，两条路径均已验证事务中故意重复插入导致的回滚、源库前后全表摘要、恢复库全表摘要、拒绝复用已有目标、拒绝损坏密文、分区与序列、超长历史尾部、跨用户和被过滤来源、待发提醒隔离及重新运行 migrate。运行目录只保留脱敏 results.json，临时集群在结束后停止并清理。真实生产容量、跨机 TLS、受限的建库角色、真实模型与真实联系人回归仍需另验。


### 2026-12-26 基线验证

演练对象为 Windows x64 程序，SHA-256 为 65ded93427c20f8983297ccaa6bca6a2210233d03879e16e2bdfae5bac199898。初次将源连接从管理员改成独立读者时，由于新库默认已撤销 PUBLIC 的 CONNECT，夹具读者无法登录。补给合成源库的 CONNECT 和 public 表及序列 SELECT 权限后，检查确认该读者没有 sessions 的 UPDATE 权限。目标管理员和源读者分开。实验完整结果见本机 I:/yunqi-iv/legacy/run5/results.json，75 个断言通过，临时 PG 已关闭，临时目录已清理。这是原始构建的验证。交叉修订版的证据单独列于下节。

| 历史库 | 完整场景用时 | 聊天 | 当前记忆 | 修订 | 已处理冲突 | 锚点 | 提醒 |
|---|---:|---:|---:|---:|---:|---:|---:|
| feat/v3.0 | 17.437 秒 | 12 | 3 | 3 | 3 | 3 | 9 |
| yunqiagent-3.0 | 18.141 秒 | 12 | 3 | 3 | 3 | 3 | 12 |

完整场景包括建旧库、备份、恢复、导入及多项反例，耗时不能外推到生产库。每支都用三个隔离身份。已过期、隐藏、撤回、导入片段、无归属、跨用户和缺失来源的反例未进入绿色库。每支均实测了超过 8,192 字的有效文本尾部保留、超长图注末尾出现禁用词时整段拒绝。未将无证据的旧指令、tool_trace 或审批字段复活。

用真实程序的 desktop-stdio 入口在独立进程中依次回读合成桌面记忆、验证输入 QQ 外部 UUID 不能读取对应私聊、执行 /原文 #201 核对 7306、执行 /忘记 当前事实 2、执行 /记住 恢复验证紫灯，最后重启后仅看见新事实。使用内置命令和本地不可用的模型端点，没有进行模型生成。两支都执行了密码学完整性校验和还原全表对照；第一支还通过独立 restore 子命令从密文再建一座新库核对完整数据。


## RC4.1 最终程序复测

使用最终 Windows x64 程序 481164d3cb78680243c10a0b37f665729839bb223425324862ea06c6e7d7f2be 在另一个全新集群重做 75 个断言，均通过。证据文件为 legacy-release.json，包含源版本、目标版本、核验名、导入量以及集群关闭状态。两组耗时分别为 28.125 秒和 15.875 秒，导入行数与上方原版演练一致。原库为根据历史 Git 对象重建的合成库，不表示实际生产库恰好符合其一。

新程序的 QQ 首次绑定策略比原 RC4 更严格。只允许自动注册没有原有资料的新 UUID。已有历史却缺少绑定或数据库中绑定与 JSON 不一致时，不允许在启动时猜测或接管。迁移工具在导入事务内写入已核验的 channel 与 reminder_key，并在提交后输出对应的 QQ 映射。使用全新的 HOME 目录并核对 USERPROFILE，不能在迁移后用旧备份整目录覆盖。迁移后仍需以独立测试身份复核各自的正反向权限与原文。
