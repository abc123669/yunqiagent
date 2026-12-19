# B22 · 主动通知工具（模型可调用工具给用户发消息）

## 0. 红线（先读，违反即失败）

- 不碰生产配置 `~/.yunqiagent/config.toml` 内容、生产数据库容器、`~/.yunqiagent/` 下任何文件。
- 只在本地 `feat/v3.0` 提交，**绝不 push**。
- 不改协议字段语义、不改命令解析、不改数据库 schema（本批**不加迁移**）。
- 动手前 `git status` 必须干净，保证可回退。
- 只做下面写明的事；任何额外想法写进报告，不要顺手改。
- **不许伪造验收**：真机验证若没跑成，就在报告里写「未完成」，不要写「已通过」。

## 1. 目标（用户原话）

> 「我之前给我的 Agent 设置的是他通过调用工具来给我发消息，而不是必须给我发消息吧？那个设计上线了没有啊？还是根本没做？」
> 「去完整写完并且上线验证。直接拿真实环境验证吧，反正我这个平时也不是常用的，只是用来测试的。」

一句话：**给 Agent 一个可以自己调用的「发消息」工具**——模型在需要时主动调用它，把消息推给当前用户（而不是只能被动等用户发消息再回复）。

## 2. 调研事实（已核实，可直接采用）

1. **该能力目前不存在**：`docs/upgrade-ledger.md` 明确写「独立通知工具……待实现」；`docs/stage3-acceptance.md` 写「未开放通知工具的验收没有发送消息」。全仓工具集只有：`read / write / edit / bash / delegate / memory / todo / distributed_task / fetch / search / ask_user / timezone`，**没有任何 send/notify 工具**。
2. 现有发送能力是**内部专用**的：`crates/yq-cli/src/notify.rs` 的 `Notifier`（`error/warn/notice` + 私有 `send`）只被 serve 主流程与 life 循环调用，**没有暴露成工具**。它已经封装好了 Markdown 开关、分片（`build_official_bodies`）、重试、C2C/群两条路由——本批要做的就是把它**开一个受控的工具出口**，别重写发送层。
3. 工具注册入口：`crates/yq-core/src/tools/mod.rs` 的 `ToolRegistry::with_memory_todo_master_boundary_and_fetcher(...)`；工具 trait 是 `Tool { definition(); execute(args) }`（`async_trait`）。带回调的工具模板见 `crates/yq-core/src/tools/ask_user.rs`（`AskUserTool::new(asker)`）。
4. serve-official 侧：每会话一个 Agent（R18），Agent 由 `SessionStore::agent_for()` 构造（`crates/yq-cli/src/main.rs`），重资源走 `SharedResources`（`crates/yq-cli/src/shared.rs`）。`Notifier` 在 `main.rs` 里构造（搜 `Notifier::new`）。
5. 权限分级：`crates/yq-cli/src/remote_auth.rs` 三级 `TrustedOwner / AdminReadonly / Guest`；`Guest` 走 `restrict_remote_tools()` 只剩 4 个工具。

## 3. 范围（只做这些，多做即越界）

### A. 新工具（yq-core）

- 新增 `crates/yq-core/src/tools/notify.rs`：`NotifyTool` + 一个可注入的发送回调（trait 或 `Fn`，参考 `ask_user` 的 `AskUserFn` 写法；给测试留 no-op 实现）。
- 工具名建议 `notify`（最终名你定，但要语义清晰、和现有工具不撞）。
- 入参 schema 建议：`text`（必填，要发送的内容）、`target`（可选，`user`（默认）/ `group`）、`markdown`（可选 bool，默认跟随配置）。
- 返回：发送回执文本（成功要带可核验信息，如消息序号/分片数；失败返回明确错误）。
- 工具描述里写清楚用途与边界（「主动把消息推给当前用户；不要用它发无关内容」）。

### B. 接线（yq-cli，仅 QQ 官方渠道）

- 在 serve-official 路径把工具接上：用已有的 `Notifier`／`OfficialApi` + 当前会话的 `Scene` 与目标 openid 构成发送回调，注入 `NotifyTool`。
- **只有官方 QQ 渠道接**；OneBot / Kenkin 路径本次不动（若共用函数必须改，保持其行为完全不变）。
- 固定区/动态区顺序：新工具放**动态区**，不得打乱现有固定区顺序（`ToolRegistry` 注释里写死了「注册顺序写死，永不重排」）。
- **权限门禁**：`Guest` 会话不注册该工具；`AdminReadonly` 与 `TrustedOwner` 才注册。群聊会话默认不注册（或仅 `TrustedOwner`），理由写进报告。

### C. 安全与防滥用（必须做，且要有用例）

- **频次限制**：同一会话每分钟最多 N 条（N 自定，建议 3~5），超限返回友好错误。
- **内容脱敏**：发送前过 `yq_redact::redact_secrets`（与 `Notifier` 日志口径一致）。
- **长度**：复用 `build_official_bodies` 的分片逻辑，别自己另写一套。
- **审计**：每次调用写审计（有 `op_audit` 落库通道就落库，没有就 `tracing::info!` 带会话键与结果），报告里说明用了哪条。
- **不接受任意 openid**：目标只能是当前会话对应的对象，工具入参里**不得**出现可任填的 openid/群号。

### D. 测试

- 工具本体用例：schema 合法、发送回调被调用、失败路径、频次限制、脱敏生效。
- 接线用例：Guest 不注册、AdminReadonly/TrustedOwner 注册。
- **先红后绿**：先写一个在旧实现下失败的用例（证明工具真的不存在/不可用），再实现到通过。

## 4. 验收（缺一不可）

1. 三道门禁贴真实数字：`cargo fmt --check`、`cargo clippy -D warnings`、全量 `cargo test`（基线 **1380 passed / 0 failed / 41 ignored**，只增不减）。
2. 先红后绿对照（贴失败与通过的真实输出）。
3. 本地 `feat/v3.0` commit（**不 push**）。
4. **真机上线验证（用户明确要求）**：
   - 树莓派：同步源码（`/mnt/kingston-data/yunqi-guardian/scripts/sync_from_mc99.sh`）→ 跑 `reverify_v3.sh`（构建/装机/migrate/重启/E2E，应出 `passed=10`）。
   - 部署后真机验证：给云栖bot（`1905278430`）发一条消息，指示它**用新工具**发一条指定内容；必须拿到**真实回执**（QQ 消息 id，或生产库 `delivery_ledger` 里对应记录）才算通过。
   - 若你无权重启树莓派服务或拿不到回执，**如实写明「真机验证未完成」**，交主控接管，不许写「已通过」。

## 5. 报告要求

- 落盘 `~/yunqiagent-main/V3-B22-REPORT.md`（relay 靠它结单）。
- 必含：改动文件清单、门禁数字、红绿对照、commit sha、真机验证回执（或未完成说明）。
- 只记不做的额外发现写在报告「观察」段。
