# 让小云带着证据接续 · 试用指南

## 版本和隔离

代码基于 Codex Homecoming RC1 的 f12d498a。收到任务时，本机两个工作树分别是 2bfb380 的 feat/homecoming 与 f12d498 的 dev/homecoming-20261224，均干净。没有能确认的 RC2 提交。没有切换、覆盖另一个工作树或把它当成 RC2。此次研发在独立的 feat/homecoming-context-memory-codex 分支进行。迁移最高 039。仅供隔离试用，未调整你的生产模型、思考强度或身份绑定。

先读 [验收报告](context-results.md)、[接续清单](context-tasks.md)。继承 RC1 的 [个人私聊接入说明](homecoming.md)。旧 packaging/homecoming.ps1 固定校验 RC1 哈希，不能用来启动本轮新程序。直接运行新包内的 yunqiagent.exe 即可。

## 第一次使用

使用 PostgreSQL 17 和 pgvector。安装 Rust 工具链后可在源码目录编译，Windows 二进制包直接从第 2 步开始。

1. `cargo build --locked -p yq-cli`，程序在 target/debug。此轮实测 GNU Rust 1.99.1，Windows 上单元测试需要 Git for Windows 的 usr/bin 提供 sh、true。
2. 为测试副本设置独立 HOME、新库 DATABASE_URL、YQ_LLM_BASE_URL、YQ_LLM_MODEL、YQ_LLM_API_KEY。沿用你已有的兼容服务配置。不要把真实凭据写进仓库。需要沿用人格时只把本人授权的 persona.toml 放进试用 HOME 下的 .yunqiagent 目录。
3. 先运行 `yunqiagent migrate`、`yunqiagent doctor`。配置 YQ_FEISHU_APP_ID、YQ_FEISHU_APP_SECRET、YQ_FEISHU_VERIFICATION_TOKEN，平台已启用加密回调时另设 YQ_FEISHU_ENCRYPT_KEY。
4. `yunqiagent serve-feishu --allow-chat <本人私聊ID>`。继续用已配置的 HTTPS 代理转发至本机 8790 的 /feishu/event。无需 Worker 或 Hub。授权的本机接续为 `yunqiagent repl --session feishu:<已登记会话ID>`。本地 REPL 是操作员入口，切回独立本地会话后不再是受限私聊。
5. 首轮用虚构的测试内容。不要把未验证的版本直接指向生产数据库。

## 查到原话再下结论

| 入口 | 效果与边界 |
|---|---|
| 直接追问去向、计划或变化 | 近期用户线索只作检索提示，问题本身不改写。候选含消息编号、UTC 时间、说话角色、工具轨迹和状态提示。有同名或多物件时让模型先核对。状态提示是启发式判断 |
| /原话 关键词 | 查本会话可见的原话。双字索引覆盖前 8192 字，默认只展示短摘录。不能据此断言未命中就是没有发生 |
| /前后 #编号 | 展开所在会话前后各两条。删除或越权的编号不返回邻文 |
| /原文 #编号 0 | 按 Unicode 字符偏移逐页读同一条原文，每页最多 1200 字。模型可用 memory 的 around 及数字 query 分页 |
| /目录 或 /目录 2026-04 主题 | 按月、日和时间片下钻，提取首末原话与编号，按 UTC 分桶。/时间线 主题 只排列最相关的一批记录 |
| /标注 #编号 主体 关系 客体 计划 | 用本人原话显式登记关系。主体和客体必须能在来源找到；状态可为计划、发生、变更或取消。每个字段用空格分隔 |
| /关系 主体 | 计划不能覆盖已发生项。时间使用消息记录时刻，不猜测用户未说明的事件日期 |
| /记住 事实、/记忆 片段 | 记录或查看本人确认的记忆。模型添加的候选与本人确认的事实分开 |
| /更正 唯一片段 => 完整新事实 | 匹配一条当前记忆，或无对应记忆时匹配唯一的用户原话。清掉命中原文的轮次和旧摘要，写入当前事实 |
| /忘记 原文片段 | 清理当前会话的字面命中、相关轮次、修订、摘要和匹配的图片标题记录。不是同义改写检索。先核对目标再执行 |
| /预取 精确查询 | 飞书、Telegram、API 入口明确请求才准备，最多一个在途任务，200 ms 后前台空闲才执行，900 ms 超时。缓存按查询和版本隔离，最长 30 秒。新输入、槽位淘汰均可取消。没有后台定时生成 |

普通聊天使用有限的近聊，问候不调用记忆检索。模型可以用 memory 的 quotes、around、timeline、catalog、relations 主动读证，结果来自绑定会话。新飞书或 Telegram 群文字的发信人按群使用稳定代号，不依据代号授权。旧版未存的组内身份、完整工具返回值或原图无从补造。群会话是群内共享范围，不要在群里提交私人内容。

## 双端接续

两端均须已通过平台入口白名单、使用同一数据库。只在自己的私人文字消息里操作。邀请和确认码是短时敏感信息，不能转给第三方或发在群里。

1. 任选一端发 `/关联 发起 记忆` 或 `/关联 发起 原话`。这两种授权只支持 `/跨端 关键词` 临时阅读，分别限本人明确确认的记忆、本人原话。
2. 若希望自然追问时用另一端证据，应另选 `/关联 发起 接续`。这允许另一端配置的模型临时处理相关本人原话。只在确实同意该处理范围时选择。旧只读许可不会自动升级。
3. 在另一平台私聊发 `/关联 接受 邀请码`。回到原端发 `/关联 确认 确认码`。10 分钟内完成。双方许可按 30 天过期，任一端用 `/关联 撤销` 可提前终止。`/关联` 查看状态。
4. 接续模式只对私人文字回忆提问生效。没有可用的跨端证据就沿原路径回答。匹配到证据时仅一次只读生成，不提供工具，复核许可和来源。对端原话与本次跨端生成内容不复制进本地聊天历史；用户新发的问题仍入本端历史。撤权不删除平台已显示的内容，也不能撤回已发给模型的请求。

## 选择性保留图片

- 默认不将原图写入长期库。个人私聊发 `/留图 2 樱桃树观察` 表示接下来 10 分钟内允许保存下一张处理成功的图片，保留 2 天。可选 1–7 天。`/留图 取消` 取消未用许可。只要说明用 `/留图 说明 樱桃树开花`。
- `/图册`、`/图册 关键词` 查状态。用 `/看图 #编号 新问题` 将仍有效的图交给当前视觉模型。过期或只有说明时明确返回文字边界。没有图片跨端共享。
- `/删图 #编号` 删除图库项及本会话上传和回看轮次。原图存数据库，需按私有资料保护。到期立刻拒读，常驻入口约每分钟清理过期正文，长期关机时物理清理要等服务再运行。标题和文字不同于原图的保留期。
- 所有删除均不覆盖平台副本、外部服务日志、旧备份、WAL、非字面转述、已完成工具操作。备份恢复须重新核对遗忘、关联、待发和待核，再恢复外发。

## 窗口和诊断

通过兼容根地址下的 /models 读取配置模型的同名记录，不从名字猜测。部署不报告容量时，使用显式值或标识为 fallback-32768 的保守估算。自动读元数据可用 YQ_CONTEXT_DISCOVERY=off 关闭。实例缓存 15 分钟，模型名、网关或提供商改变即重算。多档自动降级会保守合并备用配置。

```powershell
$env:YQ_CONTEXT_HIGH_PERCENT='88'
$env:YQ_CONTEXT_LOW_PERCENT='65'
$env:YQ_MODEL_LIMITS='{"示例模型":{"context_window":32768,"max_input_tokens":24000,"max_output_tokens":4096}}'
$env:RUST_LOG='info'
```

也可按「兼容根地址#模型名」作为 JSON 键，并用 YQ_CONTEXT_WINDOW、YQ_MAX_INPUT_TOKENS、YQ_MAX_OUTPUT_TOKENS 指定全局硬上限。不同来源取较小值。保留旧的 YQ_AUTO_COMPACT_TRIGGER_TOKENS、YQ_AUTO_COMPACT_TARGET_TOKENS。查看 context budget 了解总长、输出预留、输入上限、安全余量、高低水位及前后估算。启用诊断时不要外发完整日志。实际供应商分词、图像分块与缓存命中要看供应商回执。

## 升级与回滚

停所有写入进程。用 `pg_dump -Fc -f before-context.dump <旧库>` 和单独的 HOME 备份保留旧版。用 `createdb hc_context_trial`、`pg_restore --exit-on-error -d hc_context_trial before-context.dump` 还原副本。将 DATABASE_URL 切到副本后执行 `yunqiagent migrate` 两次。035 建原文 GIN 索引，旧库较大时需要额外磁盘和建索引时间；036 私聊授权，037 图片，038 时间关系，039 自然接续许可。不要混用旧写进程。

回滚时停新版，备份当前新库，在另一个空库还原 before-context.dump，恢复原配置、人格和对应旧程序，确认授权、遗忘与待发差异后再切换。不要删除迁移表记录或直接在新库上运行旧二进制。升级后新增和删除的资料不会自动回灌到旧备份。

## 可重复实验

先为每个试验准备全新且可丢弃的本机库。合成接口脚本只允许 127.0.0.1 的 hc_ctx_ 前缀库，并会迁移和写入样本。下面各行的 YQ_TEST_DATABASE_URL 需要分别切换到不同空库。不要用生产库。测试前设置独立 HOME；确认 shell 内没有真实模型、向量及外部执行器变量。

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --locked --all-targets -- -D warnings
cargo test --workspace --locked -- --test-threads=1
cargo test --workspace --locked context_ -- --include-ignored --nocapture --test-threads=1
python scripts/context_watermarks.py
python scripts/context_wire.py <程序路径> wire.json --stress --cost --capture new.wire
python scripts/context_wire.py <程序路径> stories.json --stories
python scripts/context_wire.py <程序路径> holdout.json --holdout
python scripts/homecoming_loopback.py <程序路径> perf.json
python scripts/homecoming_loopback.py <程序路径> memory.json --memory
```

旧程序用 f12d498 对应 RC1 的可执行文件，去掉 --stress，其余输入一致。基线 capture 命名为 base.wire，包含的只是本脚本临时 HOME 的合成任务、工具定义及默认人格，不保存 HTTP 认证头。不要用个人会话做回放文件。用 --holdout --story-capture stories.wire 可另存留出集请求。--stories 是调试集，--holdout 是冻结首次打分的独立集。homecoming_loopback.py 可用 --seed-current 在十个标签分别放入不同的同主题事实，检查必需内容没有被省略、无错人。默认压测前五条预热，随后一百轮。时间和输入估算以本机原始结果为准，缓存命中未知按未知记录。

本地模型对照需自行具备已安装的离线模型与受控回环 Ollama。命令为 python scripts/context_local.py base.wire new.wire answers.jsonl --port 51942 --model <本机已有模型名>。脚本只读取已存在的模型列表，没有下载操作。每个问题独立回放一次模型输出，记录答复和工具名称但不执行工具，不把模型推理过程写入结果。不要用它代替全链路延迟测试。--cases 0,5,6 --only candidate 可只回放留出集对应的三道题。

运行 scripts/homecoming_restore.py <旧程序> <新程序> 时显式设置 HC_DISPOSABLE=yes 及 YQ_TEST_DATABASE_URL；需一次性本机 PostgreSQL、pgvector 及有权创建和删除该脚本自建库的角色。脚本得到新库、旧库的独立备份和回滚摘要对照。scripts/homecoming_pg.py <新证据目录> 可批量运行注明需要 YQ_TEST_DATABASE_URL 的忽略用例，变量要求见 homecoming-results.md。Windows 上此脚本与另一个会重链接同一二进制的 cargo 进程不能同时运行。
