# RC3a 渠道复核记录

## 升级前先核对接入范围

- OneBot 和 Kenkin 的对话许可使用 `YQ_ONEBOT_ALLOW_USERS`、`YQ_ONEBOT_ALLOW_GROUPS`，值为英文逗号分隔的正整数 QQ 号及群号。官方 QQ 对应 `YQ_OFFICIAL_ALLOW_USERS`、`YQ_OFFICIAL_ALLOW_GROUPS`，填写平台事件提供的 OpenID。群消息需同时放行群和发信人，官方群请用群成员的标识。没有通配符。
- 原 `YQ_TRUSTED_ONEBOT_USER_ID` 和 `YQ_TRUSTED_OFFICIAL_OPENID` 仍可单独开放原受信私聊。受信私聊不会自动开放该用户的群聊。普通聊天许可不授予主机操作权。未配置任何许可用户或原受信私聊时，聊天服务拒绝启动并指明缺少的变量。官方 `--probe` 可独立检查连接。修改名单后重启进程。
- 旧的心跳、主动分享和提醒有自己的收件人配置，升级时需分别核对。迁移时同时备份 PostgreSQL 与 `HOME/.yunqiagent/sessions.json`、`official_sessions.json`。不要让多个实例共写同一映射文件。新版本检测到映射文件损坏或重复 UUID 会停止启动，避免把损坏误当首次启动。恢复时应取回同批映射和数据库。
- 飞书 Verification Token 至少 16 字节，回调消息需使用与当前应用一致的 `header.app_id`。启用 Encrypt Key 后还需保留 `X-Lark-Request-Timestamp`、`X-Lark-Request-Nonce` 和 `X-Lark-Signature`，反代应原样传递请求体，服务器需校时。合法的 URL 验证握手仍检查 verification token，不要求附带事件头。未配置 Encrypt Key 的明文模式仍依赖 verification token。
- 以上是代码与部署说明。没有修改用户现有凭据、生产库或机器人配置。

## 实际体验

用本机 `rafw007/qwen35-claude-coder:4b` 和独立 PostgreSQL 运行 `scripts/rc3_onebot.py --real` 的合成木刻对话。OneBot 在回环上提供协议帧和回执。审计修复过程的 build1 在首轮后直接终止再启动，第二轮引用首条回复。

> 用户　就按这个。能复述一下刚才的建议和两批材料吗？
>
> 小云　建议是：若想表现力量感选榉木，若需刻画细节选枫木。材料就是第一批用榉木，第二批只用枫木。

第一次建议没有直接替用户选定顺序，复述保留了原来的条件及第二批的限定。随后用户让它记「周日核对木刻的编号」，实际调用 todo.write，返回「好的，已记入清单。」追问「刚才那条待办记好了吗？」后答「记好了，就在清单第一条。」查库核对到 todo 状态为 returned，清单只有这一条 pending。最后一轮没有重新读取工具，也未主动复述内容。共 5 次模型请求。样本不能证明长期记忆质量或真实 QQ 平台稳定性；此构建之后还加强了映射存储等工程保护。

## 按审计项核对

### YQ-013 · OneBot 交付、重连和授权

部分确认。合流版已有私聊错误按原路回复、斜杠命令、按数据库会话还原历史、对普通回复按 echo 匹配 retcode。本次仍能确认正向连接一断就退出、未配置聊天白名单，以及映射写盘失败后会静默换会话。

- `crates/yq-onebot/src/ws.rs` 中 `supervise_forward` 用 1 至 60 秒退避重连，握手重新生成随机标识。断线清理等待中的 RPC 和遗留动作，不重放平台是否收到尚不确定的分片。等待回执超时后停止后续分片。
- `crates/yq-cli/src/qq_turn.rs` 的 `Access` 与 `Bursts::next` 在命令和会话创建前按用户、群检查许可。`main.rs` 的 `cmd_serve` 和 `yq-qq/src/session.rs` 的 `try_open`、`try_get_or_create`、`try_reset` 对读写失败明确报错。
- build1 和 build2 的合成协议回环均通过。覆盖未许可的用户和群、重启引用、拒收、短句合并、断开重连后再次收到 /help。拒收的助手草稿不进入正常历史。控制命令、心跳仍是尽力投递，不享有普通答复的数据库确认机制；未做真实 NapCat 或 Kenkin 验证。

### YQ-014 · 官方 QQ 网关、补发和权限

部分确认。合流时已拒绝 Guild 事件、关闭全局 /verbose 推理转发并恢复数据库历史。仍存在重试判断错误、每次重连重建客户端、周期心跳丢失序号、缺少许可控制和多个进程同时读取同一补发记录。

- `crates/yq-qqofficial/src/gateway.rs` 的 `connect_with_api` 共享 API、连接池和 OAuth 缓存。`run_supervisor` 保留上次接收成功的会话和序号，有限重试时单独计算重试次数。`pump` 并行驱动收包和心跳，用最新序号定时发送，退出时同时取消两端。心跳写超时、长期无数据会重新连接。
- `main.rs` 的 `cmd_serve_official`、`send_with_ledger` 与 `qq_turn::Access::permits_retry` 重新核对补发目标、群成员及当前许可。无法复核的旧群记录和 Guild 记录不会被改投到私聊。
- `crates/yq-cli/src/delivery.rs` 的 `sweep_orphans` 通过单条 SQL 加行锁、跳过已锁定记录并原子更新归属。每 60 秒检查，120 秒未更新的异进程记录才可领取。发送前重新检查归属和状态，旧进程不能覆盖新结果。在 build2 迁移后的隔离 PostgreSQL 上，从源码提取领取 SQL，两条连接同时争抢同一条过期记录，各领取 1、0 条。单独测试新鲜记录，返回 0 条。旧 owner 条件更新影响 0 行。进程崩在平台确认时仍可能需要带补发标记重试，不保证跨平台恰好一次。回环只验证协议和本地状态机，未使用真实官方令牌。

### YQ-015 · 出站内部标记

部分确认。合流时 QQ 已有部分过滤，但只检查前 500 字且漏掉工具回执、DSML、群成员伪名、图片控制以及追踪字段。`crates/yq-qq/src/sanitize.rs` 的 `for_user` 全文检查，在 `agent.rs` 最终输出前、QQ 两路、`feishu/dialogue.rs`、飞书附件、`telegram.rs` 及 `api.rs` 回包处使用。保留有意静默、原样请求中的字面量和有明确上下文的技术示例，避免记录被过滤的正文。

技术例子与模型泄漏仍可能有相同字面形式。检测不能替代权限控制、日志脱敏或模型输出审计。本节只验收最终文本，不将 TUI、Desktop 的独立增量路径记作已完成端到端验证。

### YQ-034 · 精确提及、长度、连接复用

前两项在合流时已修。`crates/yq-qq/src/filter.rs` 按 ID 边界判断，结构化事件按 `elements.rs` 的完整数字判断。`format.rs` 先为续条标记预留位置，再拆成 200 或 2000 字分片。新增相似号码和多片重组测试。官方重连复用客户端见 YQ-014；仅源码确认共享构造位置，未测真实 OAuth 请求量。

### YQ-046 · 路径、应用身份及重复头

已确认。`telegram.rs::safe_file_path` 只接收 ASCII 字母、数字、下划线、点和短横线组成的相对路径段，拒绝空段、点段、反斜线、查询、片段和百分号。`feishu.rs::dispatch` 明确核对消息所属应用。`api.rs::parse_head` 按大小写不敏感的字段名拒绝重复头、字段名与冒号间空白和非十进制长度，包括共享此解析器的飞书。历史上可接受的重复请求头及特殊文件名现在可能被拒，代理侧需去重。

### YQ-031 · 传输部分

部分处理。合流版已有 `accept_loop` 失败退避。`api.rs::RateLimiter::acquire` 将尚未恢复额度的旧桶放入有上限的冷却区，一级及冷却区各 64 个，耗尽时拒绝新标签。作用域仍是单进程、单会话标签。API 保持一次请求一条连接。飞书 `signature_valid` 核对原始请求体、时间和随机数，时间允许偏差为 300 秒，未做真实平台签名互操作验收。Telegram 启动时继续排空旧更新，满页时继续翻页，避免第二页旧指令误当新指令执行。停机期间消息尚不能安全补收，单独标为未完成。

## 验证结果

- 独立运行三个协议测试程序，OneBot 4/4、QQ 71/71、官方 QQ 47/47 通过。新增测试直接覆盖断开重连且不重发、号码前缀、两种分片长度、损坏映射、技术字面量、有限重试次数和连续两个心跳携带相同最新序号。心跳对端是内存 WebSocket，未向腾讯连接。

- 两个需显式开启的 Rust PostgreSQL 用例通过。一个复测 QQ 两渠道的会话编号、未确认稿、不允许关联其他身份的原文和遗忘级联，一个让两个领取方竞争同一条超时记录，检查原持有人无权继续写状态。
- 八个 CLI 传输定向回归均通过。覆盖 QQ 私聊及群双重许可、飞书缺少或错误 app_id、签名覆盖原始字节和时效、加密回调、重复头、标签轮换限流、Telegram 文件路径和第二页旧消息。HTTP 的单请求短连接（Connection: close） 与 Telegram 停机消息补收仍未解决。
- 上述结论基于隔离测试数据库和模拟通信，未接生产联系人。

## 可重复验证

使用独立测试集群，设置 PGHOST 为 127.0.0.1，提供 PGPORT、PGUSER、PGPASSWORD 和 psql、createdb。脚本创建随机测试库，不复用已有数据。带 --real 时使用现有本机 Ollama，RC2_OLLAMA_PORT 指定端口。最后两项 Rust 用例需另设 YQ_TEST_DATABASE_URL 指向新建测试库。

```text
python scripts/rc3_onebot.py <binary>
python scripts/rc3_onebot.py <binary> --real
cargo test -p yq-onebot -p yq-qq -p yq-qqofficial -p yq-cli
cargo test -p yq-cli qq_recovery_claim_is_atomic_and_stale_owner_is_fenced -- --ignored
cargo test -p yq-cli qq_source_scope_restart_and_erasure -- --ignored
```
