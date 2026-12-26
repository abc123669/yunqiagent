# YunqiAgent v3.1 双线合并报告（`4199711` × `5d47094`）

- **合并提交**：`7f66e0c724f20c73592ac245c5d6f436a3b10748`（分支 `feat/v3.1-merge`）
- **双亲提交**：ours `4199711`（v3.0.0 生产线，含流式分块与投递清洗） × theirs `5d47094`（`origin-https/main`，含飞书 / Telegram / doctor / 重复与改期提醒等）
- **合并基点**：`aad43238f64168cbfc5644b21c59f33284aebb5c`
- **提交作者**：`yq123 <abc_123669@qq.com>`
- **提交信息**：`merge: 上游 main(5d47094) 并入 3.0.0 线（保留流式/投递层，收飞书/Telegram/doctor）`
- **工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)` / `cargo 1.90.0 (840b83a10 2025-07-30)`

---

## 一、20 个冲突文件逐项处理清单

| 文件 | 冲突性质 | 处理方式 |
|---|---|---|
| `.github/workflows/db-tests.yml` | 双方新增 | 取并集：一次性数据库清单与真库 CI 步骤同时保留 ours 的 3.0 迁移 `024–029` 8 项任务与 theirs 的提醒/`scoped_memory_db`/`doctor` 全部任务 |
| `Cargo.lock` | 双方改同一符号 | 按铁律 5 先取上游 `origin-https/main` 版本，再经 `cargo check --workspace --all-targets` 自动重算至 `3.1.0` 并通过 `cargo check --locked --workspace` 验证 |
| `Cargo.toml` | 双方改同一符号（含 CRLF/LF） | 统一 LF；`[workspace.package].version` 改为 `"3.1.0"`；保留 `license = "BUSL-1.1"` 与 ours 注释；`members` 19 个 crate 取并集；`[workspace.dependencies]` 取并集（合入 `regex = "1"`、`chrono-tz = "0.10"`、`uuid` 补 `"v5"` 特性） |
| `crates/yq-cli/src/agent.rs` | 双方新增 + 双方改同一符号 | 语义合并：`ToolRegistry` 接入 `remind_fn_for` 且保留 `memories.clone()`；并集保留 `set_asker`/`restrict_tools`/`append_tool`/`has_tool`/`tool_names`/`render_dynamic_tools_context` 与 `reload_prefix`/`use_remote_reminder_channel`/`set_reminder_session_key`/`unfinished_todos*`/`swap_todos`/`clear_todos`；`restrict_remote_tools` 切远程提醒渠道并保留 `REMOTE_CHAT_TOOLS`；`respond_with_context` → `respond_attached` → `respond_attached_inner` 贯通 `correlation_id` span 与 `images`；动态区尾部合并时间、场景/简短/情绪/距离提示、动态渠道工具与 `extra_context`；工具循环同时保留 `ask_user` 异步停顿与 `ask_pause`，不重复登记 `self.journal`（已在 `prepare_and_execute` 预登记） |
| `crates/yq-cli/src/life_cli.rs` | 双方新增 + 双方改同一符号 | 取并集保留 `send_parts` 与 `SessionTarget`/`parse_session_target`；`LifeNotifier::Official` 语义合并：按 `SessionTarget::C2c` 精确回推 openid，同时保留 ours 的 `markdown: bool` 与 `build_official_bodies` 富文本投递链路 |
| `crates/yq-cli/src/main.rs` | 双方新增 + 双方改同一符号 | 并集保留模块（`diagnostics`/`remote_auth` + `desktop_notify`/`digest`/`doctor`/`feishu`/`reminder_tick`）与 `cmd_notices`/`show_unseen_notices`；`cmd_config` 保留 `enable_life: bool`；`SessionStore::agent_for` 语义合并：先 `set_reminder_session_key(key)`，按 `RemoteTier` 分级授权并拨远程提醒渠道，保留 `onebot_recall` 与 `official_notify` 动态挂载；`cmd_tui` 保留 `run_tui_with_name` 并合入退出前等待 worker 归档 10s 与 `notice_poller.abort()`；`cmd_repl` 保留 `set_asker`、`mut persona`、将 `welcome.take()` 拼入 `prep.dynamic_context` 并保留 `turn_cid`/`turn_span`；`cmd_serve_official` 保留 `markdown: markdown_enabled` 并合入无收件人降级 `LifeNotifier::Local` 与 `reminder_tick::spawn_resident_loop` |
| `crates/yq-core/src/compaction.rs` | 双方改同一符号 | 单测夹具采用 ours 的 `Message::tool(ToolResult { ... })` 构造（其内部已初始化 `images: Vec::new()`），同时清理自动合并在相邻字面量产生的重复 `images` 字段 |
| `crates/yq-core/src/tools/fetch.rs` | 双方改同一符号 | 语义合并缓存实现：统一 `DEFAULT_CACHE_TTL = 300s`、`CACHE_CAPACITY = 64`、保留 `bypass_cache` 参数、`with_max_body_bytes`、`with_max_cache_entries`、失败不缓存与 `<untrusted>` 每次重渲染；缓存命中标记为 ` · 缓存命中（{age} 秒前的缓存，未重新抓取）` 同时满足双方语义；测试模块新增私有 `FetchToolTestExt` 兼容上游 `.with_cache_ttl(ttl)` 链式调用，双方测试零改动 |
| `crates/yq-core/src/tools/mod.rs` | 双方新增 + 双方改同一符号 | 并集导出全部模块（`ask` + `ask_user`、`time` + `timezone`、`remind`、`regex_engine`）；`ToolRegistry` 固定顺序 `0..=15`（`11=ask_user`, `12=timezone`, `13=time`, `14=ask`, `15=remind`），统一 `with_all_tools_and_reminder` 并保留 `with_all_tools` 与 `with_memory_todo_master_boundary_fetcher_and_reminder` 两套签名；`REMOTE_CHAT_DEFS`/`REMOTE_CHAT_TOOLS` 取并集 7 个无主机权限工具；并集保留 `set_asker`/`push_tool`/`render_for_remote_admin_readonly` 与 `set_remote_reminder_channel`/`set_reminder_session_key`/`unfinished_todos*`/`swap_todos`/`clear_todos`；冲突单测 `fetch_tool_is_appended_after_persona` 合并断言 `0..=15` 且无 `[tool 16]` |
| `crates/yq-core/src/tools/search.rs` | 双方改同一符号 | 语义合并：`SearchQuery` 同时保留 `regex`/`case_sensitive` 与 `name_re`/`content_re` 预编译正则字段，底层使用 `regex::RegexBuilder`（1 MiB `size_limit` + `case_insensitive(!case_sensitive)`），非法正则报错同时包含「非法正则表达式（正则不合法）」满足双方测试与可读性 |
| `crates/yq-db/src/lib.rs` | 双方新增（含迁移编号撞号处理） | 测试区取并集，完整保留 ours 的 `028`/`029` 断言与 `partner_migrations_are_append_only` 及 theirs 的 `embedded_migrations_include_weekly_reminder_repeat`（`version == 30`）；迁移文件保留生产 `028_partner_evolution.sql` 与 `029_compaction_checkpoints.sql` 字节不动，将上游 `028_life_reminder_claim.sql` + `029_life_reminder_repeat.sql` + `030_life_reminder_weekly.sql` 合并为幂等纯加法迁移 `030_life_reminder_claim_and_repeat.sql` |
| `crates/yq-life/src/lib.rs` | 双方新增（整文件 CRLF/LF 差异导致全量冲突） | 规范化为 LF 后三路合并仅余 1 处 `pub mod` 冲突，取并集保留 `consolidation`/`interruptibility`/`outbox` 与 `persona`/`relationship` 全部模块、打扰成本与提醒真库用例 |
| `crates/yq-llm/src/types.rs` | 双方改同一符号 | 语义合并 `ChatMessage` 多模态：`ImageUrlPart` 实现 `From<String>`/`From<&str>`；同时保留 `images: Vec<String>` 与 `image_urls: Vec<ImageUrlPart>`，`user_with_images<I: Into<ImageUrlPart>>` 兼容两侧调用方，`image_count()` 求和；手写单一 `Serialize` 在两字段均空时输出纯字符串（保 KV-cache 字节一致），任一非空时序列化为标准 OpenAI Vision 多模态数组 |
| `crates/yq-memory/src/search.rs` | 纯文档（模块注释） | 取并集：保留 ours 的 GAP-16 中文检索取舍口径与 theirs 的 `token_idf` 词元稀有度加权说明 |
| `crates/yq-tui/src/app.rs` | 双方新增 | 取并集：同时保留 `DEFAULT_ASSISTANT_NAME = "云栖"` 与 `NOTICE_ROLE = "通知"` |
| `docs/capability-gaps.md` | 纯文档 | 语义合并：同步 16 工具注册表、3.0 伙伴演进全量闭环与上游第 1–43 项能力（`serve-api`/`serve-telegram`/`serve-feishu`/`doctor`/`remind` 改期与按周重复/语义归档/通知收件箱等） |
| `docs/first-usable.md` | 纯文档 | 语义合并：保留 3.0 `gateway`/`[vision]`/`[remote_auth]`/`[compaction]`/`rust-toolchain.toml` `1.90.0` 与 fail-closed 说明，并入 `serve-api`（含 TLS/限速/收件箱）、`serve-telegram`、`serve-feishu`、`doctor` 与 `3.1.0` 标识 |
| `docs/quickstart.md` | 纯文档 | 取并集：保留 Windows 实验性提示与 `rust-toolchain.toml` `1.90.0` 说明，并入 `yq doctor` 自检章节及 `3.1.0` / 30 条迁移示例 |
| `docs/upgrade-ledger.md` | 纯文档 | 取并集：保留 ours 的 3.0.0 发布冲刺实证与诚实边界，并入 theirs 的 `2026-12-14 serve-api 可选 TLS` 章节，并补充 `3.1.0` 与迁移 `030` 登记 |
| `packaging/RELEASE-NOTES.md` | 纯文档 | 保留 ours 的 BUSL-1.1 许可定案声明与完整上线路径，补充 `3.1.0` 合并亮点（飞书/Telegram/`serve-api`/`doctor`/按周重复与改期提醒） |

### 顺带修复的非冲突跨线适配点（确保双线编译与合规守门通过）

- `crates/yq-core/src/message.rs` & `crates/yq-llm/src/assemble.rs`：自动合并产生重复 `images` 字段与重复 `user_with_images` 定义；统一为 `images: Vec<ImageAttachment>` + `From<String>` + 泛型 `user_with_images<I: Into<ImageAttachment>>`，`assemble.rs` 对 Telegram/Feishu 直接传入的 `data:` 图片直通多模态、其余遵循 `config.vision_enabled` 优雅降级。
- `crates/yq-cli/src/main.rs`：自动合并将 `archive_session_summary` 尾部 9 行 `extract_care_cues` 错位落进 `impl api::ChatHandler for HttpChat`；已迁回 `archive_session_summary` 尾部，并将 `HttpChat` 中已移除的 `agent_config_memory_limit()` 改为 `AgentConfig::default().memory_limit`，`bound_stored_images` 适配 `img.url.len()`，`cmd_doctor` 消除 `clippy::useless_conversion`/`redundant_closure`。
- `crates/yq-actor/Cargo.toml`：恢复 `serde_json = { workspace = true }`（上游移除了该依赖，但 ours 的 `crates/yq-actor/src/relationship.rs` 使用 `serde_json`）。
- `crates/yq-cli/src/agent.rs`：清理自动合并产生的 2 处重复 `images: Vec::new()` 字段；测试中 `persona.render_worker_system_prompt()` 适配为 ours 统一后的 `persona.render_system_prompt()`。
- `crates/yq-life/tests/migrations_024_028_life_db.rs` & `crates/yq-cli/src/partner_runtime.rs`：`create_reminder` 补第 6 参数 `None`（上游新增 `repeat_rule: Option<&str>`）。
- 21 个上游新增 `.rs` 文件：按 `v3_release_engineering_b16_guard` 统一补齐 `// SPDX-License-Identifier: BUSL-1.1` 头。
- `README.md` & `docs/rd-status.md`：版本号同步为 `3.1.0` 以满足 `v3_docs_and_systemd_guard`。
- `crates/yq-cli/src/insert.rs`、`crates/yq-cli/src/gate.rs`、`crates/yq-memory/tests/recall_stress_db.rs`、`crates/yq-qq/src/{format,router}.rs`：仅做 `rustfmt` 与 `clippy` 告警清理（零业务逻辑或断言修改）。

---

## 二、三道门禁真实运行结果（基于合并提交 `7f66e0c`）

### 1. 格式检查：`cargo fmt --all -- --check`

- **结果**：✅ **通过（exit 0，0 diff）**
- **关键输出**：
```text
$ cargo fmt --all -- --check
EXIT=0
```

### 2. 静态检查：`cargo clippy --workspace --all-targets -- -D warnings`

- **结果**：✅ **通过（exit 0，0 errors / 0 warnings）**
- **关键输出**：
```text
$ cargo clippy --workspace --all-targets -- -D warnings
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.28s
EXIT=0
```
- 附 `cargo check --locked --workspace`：
```text
$ cargo check --locked --workspace
    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.22s
EXIT=0
```

### 3. 全工作区测试：`cargo test --workspace --no-fail-fast`

- **结果**：❌ **未全绿（exit 101）—— 74 个测试套件共 `1797 passed; 3 failed; 55 ignored`**
  - 19 个工作区 crate 中 **18 个 crate 全部 100% 通过**（含 `yq-core` 280+14、`yq-life` 167、`yq-hub` 134+6、`yq-llm` 130、`yq-qq` 78、`yq-memory` 52、`yq-qqofficial` 47、`yq-distributed` 44、`yq-usage` 31+2、`yq-db` 30、`yq-worker` 29+1、`yq-plugin` 27、`yq-actor` 18、`yq-redact` 16、`yq-master` 12、`yq-tui` 6、`yq-onebot` 5、`yq-heartbeat` 2、全部 17 个 doctest 1 passed）。
  - `yq-cli` 共运行 17 个测试目标，其中 15 个全绿（含 `v3_docs_and_systemd_guard` 5/5、`v3_release_engineering_b16_guard` 4/4、`v3_hardcode_audit_b20_guard` 3/3、`v3_qq_markdown_and_sysmsg_b21_guard` 4/4、`v3_delivery_safety_guard` 2/2 等），**仅 2 个目标共 3 条用例失败**：
    1. `-p yq-cli --bin yunqiagent`（`603 passed; 2 failed; 8 ignored`）
    2. `-p yq-cli --test v3_notify_tool_b22_guard`（`2 passed; 1 failed; 0 ignored`）
  - 55 条 `ignored` 均为需要 `YQ_TEST_DATABASE_URL` 的 PostgreSQL 真库集成用例（原样保留，未新增任何 `#[ignore]`）。

- **真实失败输出（原样摘录）**：
```text
---- hub_cli_tests::official_notify_wiring_gates_guest_group_admin_and_trusted_sessions stdout ----

thread 'hub_cli_tests::official_notify_wiring_gates_guest_group_admin_and_trusted_sessions' panicked at crates/yq-cli/src/main.rs:9065:9:
assertion `left == right` failed
  left: ["memory", "todo", "ask_user", "timezone", "time", "ask", "remind"]
 right: ["memory", "todo", "ask_user", "timezone"]

---- optional_reply_send_tests::turn_dispatch_silences_empty_and_sentinel_while_keeping_archive_and_error_receipt stdout ----

thread 'optional_reply_send_tests::turn_dispatch_silences_empty_and_sentinel_while_keeping_archive_and_error_receipt' panicked at crates/yq-cli/src/main.rs:9905:13:
错误回执必须包含 correlation_id 追踪码，实际="哎呀，刚才信号跑慢了半拍，我缓口气再帮用户看一次！"

---- b22_guard_core_notify_tool_exists_with_redaction_and_rate_limit stdout ----

thread 'b22_guard_core_notify_tool_exists_with_redaction_and_rate_limit' panicked at crates/yq-cli/tests/v3_notify_tool_b22_guard.rs:68:5:
固定区工具索引不得越过 [tool 12]

error: 2 targets failed:
    `-p yq-cli --bin yunqiagent`
    `-p yq-cli --test v3_notify_tool_b22_guard`
```

- **失败根因与已尝试排查（严格遵守铁律 4，未修改这 3 条测试断言）**：
  1. **`optional_reply_send_tests::turn_dispatch_silences_empty_and_sentinel_while_keeping_archive_and_error_receipt`（`crates/yq-cli/src/main.rs:9905`）**：
     - **合并前 `HEAD`（`4199711`）即已存在的测试自相矛盾**。`4199711` 按铁律 1 修改了 `diagnostics::format_qq_error_receipt`，令 `[cid:...]` 不再外显于用户正文，并同步把 `crates/yq-cli/src/diagnostics.rs:255` 改成了 `assert!(!qq_rendered.contains("[cid:"))`，但遗漏了 `main.rs:9905` 中旧断言 `assert!(sent[0].contains("[cid:"))`。
     - 同一函数不可能同时返回既含 `[cid:` 又不含 `[cid:` 的字符串；为守住铁律 1（`[cid:...]` 不外显）与铁律 4（不改测试断言），未动该断言。
  2. **`v3_notify_tool_b22_guard::b22_guard_core_notify_tool_exists_with_redaction_and_rate_limit`（`crates/yq-cli/tests/v3_notify_tool_b22_guard.rs:68`）**：
     - 该守门写于 3.0.0（固定区 13 个工具 `0..=12`），断言 `!prefix.contains("[tool 13]")`；但合并后固定区同时承载 ours 的 `11=ask_user`/`12=timezone`（`gap17_tools_tail.rs` 断言）与 theirs 的 `13=time`/`14=ask`/`15=remind`（`tools/mod.rs::remote_chat_tools_are_all_registered` 断言 + 铁律 2），数学上不可能在保留 16 个工具的同时不含 `[tool 13]`。
     - 为守住铁律 1/2/4，未改动非冲突文件 `v3_notify_tool_b22_guard.rs` 的断言。
  3. **`hub_cli_tests::official_notify_wiring_gates_guest_group_admin_and_trusted_sessions`（`crates/yq-cli/src/main.rs:9065, 9091`）**：
     - 该单测硬编码了 3.0.0 的工具数量快照（Guest 4 个工具 `["memory","todo","ask_user","timezone"]`，Owner `13+1=14` 个工具且 `owner_names[13] == "notify"`）。合并后 `REMOTE_CHAT_TOOLS` 取并集为 7 个（新增 `time`/`ask`/`remind`），Owner 为 16 固定工具 + 动态 `notify` = 17 个（`owner_names[16] == "notify"`）。
     - 同样因铁律 4 未修改原断言。

---

## 三、特性保全自检（6 条 grep 真实输出）

| # | 命令 | 验收要求 | 真实结果 | 状态 |
|---|---|---|---|---|
| 1 | `grep -rn "StreamChunker" crates/ \| wc -l` | ≥ 2 | **10** | ✅ |
| 2 | `grep -rn "should_skip_reply_send" crates/ \| wc -l` | ≥ 1 | **3** | ✅ |
| 3 | `grep -rn "strip_delivery_artifacts" crates/ \| wc -l` | ≥ 3 | **13** | ✅ |
| 4 | `grep -rn "serve-feishu" crates/yq-cli/src/main.rs \| wc -l` | ≥ 1 | **6** | ✅ |
| 5 | `grep -rn "serve-telegram" crates/yq-cli/src/main.rs \| wc -l` | ≥ 1 | **6** | ✅ |
| 6 | `grep -rn "doctor" crates/yq-cli/src/main.rs \| wc -l` | ≥ 1 | **9** | ✅ |

附加核对：`contains_tool_call_markup` / `TOOL_MARKUP_MARKERS` = 10；`RoundProgress` / `ToolNote` = 38；`weekly:3` = 16；`reschedule_reminder` = 6。

---

## 四、未能确定的地方（诚实列出，供人工拍板）

1. **上述 3 条互斥/过时测试断言的最终口径**：
   - 因铁律 4 严禁改测试断言，本次合并保留了原断言并如实报出 3 条失败。建议你在确认后按以下方式提交一条极小跟进 commit 跑绿全部 1800 条单测：
     - `crates/yq-cli/src/main.rs:9905`：改断言 `!sent[0].contains("[cid:")` 且校验结构化回执 `receipt.correlation_id` 非空（与 `4199711` 及 `diagnostics.rs:255` 对齐）；
     - `crates/yq-cli/tests/v3_notify_tool_b22_guard.rs:68`：固定区上界由 `!prefix.contains("[tool 13]")` 更新为 `!prefix.contains("[tool 16]")`（仍守住 `!prefix.contains("name=notify")`）；
     - `crates/yq-cli/src/main.rs:9065 & 9091`：Guest 断言与 `yq_core::tools::REMOTE_CHAT_TOOLS` 对齐，Owner 断言更新为 `len() == 17`、`owner_names[15] == "remind"`、`owner_names[16] == "notify"`。
2. **迁移 028 / 029 编号撞号方案对「从上游 `main` 已有库原地升级」的影响**：
   - 本次假设升级起点为 **3.0.0 生产线数据库**（已应用 `028_partner_evolution.sql` 与 `029_compaction_checkpoints.sql`），因此保留 028/029 字节与校验和不变，将上游 3 条提醒迁移合并为 `030_life_reminder_claim_and_repeat.sql`。
   - 对全新空库与 3.0.0 生产库升级均幂等兼容；但若存在某台测试机此前直接跑过上游 `main` 的旧 `028_life_reminder_claim` / `029_life_reminder_repeat` / `030_life_reminder_weekly`，则 `_sqlx_migrations` 的 028/029 checksum 会不匹配，需重放或手工对齐。
3. **两对功能重叠工具（`ask_user` vs `ask`，`timezone` vs `time`）长期并存的提示词清晰度**：
   - 为同时满足铁律 1 与铁律 2 的全部符号与测试，四个工具目前全部保留在 `ToolRegistry`（索引 11–14）及 `REMOTE_CHAT_TOOLS` 中。长期运行时模型可能面临「`ask_user` 还是 `ask`」「`timezone` 还是 `time`」的二选一，后续版本可考虑统一成一个工具或通过别名转发。
4. **多模态历史图片在 `vision_enabled = false` 时的直通策略**：
   - 为同时满足上游 `history_images_become_multimodal_content_parts`（Telegram/飞书传 `data:` URL 时不要求先开 `[vision].enabled`）与 ours 的 `multimodal_vision_serializes_openai_image_url_and_gracefully_degrades`（内联 `[image:https://...]` 在关闭 `[vision]` 时降级为纯文本），`assemble.rs` 对历史里全部为 `data:` URL 的显式附件直通多模态，对外部 URL 与内联 `[image:...]` 遵循 `config.vision_enabled`。若你希望 Telegram/飞书图片也受 `[vision].enabled` 总开关控制，需再确认。
5. **55 条 PostgreSQL 真库集成用例未在本次离线环境实跑**：
   - 本机未配置一次性 `YQ_TEST_DATABASE_URL`，`db-tests.yml` 中涵盖 `024–030` 的全部真库用例（含新合并的 `030_life_reminder_claim_and_repeat.sql` 在真实 PG17 + pgvector 上的执行与幂等重放）尚未真实跑库，建议合入前跑一遍真库 CI。
